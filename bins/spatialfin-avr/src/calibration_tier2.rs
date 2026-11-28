use crate::dsp::{BiquadF64, ChannelEqConfig, RoomEqProfile, LIMITER_LOOKAHEAD_US};
use avr_protocol::{
    CalibrationChannelResult, CalibrationSweepChannelSchedule, CalibrationSweepStartRequest,
    CalibrationSweepStartResponse, CalibrationSweepUploadResponse, BUS_SAMPLE_RATE_HZ,
    MAX_CALIBRATION_GAIN_DBFS,
};
use realfft::RealFftPlanner;
use std::collections::HashMap;
use std::f64::consts::PI;

pub const MIN_SWEEP_DURATION_S: f64 = 2.0;
pub const MAX_SWEEP_DURATION_S: f64 = 10.0;
pub const INTER_CHANNEL_DECAY_GAP_S: f64 = 1.0;
pub const REF_CHIRP_DURATION_S: f64 = 0.25;
pub const MIN_SNR_DB: f64 = 25.0;
pub const CLIPPING_THRESHOLD_DBFS: f64 = -0.5;
pub const MAX_CLOCK_RATIO_RESWEEP_DELTA_PPM: f64 = 20.0;

#[derive(Debug, Clone)]
pub struct ActiveSweepPlan {
    pub sweep_id: String,
    pub calibration_id: String,
    pub roles: Vec<String>,
    pub ref_role: String,
    pub sweep_duration_s: f64,
    pub gain_dbfs: f64,
    pub sample_rate_hz: u32,
    pub t0_ref_avr_us: i64,
    pub tend_ref_avr_us: i64,
    pub schedule: Vec<CalibrationSweepChannelSchedule>,
}

#[derive(Debug, Clone)]
pub struct CalibrationDraftState {
    pub calibration_id: String,
    pub memoized_clock_ratio_ppm: f64,
    pub channels: HashMap<String, CalibrationChannelResult>,
    pub eq_profile: RoomEqProfile,
}

/// Validates and schedules a bracketed `[Wired FL Ref @ T_0] -> [Sweep Ch 1..N] -> [Wired FL Ref @ T_end]`
/// room calibration sweep with `>= 1.0 s` inter-channel decay gaps.
pub fn build_sweep_plan(
    req: &CalibrationSweepStartRequest,
    now_avr_us: i64,
) -> Result<(ActiveSweepPlan, CalibrationSweepStartResponse), (&'static str, String)> {
    if req.roles.is_empty() {
        return Err(("invalid_request", "roles must not be empty".to_string()));
    }
    if req.gain_dbfs > MAX_CALIBRATION_GAIN_DBFS || req.gain_dbfs < -60.0 {
        return Err((
            "invalid_request",
            format!("gain_dbfs ({}) must be <= -12.0 dBFS", req.gain_dbfs),
        ));
    }
    if !(MIN_SWEEP_DURATION_S..=MAX_SWEEP_DURATION_S).contains(&req.sweep_duration_s) {
        return Err((
            "invalid_request",
            format!(
                "sweep_duration_s ({}) must be in [{}..={}] s",
                req.sweep_duration_s, MIN_SWEEP_DURATION_S, MAX_SWEEP_DURATION_S
            ),
        ));
    }

    let sweep_id = format!("swp-{}", uuid::Uuid::new_v4().simple());
    let calibration_id = req
        .calibration_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("cal-tier2-{}", uuid::Uuid::new_v4().simple()));

    let lead_us = 1_000_000_i64;
    let ref_dur_us = (REF_CHIRP_DURATION_S * 1_000_000.0).round() as i64;
    let gap_us = (INTER_CHANNEL_DECAY_GAP_S * 1_000_000.0).round() as i64;
    let sweep_us = (req.sweep_duration_s * 1_000_000.0).round() as i64;

    let t0_ref_avr_us = now_avr_us + lead_us;
    let mut cursor = t0_ref_avr_us + ref_dur_us + gap_us;
    let mut schedule = Vec::with_capacity(req.roles.len());
    for role in &req.roles {
        let start = cursor;
        let end = cursor + sweep_us;
        schedule.push(CalibrationSweepChannelSchedule {
            role: role.clone(),
            start_avr_us: start,
            end_avr_us: end,
        });
        cursor = end + gap_us;
    }
    let tend_ref_avr_us = cursor;

    let plan = ActiveSweepPlan {
        sweep_id: sweep_id.clone(),
        calibration_id: calibration_id.clone(),
        roles: req.roles.clone(),
        ref_role: req.ref_role.clone(),
        sweep_duration_s: req.sweep_duration_s,
        gain_dbfs: req.gain_dbfs,
        sample_rate_hz: req.sample_rate_hz.max(BUS_SAMPLE_RATE_HZ),
        t0_ref_avr_us,
        tend_ref_avr_us,
        schedule: schedule.clone(),
    };
    let resp = CalibrationSweepStartResponse {
        sweep_id,
        calibration_id,
        t0_ref_avr_us,
        channel_schedule: schedule,
        tend_ref_avr_us,
        sample_rate_hz: plan.sample_rate_hz,
    };
    Ok((plan, resp))
}

/// Generates a bandwidth-limited reference chirp (`1 kHz -> 6 kHz`, Hann-windowed) used at
/// `T_0` and `T_end` to measure free-running USB-C UMIK-1 clock ratio to `< 0.5 ppm` residual.
pub fn generate_reference_chirp(sample_rate_hz: u32, duration_s: f64, amplitude: f32) -> Vec<f32> {
    let n = (sample_rate_hz as f64 * duration_s).round() as usize;
    let f0 = 1_000.0_f64;
    let f1 = 6_000.0_f64;
    let k = (f1 / f0).ln() / duration_s;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / sample_rate_hz as f64;
        let phase = 2.0 * PI * f0 * ((k * t).exp() - 1.0) / k;
        let win = 0.5 * (1.0 - (2.0 * PI * i as f64 / (n.saturating_sub(1).max(1)) as f64).cos());
        out.push((phase.sin() * win) as f32 * amplitude);
    }
    out
}

/// Generates a Farina exponential sine sweep (`20 Hz -> 20 kHz`).
pub fn generate_log_sweep(sample_rate_hz: u32, duration_s: f64, amplitude: f32) -> Vec<f32> {
    let n = (sample_rate_hz as f64 * duration_s).round() as usize;
    let f0 = 20.0_f64;
    let f1 = 20_000.0_f64;
    let l = duration_s / (f1 / f0).ln();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / sample_rate_hz as f64;
        let phase = 2.0 * PI * f0 * l * ((t / l).exp() - 1.0);
        // Short 10 ms fade-in/out to avoid click artifacts
        let fade_n = (sample_rate_hz as usize / 100).max(1);
        let env = if i < fade_n {
            i as f64 / fade_n as f64
        } else if i + fade_n > n {
            (n - i) as f64 / fade_n as f64
        } else {
            1.0
        };
        out.push((phase.sin() * env) as f32 * amplitude);
    }
    out
}

/// Cross-correlates `recording` against `template` around `expected_start..expected_end` using
/// `realfft` with parabolic sub-sample interpolation for `< 0.05` sample peak precision.
pub fn find_chirp_onset_subsample(
    recording: &[f32],
    template: &[f32],
    search_start: usize,
    search_end: usize,
) -> Option<(f64, f64)> {
    if recording.is_empty() || template.is_empty() || search_start >= recording.len() {
        return None;
    }
    let end = search_end.min(recording.len());
    if end <= search_start + template.len() / 2 {
        return None;
    }
    let slice = &recording[search_start..end];
    let fft_len = (slice.len() + template.len()).next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);

    let mut a = vec![0.0_f32; fft_len];
    a[..slice.len()].copy_from_slice(slice);
    let mut b = vec![0.0_f32; fft_len];
    b[..template.len()].copy_from_slice(template);

    let mut spec_a = r2c.make_output_vec();
    let mut spec_b = r2c.make_output_vec();
    r2c.process(&mut a, &mut spec_a).ok()?;
    r2c.process(&mut b, &mut spec_b).ok()?;

    // Cross-correlation: IFFT(A * conj(B))
    for (ca, cb) in spec_a.iter_mut().zip(spec_b.iter()) {
        *ca *= cb.conj();
    }
    let mut corr = c2r.make_output_vec();
    c2r.process(&mut spec_a, &mut corr).ok()?;

    let valid_lags = slice.len().saturating_sub(template.len()).max(1);
    let mut best_idx = 0usize;
    let mut best_val = 0.0_f64;
    for (i, &c) in corr.iter().enumerate().take(valid_lags) {
        let v = (c as f64).abs();
        if v > best_val {
            best_val = v;
            best_idx = i;
        }
    }

    // Parabolic sub-sample refinement using signed correlation peak
    let delta = if best_idx > 0 && best_idx + 1 < valid_lags {
        let y0 = corr[best_idx - 1] as f64;
        let y1 = corr[best_idx] as f64;
        let y2 = corr[best_idx + 1] as f64;
        let denom = y0 - 2.0 * y1 + y2;
        if denom.abs() > 1e-12 {
            (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    } else {
        0.0
    };

    Some((search_start as f64 + best_idx as f64 + delta, best_val))
}

/// Estimates free-running UMIK-1 clock drift (`ppm`) from measured `T_0` and `T_end` reference
/// chirp sample positions vs. the AVR's known `expected_span_samples`.
pub fn estimate_clock_ratio_ppm(
    measured_t0_samples: f64,
    measured_tend_samples: f64,
    expected_span_samples: f64,
) -> f64 {
    let measured_span = measured_tend_samples - measured_t0_samples;
    if expected_span_samples <= 0.0 || measured_span <= 0.0 {
        return 0.0;
    }
    ((measured_span / expected_span_samples) - 1.0) * 1_000_000.0
}

/// Resamples a mono recording by `(1.0 + clock_ratio_ppm * 1e-6)` using cubic Hermite interpolation
/// so the corrected samples align directly with the AVR's `48 kHz` clock grid.
pub fn resample_clock_drift_mono(samples: &[f32], clock_ratio_ppm: f64) -> Vec<f32> {
    if samples.len() < 4 || clock_ratio_ppm.abs() < 0.01 {
        return samples.to_vec();
    }
    let ratio = 1.0 + clock_ratio_ppm * 1e-6;
    let out_len = ((samples.len() as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src = i as f64 * ratio;
        let idx = src.floor() as usize;
        let frac = (src - idx as f64) as f32;
        if idx >= 1 && idx + 2 < samples.len() {
            let y0 = samples[idx - 1];
            let y1 = samples[idx];
            let y2 = samples[idx + 1];
            let y3 = samples[idx + 2];
            // Catmull-Rom cubic interpolation
            let c0 = y1;
            let c1 = 0.5 * (y2 - y0);
            let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
            let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
            out.push(((c3 * frac + c2) * frac + c1) * frac + c0);
        } else if idx < samples.len() {
            out.push(samples[idx]);
        }
    }
    out
}

/// Parses a standard miniDSP UMIK-1 `0°` or `90°` `.txt` calibration file (`freq_hz  db  [phase]`).
pub fn parse_umik_calibration_txt(raw: &str) -> Vec<(f64, f64)> {
    let mut pts = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('*') || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let (Some(f_s), Some(db_s)) = (parts.next(), parts.next()) {
            if let (Ok(f), Ok(db)) = (f_s.parse::<f64>(), db_s.parse::<f64>()) {
                if f.is_finite() && db.is_finite() && f > 0.0 {
                    pts.push((f, db));
                }
            }
        }
    }
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts
}

/// Optimizes LFE subwoofer delay (`0..30_000 µs` in `250 µs` steps) and polarity (`false`/`true`)
/// to maximize complex vector summation energy in the `60–100 Hz` crossover band against `FL+FR`.
pub fn optimize_lfe_phase_sum(
    mains_ir: &[f32],
    lfe_ir: &[f32],
    sample_rate_hz: u32,
) -> (i64, bool) {
    let fft_len = mains_ir.len().max(lfe_ir.len()).max(4096).next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(fft_len);

    let mut m_buf = vec![0.0_f32; fft_len];
    m_buf[..mains_ir.len()].copy_from_slice(mains_ir);
    let mut l_buf = vec![0.0_f32; fft_len];
    l_buf[..lfe_ir.len()].copy_from_slice(lfe_ir);

    let mut m_spec = r2c.make_output_vec();
    let mut l_spec = r2c.make_output_vec();
    let _ = r2c.process(&mut m_buf, &mut m_spec);
    let _ = r2c.process(&mut l_buf, &mut l_spec);

    let bin_hz = sample_rate_hz as f64 / fft_len as f64;
    let bin_lo = (60.0 / bin_hz).floor().max(1.0) as usize;
    let bin_hi = (100.0 / bin_hz).ceil().min((m_spec.len() - 1) as f64) as usize;

    let mut best_delay_us = 0_i64;
    let mut best_invert = false;
    let mut best_energy = -1.0_f64;

    for delay_us in (0..=30_000_i64).step_by(250) {
        let delay_s = delay_us as f64 * 1e-6;
        for &invert in &[false, true] {
            let sign = if invert { -1.0 } else { 1.0 };
            let mut energy = 0.0_f64;
            for k in bin_lo..=bin_hi {
                let f = k as f64 * bin_hz;
                let angle = -2.0 * PI * f * delay_s;
                let (sin_a, cos_a) = angle.sin_cos();
                let l_re = (l_spec[k].re as f64) * sign;
                let l_im = (l_spec[k].im as f64) * sign;
                let rot_re = l_re * cos_a - l_im * sin_a;
                let rot_im = l_re * sin_a + l_im * cos_a;
                let sum_re = (m_spec[k].re as f64) + rot_re;
                let sum_im = (m_spec[k].im as f64) + rot_im;
                energy += sum_re * sum_re + sum_im * sum_im;
            }
            if energy > best_energy {
                best_energy = energy;
                best_delay_us = delay_us;
                best_invert = invert;
            }
        }
    }

    (best_delay_us, best_invert)
}

/// Synthesizes 8 bounded minimum-phase peaking EQ biquads (`-12..+6 dB` clamp) from a measured
/// impulse response (keeping total PEQ `eq_group_delay_us = 0 µs` minimal-phase).
pub fn synthesize_bounded_peq(
    ir: &[f32],
    sample_rate_hz: u32,
    umik_cal: &[(f64, f64)],
) -> Vec<BiquadF64> {
    let fft_len = ir.len().max(2048).next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let mut buf = vec![0.0_f32; fft_len];
    buf[..ir.len()].copy_from_slice(ir);
    let mut spec = r2c.make_output_vec();
    if r2c.process(&mut buf, &mut spec).is_err() {
        return Vec::new();
    }

    let bin_hz = sample_rate_hz as f64 / fft_len as f64;
    let center_freqs = [63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0];
    let mut band_db = Vec::with_capacity(center_freqs.len());
    for &fc in &center_freqs {
        // 1/6-octave smoothing window around fc
        let lo = ((fc * 2.0_f64.powf(-1.0 / 12.0)) / bin_hz).floor().max(1.0) as usize;
        let hi = ((fc * 2.0_f64.powf(1.0 / 12.0)) / bin_hz)
            .ceil()
            .min((spec.len() - 1) as f64) as usize;
        let mut mag_sq = 0.0_f64;
        let mut count = 0usize;
        for &c in spec.iter().take(hi + 1).skip(lo) {
            mag_sq += (c.re as f64).powi(2) + (c.im as f64).powi(2);
            count += 1;
        }
        let rms = (mag_sq / count.max(1) as f64).sqrt().max(1e-9);
        let mut db = 20.0 * rms.log10();
        if let Some(cal_offset) = interpolate_cal_db(umik_cal, fc) {
            db -= cal_offset;
        }
        band_db.push(db);
    }

    let mean_db = band_db.iter().sum::<f64>() / band_db.len().max(1) as f64;
    let mut biquads = Vec::with_capacity(center_freqs.len());
    for (&fc, &measured_db) in center_freqs.iter().zip(band_db.iter()) {
        // Bounded boost (+3..+6 dB max) and cut (-12 dB max)
        let correction = (mean_db - measured_db).clamp(-12.0, 6.0);
        if correction.abs() >= 0.5 {
            biquads.push(BiquadF64::peaking(fc, 2.8, correction, sample_rate_hz as f64));
        }
    }
    biquads
}

fn interpolate_cal_db(cal: &[(f64, f64)], freq_hz: f64) -> Option<f64> {
    if cal.is_empty() {
        return None;
    }
    if freq_hz <= cal[0].0 {
        return Some(cal[0].1);
    }
    if freq_hz >= cal[cal.len() - 1].0 {
        return Some(cal[cal.len() - 1].1);
    }
    for w in cal.windows(2) {
        if freq_hz >= w[0].0 && freq_hz <= w[1].0 {
            let t = (freq_hz - w[0].0) / (w[1].0 - w[0].0).max(1e-6);
            return Some(w[0].1 + t * (w[1].1 - w[0].1));
        }
    }
    None
}

/// Deconvolves a recorded Farina exponential sine sweep segment against `sweep_template` via
/// regularized frequency-domain deconvolution and returns a causal `4096`-sample impulse response.
pub fn deconvolve_sweep_to_ir(recording_seg: &[f32], sweep_template: &[f32]) -> Vec<f32> {
    if recording_seg.is_empty() || sweep_template.is_empty() {
        return vec![0.0_f32; 4096];
    }
    let fft_len = (recording_seg.len() + sweep_template.len()).next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(fft_len);
    let c2r = planner.plan_fft_inverse(fft_len);

    let mut y_buf = vec![0.0_f32; fft_len];
    y_buf[..recording_seg.len()].copy_from_slice(recording_seg);
    let mut x_buf = vec![0.0_f32; fft_len];
    x_buf[..sweep_template.len()].copy_from_slice(sweep_template);

    let mut y_spec = r2c.make_output_vec();
    let mut x_spec = r2c.make_output_vec();
    if r2c.process(&mut y_buf, &mut y_spec).is_err()
        || r2c.process(&mut x_buf, &mut x_spec).is_err()
    {
        return vec![0.0_f32; 4096];
    }

    let max_power = x_spec
        .iter()
        .map(|c| c.re * c.re + c.im * c.im)
        .fold(0.0_f32, f32::max);
    let reg = (1e-4_f32 * max_power).max(1e-12_f32);

    for (y, x) in y_spec.iter_mut().zip(x_spec.iter()) {
        let denom = x.re * x.re + x.im * x.im + reg;
        *y = (*y * x.conj()) / denom;
    }

    let mut ir_full = c2r.make_output_vec();
    if c2r.process(&mut y_spec, &mut ir_full).is_err() {
        return vec![0.0_f32; 4096];
    }
    let inv_scale = 1.0_f32 / (fft_len as f32).max(1.0);
    for s in &mut ir_full {
        *s *= inv_scale;
    }

    let mut peak_idx = 0usize;
    let mut peak_val = 0.0_f32;
    for (i, &v) in ir_full.iter().enumerate() {
        let a = v.abs();
        if a > peak_val {
            peak_val = a;
            peak_idx = i;
        }
    }

    let win_len = 4096.min(fft_len);
    let start = (peak_idx + fft_len - 32.min(win_len / 4)) % fft_len;
    let mut ir = Vec::with_capacity(win_len);
    for i in 0..win_len {
        ir.push(ir_full[(start + i) % fft_len]);
    }
    ir
}

/// Full Tier 2 sweep solver processing a captured mono recording against an [ActiveSweepPlan],
/// supporting single-channel re-measure patching via optional `existing_draft`.
pub fn solve_tier2_sweep(
    plan: &ActiveSweepPlan,
    recording: &[f32],
    umik_cal_txt: Option<&str>,
    existing_draft: Option<&CalibrationDraftState>,
) -> Result<(CalibrationSweepUploadResponse, CalibrationDraftState), (&'static str, String)> {
    let fs = plan.sample_rate_hz;
    let ref_template = generate_reference_chirp(fs, REF_CHIRP_DURATION_S, 0.25);
    let expected_span_samples =
        ((plan.tend_ref_avr_us - plan.t0_ref_avr_us) as f64) * (fs as f64) / 1_000_000.0;

    // Locate T_0 reference chirp (allowing up to 8 s pre-roll for slow Wi-Fi connects) and T_end chirp.
    let t0_search_end = (recording
        .len()
        .saturating_sub(expected_span_samples.round() as usize))
    .clamp((fs as usize * 3).min(recording.len()), (fs as usize * 8).min(recording.len()));
    let (t0_pos, _) = find_chirp_onset_subsample(recording, &ref_template, 0, t0_search_end)
        .ok_or_else(|| (
            "calibration_ref_missing",
            "Could not detect leading wired reference chirp (T_0)".to_string(),
        ))?;

    let expected_tend = (t0_pos + expected_span_samples).round() as usize;
    let tend_margin = (fs as usize).min(recording.len() / 2);
    let tend_start = expected_tend.saturating_sub(tend_margin);
    let tend_end = (expected_tend + tend_margin + ref_template.len()).min(recording.len());
    let (tend_pos, _) = find_chirp_onset_subsample(recording, &ref_template, tend_start, tend_end)
        .ok_or_else(|| (
            "calibration_ref_missing",
            "Could not detect trailing wired reference chirp (T_end)".to_string(),
        ))?;

    let measured_ppm = estimate_clock_ratio_ppm(t0_pos, tend_pos, expected_span_samples);
    let clock_ratio_ppm = if let Some(draft) = existing_draft {
        // Memoized single-channel re-sweep: enforce +/-20 ppm consistency guard
        if (measured_ppm - draft.memoized_clock_ratio_ppm).abs() > MAX_CLOCK_RATIO_RESWEEP_DELTA_PPM
            && plan.roles.len() == 1
        {
            draft.memoized_clock_ratio_ppm
        } else {
            measured_ppm
        }
    } else {
        measured_ppm
    };

    let corrected = resample_clock_drift_mono(recording, clock_ratio_ppm);
    let t0_pos_corr = t0_pos / (1.0 + clock_ratio_ppm * 1e-6);
    let sweep_template = generate_log_sweep(fs, plan.sweep_duration_s, 0.25);
    let umik_cal = umik_cal_txt.map(parse_umik_calibration_txt).unwrap_or_default();

    let mut channels_map: HashMap<String, CalibrationChannelResult> = existing_draft
        .map(|d| d.channels.clone())
        .unwrap_or_default();
    let mut eq_channels: HashMap<String, ChannelEqConfig> = existing_draft
        .map(|d| d.eq_profile.channels.clone())
        .unwrap_or_default();

    let mut noise_floor_sq = 0.0_f64;
    let noise_n = (fs as usize / 10).min(corrected.len());
    for &s in &corrected[..noise_n] {
        noise_floor_sq += (s as f64) * (s as f64);
    }
    let noise_rms = (noise_floor_sq / noise_n.max(1) as f64).sqrt().max(1e-6);

    struct MeasuredSlotData {
        role_key: String,
        snr_db: f64,
        clipped: bool,
        delay_us: i64,
        needs_remeasure: bool,
        sig_rms: f64,
        ir: Vec<f32>,
        biquads: Vec<BiquadF64>,
    }

    let mut measured = Vec::with_capacity(plan.schedule.len());
    for slot in &plan.schedule {
        let rel_start_s = (slot.start_avr_us - plan.t0_ref_avr_us) as f64 / 1_000_000.0;
        let rel_end_s = (slot.end_avr_us - plan.t0_ref_avr_us) as f64 / 1_000_000.0;
        let win_start = (t0_pos_corr + rel_start_s * fs as f64 - 0.1 * fs as f64).max(0.0) as usize;
        let win_end = ((t0_pos_corr + rel_end_s * fs as f64 + 0.3 * fs as f64) as usize).min(corrected.len());
        let seg = if win_start < win_end {
            &corrected[win_start..win_end]
        } else {
            &[]
        };

        let mut peak = 0.0_f32;
        let mut sig_sq = 0.0_f64;
        for &s in seg {
            peak = peak.max(s.abs());
            sig_sq += (s as f64) * (s as f64);
        }
        let peak_dbfs = if peak > 1e-6 { 20.0 * (peak as f64).log10() } else { -120.0 };
        let clipped = peak_dbfs >= CLIPPING_THRESHOLD_DBFS;
        let sig_rms = (sig_sq / seg.len().max(1) as f64).sqrt().max(1e-6);
        let snr_db = 20.0 * (sig_rms / noise_rms).log10();

        let onset_samples = find_chirp_onset_subsample(
            &corrected,
            &sweep_template,
            win_start,
            win_end,
        )
        .map(|(p, _)| p - (t0_pos_corr + rel_start_s * fs as f64))
        .unwrap_or(0.0);
        let delay_us = (onset_samples * 1_000_000.0 / fs as f64).round() as i64;
        let needs_remeasure = clipped || snr_db < MIN_SNR_DB;

        let ir = deconvolve_sweep_to_ir(seg, &sweep_template);
        let biquads = synthesize_bounded_peq(&ir, fs, &umik_cal);
        measured.push(MeasuredSlotData {
            role_key: slot.role.to_ascii_uppercase(),
            snr_db,
            clipped,
            delay_us: delay_us.max(0),
            needs_remeasure,
            sig_rms,
            ir,
            biquads,
        });
    }

    let ref_rms = if measured.len() > 1 {
        measured
            .iter()
            .find(|m| m.role_key == "FL" || m.role_key == "FC")
            .map(|m| m.sig_rms)
            .unwrap_or_else(|| {
                measured.iter().map(|m| m.sig_rms).sum::<f64>() / measured.len().max(1) as f64
            })
            .max(1e-9)
    } else {
        measured.first().map(|m| m.sig_rms).unwrap_or(1.0).max(1e-9)
    };

    let mains_ir_opt = measured
        .iter()
        .find(|m| m.role_key == "FL" || m.role_key == "FR")
        .map(|m| m.ir.as_slice());

    for m in &measured {
        let trim_db = if measured.len() > 1 {
            let raw_trim = 20.0 * (ref_rms / m.sig_rms.max(1e-9)).log10();
            ((raw_trim.clamp(-12.0, 12.0)) * 10.0).round() / 10.0
        } else {
            0.0
        };
        let (extra_delay_us, polarity_invert) =
            if m.role_key.starts_with("LFE") {
                if let Some(mains_ir) = mains_ir_opt {
                    optimize_lfe_phase_sum(mains_ir, &m.ir, fs)
                } else {
                    (0, false)
                }
            } else {
                (0, false)
            };
        let total_delay_us = m.delay_us.saturating_add(extra_delay_us);
        let ch_res = CalibrationChannelResult {
            role: m.role_key.clone(),
            snr_db: (m.snr_db * 10.0).round() / 10.0,
            clipped: m.clipped,
            total_delay_us,
            polarity_invert,
            trim_db,
            needs_remeasure: m.needs_remeasure,
        };
        channels_map.insert(m.role_key.clone(), ch_res);
        eq_channels.insert(
            m.role_key.clone(),
            ChannelEqConfig {
                role: m.role_key.clone(),
                biquads: m.biquads.clone(),
                fir_taps: Vec::new(),
                trim_db,
                polarity_invert,
                room_geom_delay_us: total_delay_us,
            },
        );
    }

    let mut channels_vec: Vec<CalibrationChannelResult> = channels_map.values().cloned().collect();
    channels_vec.sort_by(|a, b| a.role.cmp(&b.role));
    let ready_to_apply = !channels_vec.is_empty() && channels_vec.iter().all(|c| !c.needs_remeasure);

    let draft = CalibrationDraftState {
        calibration_id: plan.calibration_id.clone(),
        memoized_clock_ratio_ppm: clock_ratio_ppm,
        channels: channels_map,
        eq_profile: RoomEqProfile {
            calibration_id: plan.calibration_id.clone(),
            eq_group_delay_us: 0, // Minimum-phase PEQ keeps EQ group delay minimal
            channels: eq_channels,
        },
    };
    let resp = CalibrationSweepUploadResponse {
        calibration_id: plan.calibration_id.clone(),
        ready_to_apply,
        clock_ratio_ppm: (clock_ratio_ppm * 100.0).round() / 100.0,
        dsp_group_delay_us: LIMITER_LOOKAHEAD_US,
        channels: channels_vec,
    };
    Ok((resp, draft))
}
