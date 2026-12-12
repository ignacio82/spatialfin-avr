use crate::spatial::{
    LogicalAudioBlock, LOGICAL_BUS_CHANNELS, ROLE_BL, ROLE_BR, ROLE_FC, ROLE_FL, ROLE_FR,
    ROLE_LFE, ROLE_SL, ROLE_SR, ROLE_TBL, ROLE_TBR, ROLE_TFL, ROLE_TFR,
};
use avr_protocol::{
    LeadBreakdownUs, RoomProfileResponse, RoomSpeakerConfig, BUS_SAMPLE_RATE_HZ,
    MAX_DSP_GROUP_DELAY_US, MAX_EQ_GROUP_DELAY_US,
};
use std::collections::{HashMap, VecDeque};
use std::f64::consts::PI;

pub const DSP_BLOCK_FRAMES: usize = 480; // 10 ms at 48 kHz
pub const LIMITER_LOOKAHEAD_FRAMES: usize = 240; // 5 ms at 48 kHz
pub const LIMITER_LOOKAHEAD_US: i64 = 5_000;
pub const LIMITER_CEILING_LINEAR: f32 = 0.84139514; // -1.5 dBFS (10^(-1.5/20))
pub const MAINS_HEADROOM_PAD_LINEAR: f32 = 0.31622777; // -10 dB relative to unity discrete LFE
pub const MAX_RESAMPLER_PPM: f64 = 100.0;
pub const DEADBAND_NEG_US: i64 = -10_000;
pub const DEADBAND_POS_US: i64 = 15_000;
pub const UNCERTAINTY_FREEZE_US: i64 = 5_000;
pub const RESYNC_DRIFT_THRESHOLD_US: i64 = 80_000;
pub const RESYNC_SUSTAIN_MS: i64 = 1_000;
pub const MAX_RESYNC_PER_30S: usize = 3;
/// Maximum forward extrapolation past the last emitted point before `VideoDriftController` treats
/// the audio pipeline as stalled instead of extrapolating linearly forever.
pub const MAX_EMITTED_EXTRAPOLATION_US: i64 = 1_500_000;
/// Drift ring capacity (`2_048` entries >= 21 s at 94 bursts/s DTS-HD).
pub const DRIFT_RING_CAPACITY: usize = 2_048;

/// Direct Form II Transposed `f64` biquad filter (zero heap allocations on hot path).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct BiquadF64 {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
    #[serde(skip, default)]
    z1: f64,
    #[serde(skip, default)]
    z2: f64,
}

impl BiquadF64 {
    pub fn bypass() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn is_identity(self) -> bool {
        (self.b0 - 1.0).abs() <= 1e-6
            && self.b1.abs() <= 1e-6
            && self.b2.abs() <= 1e-6
            && self.a1.abs() <= 1e-6
            && self.a2.abs() <= 1e-6
    }

    pub fn lowpass_butterworth(fc_hz: f64, fs_hz: f64) -> Self {
        let w0 = 2.0 * PI * (fc_hz / fs_hz).clamp(0.0005, 0.45);
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn highpass_butterworth(fc_hz: f64, fs_hz: f64) -> Self {
        let w0 = 2.0 * PI * (fc_hz / fs_hz).clamp(0.0005, 0.45);
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// 2nd-order all-pass phase alignment filter matching LR4 phase shift at `fc_hz`.
    pub fn allpass_2nd(fc_hz: f64, fs_hz: f64) -> Self {
        let w0 = 2.0 * PI * (fc_hz / fs_hz).clamp(0.0005, 0.45);
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - alpha) / a0,
            b1: (-2.0 * cos_w0) / a0,
            b2: (1.0 + alpha) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Peaking EQ biquad (`gain_db` bounded for room correction).
    pub fn peaking(fc_hz: f64, q: f64, gain_db: f64, fs_hz: f64) -> Self {
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * (fc_hz / fs_hz).clamp(0.0004, 0.45);
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q.max(0.25));
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cos_w0) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha / a) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let xd = x as f64;
        let y = self.b0 * xd + self.z1;
        self.z1 = self.b1 * xd - self.a1 * y + self.z2;
        self.z2 = self.b2 * xd - self.a2 * y;
        y as f32
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// 24 dB/oct Linkwitz-Riley (cascaded 2nd-order Butterworth pair).
#[derive(Debug, Clone, Copy)]
pub struct Lr4Filter {
    s1: BiquadF64,
    s2: BiquadF64,
}

impl Lr4Filter {
    pub fn lowpass(fc_hz: f64, fs_hz: f64) -> Self {
        Self {
            s1: BiquadF64::lowpass_butterworth(fc_hz, fs_hz),
            s2: BiquadF64::lowpass_butterworth(fc_hz, fs_hz),
        }
    }

    pub fn highpass(fc_hz: f64, fs_hz: f64) -> Self {
        Self {
            s1: BiquadF64::highpass_butterworth(fc_hz, fs_hz),
            s2: BiquadF64::highpass_butterworth(fc_hz, fs_hz),
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        self.s2.process(self.s1.process(x))
    }

    pub fn reset(&mut self) {
        self.s1.reset();
        self.s2.reset();
    }
}

/// Fixed ring-buffer sample delay line (zero runtime allocations).
#[derive(Debug, Clone)]
pub struct DelayLine {
    buf: Vec<f32>,
    write_idx: usize,
    delay_samples: usize,
}

impl DelayLine {
    pub fn new(max_samples: usize, delay_samples: usize) -> Self {
        let cap = max_samples.max(delay_samples).max(1) + 1;
        Self {
            buf: vec![0.0; cap],
            write_idx: 0,
            delay_samples: delay_samples.min(cap - 1),
        }
    }

    pub fn set_delay_samples(&mut self, delay_samples: usize) {
        self.delay_samples = delay_samples.min(self.buf.len() - 1);
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        self.buf[self.write_idx] = x;
        let len = self.buf.len();
        let read_idx = (self.write_idx + len - self.delay_samples) % len;
        let y = self.buf[read_idx];
        self.write_idx = (self.write_idx + 1) % len;
        y
    }

    pub fn clear(&mut self) {
        self.buf.fill(0.0);
        self.write_idx = 0;
    }
}

/// Per-channel Room EQ chain (biquad PEQs and/or optional FIR taps) with explicit group delay.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChannelEqConfig {
    pub role: String,
    pub biquads: Vec<BiquadF64>,
    pub fir_taps: Vec<f32>,
    pub trim_db: f64,
    pub polarity_invert: bool,
    pub room_geom_delay_us: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RoomEqProfile {
    pub calibration_id: String,
    /// Common-mode Room EQ group delay (`<= 95_000 µs`). Bypass pads by this exact delay!
    pub eq_group_delay_us: i64,
    pub channels: HashMap<String, ChannelEqConfig>,
}

impl Default for RoomEqProfile {
    fn default() -> Self {
        Self {
            calibration_id: "tier0-default".to_string(),
            eq_group_delay_us: 0,
            channels: HashMap::new(),
        }
    }
}

fn is_trivial_fir_taps(taps: &[f32]) -> bool {
    if taps.is_empty() {
        return true;
    }
    let mut seen_unit = false;
    for &t in taps {
        if (t - 1.0).abs() <= 1e-6 {
            if seen_unit {
                return false;
            }
            seen_unit = true;
        } else if t.abs() > 1e-6 {
            return false;
        }
    }
    seen_unit
}

impl RoomEqProfile {
    /// Returns `true` when at least one channel has a non-identity biquad or non-trivial FIR filter.
    ///
    /// Speaker alignment fields (`trim_db`, `polarity_invert`, `room_geom_delay_us`) are intentionally
    /// excluded because they are part of basic speaker mapping, not tonal room correction.
    pub fn has_active_filters(&self) -> bool {
        self.channels.values().any(|ch| {
            ch.biquads.iter().any(|bq| !bq.is_identity()) || !is_trivial_fir_taps(&ch.fir_taps)
        })
    }
}

/// Phase 2 static neighbor reroute table when a wireless surround/height speaker drops.
pub fn static_neighbor_targets(role: &str) -> &'static [usize] {
    match role.to_ascii_uppercase().as_str() {
        "SL" => &[ROLE_FL, ROLE_BL],
        "SR" => &[ROLE_FR, ROLE_BR],
        "BL" => &[ROLE_SL],
        "BR" => &[ROLE_SR],
        "TFL" => &[ROLE_FL],
        "TFR" => &[ROLE_FR],
        "TBL" => &[ROLE_BL, ROLE_SL],
        "TBR" => &[ROLE_BR, ROLE_SR],
        _ => &[],
    }
}

#[derive(Debug, Clone, Copy)]
struct EmittedPtsPoint {
    t_mlp_avr_us: i64,
    media_pts_us: i64,
    rate_ppm: f64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BitstreamDriftSample {
    pub drift_us: i64,
    pub clock_uncertainty_us: i64,
    pub last_timing_avr_us: i64,
}

/// Emitted-PTS ring map + heavily damped slow PI drift controller (`tau >= 5–10 s`, `±100 ppm`).
#[derive(Debug, Clone)]
pub struct VideoDriftController {
    ring: VecDeque<EmittedPtsPoint>,
    integral_ppm: f64,
    current_ppm: f64,
    last_drift_us: i64,
    excessive_drift_since_us: Option<i64>,
    resync_timestamps_us: VecDeque<i64>,
    /// PI time constant tau (seconds), default `8.0 s` (`>= 5 s` per Spec 2).
    tau_s: f64,
    bitstream_mode: bool,
    last_clock_uncertainty_us: i64,
    last_timing_avr_us: i64,
    drift_edit_epoch: u64,
}

impl Default for VideoDriftController {
    fn default() -> Self {
        Self {
            ring: VecDeque::with_capacity(DRIFT_RING_CAPACITY),
            integral_ppm: 0.0,
            current_ppm: 0.0,
            last_drift_us: 0,
            excessive_drift_since_us: None,
            resync_timestamps_us: VecDeque::new(),
            tau_s: 8.0,
            bitstream_mode: false,
            last_clock_uncertainty_us: 0,
            last_timing_avr_us: 0,
            drift_edit_epoch: 0,
        }
    }
}

impl VideoDriftController {
    pub fn reset(&mut self) {
        self.ring.clear();
        self.integral_ppm = 0.0;
        self.current_ppm = 0.0;
        self.last_drift_us = 0;
        self.excessive_drift_since_us = None;
        self.last_clock_uncertainty_us = 0;
        self.last_timing_avr_us = 0;
        self.drift_edit_epoch = self.drift_edit_epoch.wrapping_add(1);
    }

    pub fn drift_edit_epoch(&self) -> u64 {
        self.drift_edit_epoch
    }

    pub fn set_bitstream_mode(&mut self, enabled: bool) {
        self.bitstream_mode = enabled;
        if enabled {
            self.integral_ppm = 0.0;
            self.current_ppm = 0.0;
        }
    }

    pub fn bitstream_drift_sample(&self) -> BitstreamDriftSample {
        BitstreamDriftSample {
            drift_us: self.last_drift_us,
            clock_uncertainty_us: self.last_clock_uncertainty_us,
            last_timing_avr_us: self.last_timing_avr_us,
        }
    }

    /// Clears only transient dwell / damped cached estimate after a discrete bitstream edit;
    /// preserves persistent `record_emitted()` ring history and bumps `drift_edit_epoch`.
    pub fn notify_discrete_edit(&mut self) {
        self.excessive_drift_since_us = None;
        self.last_drift_us = 0;
        self.drift_edit_epoch = self.drift_edit_epoch.wrapping_add(1);
    }

    pub fn record_emitted(&mut self, t_mlp_avr_us: i64, media_pts_us: i64) {
        if self.ring.len() >= DRIFT_RING_CAPACITY {
            self.ring.pop_front();
        }
        self.ring.push_back(EmittedPtsPoint {
            t_mlp_avr_us,
            media_pts_us,
            rate_ppm: self.current_ppm,
        });
    }

    pub fn ring_len(&self) -> usize {
        self.ring.len()
    }

    /// Inverse lookup mapping a decoded media timestamp (`pts_us`) to its expected acoustic arrival
    /// time `t_mlp_avr_us` using the emitted ring history (for Phase 3 Auto-Sync reference alignment).
    pub fn expected_mlp_avr_us_for_pts(&self, pts_us: i64) -> Option<i64> {
        let first = self.ring.front()?;
        let last = self.ring.back()?;
        if pts_us <= first.media_pts_us {
            let dpts = pts_us - first.media_pts_us;
            let scale = 1.0 + first.rate_ppm * 1e-6;
            return Some(first.t_mlp_avr_us + (dpts as f64 / scale).round() as i64);
        }
        if pts_us >= last.media_pts_us {
            let dpts = pts_us - last.media_pts_us;
            if dpts > MAX_EMITTED_EXTRAPOLATION_US {
                return None;
            }
            let scale = 1.0 + last.rate_ppm * 1e-6;
            return Some(last.t_mlp_avr_us + (dpts as f64 / scale).round() as i64);
        }
        for (a, b) in self.ring.iter().zip(self.ring.iter().skip(1)) {
            if pts_us >= a.media_pts_us && pts_us <= b.media_pts_us {
                let span = (b.media_pts_us - a.media_pts_us).max(1) as f64;
                let frac = (pts_us - a.media_pts_us) as f64 / span;
                let t = a.t_mlp_avr_us as f64 + frac * (b.t_mlp_avr_us - a.t_mlp_avr_us) as f64;
                return Some(t.round() as i64);
            }
        }
        None
    }

    /// Returns `true` if no emitted audio timestamp exists or the last recorded emission is older
    /// than `max_age_us` relative to `now_avr_us`.
    pub fn is_emitted_stale(&self, now_avr_us: i64, max_age_us: i64) -> bool {
        match self.ring.back() {
            Some(last) => now_avr_us.saturating_sub(last.t_mlp_avr_us) > max_age_us.max(0),
            None => true,
        }
    }

    pub fn last_emitted_avr_us(&self) -> Option<i64> {
        self.ring.back().map(|p| p.t_mlp_avr_us)
    }

    pub fn audio_heard_pts_us(&self, visible_avr_us: i64) -> Option<i64> {
        let first = self.ring.front()?;
        let last = self.ring.back()?;
        if visible_avr_us <= first.t_mlp_avr_us {
            let dt = visible_avr_us - first.t_mlp_avr_us;
            let scale = 1.0 + first.rate_ppm * 1e-6;
            return Some(first.media_pts_us + (dt as f64 * scale).round() as i64);
        }
        if visible_avr_us >= last.t_mlp_avr_us {
            let dt = visible_avr_us - last.t_mlp_avr_us;
            if dt > MAX_EMITTED_EXTRAPOLATION_US {
                return None;
            }
            let scale = 1.0 + last.rate_ppm * 1e-6;
            return Some(last.media_pts_us + (dt as f64 * scale).round() as i64);
        }
        for pair in self.ring.iter().zip(self.ring.iter().skip(1)) {
            let (a, b) = pair;
            if visible_avr_us >= a.t_mlp_avr_us && visible_avr_us <= b.t_mlp_avr_us {
                let span = (b.t_mlp_avr_us - a.t_mlp_avr_us).max(1) as f64;
                let frac = (visible_avr_us - a.t_mlp_avr_us) as f64 / span;
                let pts = a.media_pts_us as f64 + frac * (b.media_pts_us - a.media_pts_us) as f64;
                return Some(pts.round() as i64);
            }
        }
        None
    }

    /// Evaluates a `2 Hz` `playback.video_timing` beacon.
    /// Returns `(drift_us, resampler_ppm, should_emit_resync_required)`.
    pub fn on_video_timing(
        &mut self,
        media_pts_us: i64,
        visible_avr_us: i64,
        clock_uncertainty_us: i64,
        now_avr_us: i64,
        dt_s: f64,
    ) -> (i64, f64, bool) {
        self.last_clock_uncertainty_us = clock_uncertainty_us;
        self.last_timing_avr_us = now_avr_us;
        let Some(heard_pts) = self.audio_heard_pts_us(visible_avr_us) else {
            return (0, self.current_ppm, false);
        };
        let drift_us = media_pts_us - heard_pts;
        self.last_drift_us = drift_us;

        // Freeze integration if clock uncertainty > 5_000 µs or inside [-10_000, +15_000] µs deadband.
        if clock_uncertainty_us > UNCERTAINTY_FREEZE_US {
            return (drift_us, self.current_ppm, false);
        }

        // Check sustained > 80_000 µs drift for > 1_000 ms -> resync_required (max 3 / 30 s)
        let mut emit_resync = false;
        if drift_us.abs() > RESYNC_DRIFT_THRESHOLD_US {
            let since = *self.excessive_drift_since_us.get_or_insert(now_avr_us);
            if now_avr_us - since > RESYNC_SUSTAIN_MS * 1_000 {
                // Prune older than 30 s
                while self
                    .resync_timestamps_us
                    .front()
                    .is_some_and(|t| now_avr_us - *t > 30_000_000)
                {
                    self.resync_timestamps_us.pop_front();
                }
                if self.resync_timestamps_us.len() < MAX_RESYNC_PER_30S {
                    self.resync_timestamps_us.push_back(now_avr_us);
                    self.excessive_drift_since_us = Some(now_avr_us);
                    emit_resync = true;
                }
            }
        } else {
            self.excessive_drift_since_us = None;
        }

        if self.bitstream_mode {
            self.integral_ppm = 0.0;
            self.current_ppm = 0.0;
            return (drift_us, 0.0, emit_resync);
        }

        if (DEADBAND_NEG_US..=DEADBAND_POS_US).contains(&drift_us) {
            return (drift_us, self.current_ppm, emit_resync);
        }

        // Heavily damped slow PI loop (tau >= 5-10s), clamped to +/-100 ppm.
        let err_us = if drift_us > DEADBAND_POS_US {
            (drift_us - DEADBAND_POS_US) as f64
        } else {
            (drift_us - DEADBAND_NEG_US) as f64
        };
        let kp = 1.0 / (self.tau_s * 1_000.0); // 1 ms error -> ~0.125 ppm
        let ki = kp / self.tau_s;
        let dt = dt_s.clamp(0.05, 2.0);
        self.integral_ppm = (self.integral_ppm + err_us * ki * dt).clamp(-MAX_RESAMPLER_PPM, MAX_RESAMPLER_PPM);
        self.current_ppm = (err_us * kp + self.integral_ppm).clamp(-MAX_RESAMPLER_PPM, MAX_RESAMPLER_PPM);

        (drift_us, self.current_ppm, emit_resync)
    }

    pub fn current_ppm(&self) -> f64 {
        self.current_ppm
    }

    pub fn last_drift_us(&self) -> i64 {
        self.last_drift_us
    }
}

/// Computes `(max_hw_delay_us, max_air_flight_us)` across the configured physical speakers so
/// `compute_causal_launch` accounts for the slowest speaker DAC and farthest acoustic path.
pub fn compute_room_timing_delays(profile: &RoomProfileResponse) -> (i64, i64) {
    let max_hw_us = profile
        .speakers
        .iter()
        .map(|s| s.fixed_hw_delay_us.clamp(0, crate::timing::MAX_HW_DELAY_US))
        .max()
        .unwrap_or(0);
    let max_dist_m = profile
        .speakers
        .iter()
        .filter_map(|s| {
            if s.coord_m.len() == 3 {
                let d = (s.coord_m[0].powi(2) + s.coord_m[1].powi(2) + s.coord_m[2].powi(2)).sqrt();
                if d.is_finite() && d > 0.1 {
                    Some(d)
                } else {
                    None
                }
            } else {
                None
            }
        })
        .fold(0.0_f64, f64::max);
    let max_air_flight_us = if max_dist_m > 0.1 {
        ((max_dist_m / 343.0) * 1_000_000.0).round().clamp(1_000.0, 35_000.0) as i64
    } else {
        9_000
    };
    (max_hw_us, max_air_flight_us)
}

/// Computes causal `t_dac_0` and `t_play_avr_us` + `LeadBreakdownUs` for `playback.ready`
/// using the unified canonical timing law (effective hardware delay shifts `t_play_avr_us`, not `t_dac_0`).
pub fn compute_causal_launch(
    now_avr_us: i64,
    decode_prime_us: i64,
    dsp_group_delay_us: i64,
    max_air_flight_us: i64,
    sendspin_buffer_us: i64,
    max_uncompensated_hw_us: i64,
    launch_margin_us: i64,
) -> (i64, i64, LeadBreakdownUs) {
    let (t_dac_0, t_play_avr_us, breakdown, _) = crate::timing::compute_unified_causal_launch(
        now_avr_us,
        decode_prime_us,
        dsp_group_delay_us,
        max_uncompensated_hw_us,
        max_air_flight_us,
        sendspin_buffer_us,
        0,
        launch_margin_us,
    );
    (t_dac_0, t_play_avr_us, breakdown)
}

struct PhysicalChannelState {
    config: RoomSpeakerConfig,
    eq_biquads: Vec<BiquadF64>,
    fir_taps: Vec<f32>,
    fir_history: Vec<f32>,
    fir_idx: usize,
    eq_bypass_delay: DelayLine,
    room_geom_delay: DelayLine,
    limiter_delay: DelayLine,
    trim_linear: f32,
    polarity_sign: f32,
}

impl PhysicalChannelState {
    fn new(
        config: RoomSpeakerConfig,
        eq_cfg: Option<&ChannelEqConfig>,
        eq_group_delay_us: i64,
        max_hw_delay_us: i64,
    ) -> Self {
        let eq_delay_samples = ((eq_group_delay_us.max(0) as f64) * BUS_SAMPLE_RATE_HZ as f64
            / 1_000_000.0)
            .round() as usize;
        let geom_delay_us = eq_cfg
            .map(|c| c.room_geom_delay_us)
            .unwrap_or(config.room_geom_delay_us)
            .max(0);
        // Align faster hardware DACs to the slowest configured speaker so multi-speaker wavefronts
        // emerge coherently at the exact same AVR timestamp.
        let hw_align_us = (max_hw_delay_us - config.fixed_hw_delay_us.clamp(0, crate::timing::MAX_HW_DELAY_US)).max(0);
        let total_align_us = geom_delay_us + hw_align_us;
        let align_samples = ((total_align_us as f64) * BUS_SAMPLE_RATE_HZ as f64 / 1_000_000.0)
            .round() as usize;
        let trim_db = config.trim_db;
        let polarity_invert = eq_cfg
            .map(|c| c.polarity_invert)
            .unwrap_or(config.polarity_invert);
        let fir_taps = eq_cfg.map(|c| c.fir_taps.clone()).unwrap_or_default();
        let fir_len = fir_taps.len().max(1);
        let biquads = eq_cfg.map(|c| c.biquads.clone()).unwrap_or_default();

        Self {
            config,
            eq_biquads: biquads,
            fir_taps,
            fir_history: vec![0.0; fir_len],
            fir_idx: 0,
            eq_bypass_delay: DelayLine::new(4800, eq_delay_samples),
            room_geom_delay: DelayLine::new(align_samples.max(4800), align_samples),
            limiter_delay: DelayLine::new(LIMITER_LOOKAHEAD_FRAMES + 16, LIMITER_LOOKAHEAD_FRAMES),
            trim_linear: 10.0_f32.powf((trim_db as f32) / 20.0),
            polarity_sign: if polarity_invert { -1.0 } else { 1.0 },
        }
    }

    fn is_lfe(&self) -> bool {
        self.config.role.to_ascii_uppercase().starts_with("LFE")
    }
}

#[derive(Debug, Clone)]
pub struct ProcessedPhysicalBlock {
    pub pts_us: i64,
    pub sample_rate_hz: u32,
    pub frames: usize,
    /// Per-speaker planar `f32` audio indexed matching `room_profile.speakers`.
    pub speaker_samples: Vec<(String, String, u32, Vec<f32>)>,
    /// Per-speaker pre-limiter clip flag (`shaped.abs() > LIMITER_CEILING_LINEAR`).
    pub speaker_clipped: Vec<bool>,
}

/// Live surround / height upmix mode controlled via `room.set_upmix_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum UpmixMode {
    #[default]
    Native = 0,
    AllChannelStereo = 1,
    DtsHeightUpmix = 2,
    NeuralHeight = 3,
}

impl UpmixMode {
    pub fn from_str_name(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "all_channel_stereo" => Self::AllChannelStereo,
            "dts_height_upmix" => Self::DtsHeightUpmix,
            "neural_height" => Self::NeuralHeight,
            _ => Self::Native,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::AllChannelStereo,
            2 => Self::DtsHeightUpmix,
            3 => Self::NeuralHeight,
            _ => Self::Native,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::AllChannelStereo => "all_channel_stereo",
            Self::DtsHeightUpmix => "dts_height_upmix",
            Self::NeuralHeight => "neural_height",
        }
    }
}

const CROSSOVER_RAMP_FRAMES: usize = 720; // 15 ms smooth fade on live crossover rebuild

/// Computes per-logical-bus crossover frequencies (clamped to `40..=200 Hz`) from room speakers.
pub fn compute_logical_crossovers(speakers: &[RoomSpeakerConfig]) -> [u16; LOGICAL_BUS_CHANNELS] {
    let default_hz = speakers
        .iter()
        .find(|s| !s.role.to_ascii_uppercase().starts_with("LFE"))
        .map(|s| s.crossover_hz.clamp(40, 200) as u16)
        .unwrap_or(80);
    let mut per_ch = [default_hz; LOGICAL_BUS_CHANNELS];
    for sp in speakers {
        if let Some(idx) = crate::spatial::role_to_logical_index(&sp.role) {
            if idx != ROLE_LFE {
                per_ch[idx] = sp.crossover_hz.clamp(40, 200) as u16;
            }
        }
    }
    per_ch
}

/// Core 48 kHz Theater Audio DSP Engine (`f32` bus / `f64` biquads, zero hot-path allocations).
pub struct TheaterDspEngine {
    main_hp: Vec<Lr4Filter>,
    main_lp: Vec<Lr4Filter>,
    lfe_apf: BiquadF64,
    crossover_hz_per_logical: [u16; LOGICAL_BUS_CHANNELS],
    crossover_ramp_remaining: usize,
    channels: Vec<PhysicalChannelState>,
    has_lfe_output: bool,
    has_downmix_role: bool,
    present_logical_mask: [bool; LOGICAL_BUS_CHANNELS],
    eq_profile: RoomEqProfile,
    eq_bypass: bool,
    eq_wet_gain: f32,
    upmix_mode: UpmixMode,
    upmix_hp_l: BiquadF64,
    upmix_hp_r: BiquadF64,
    upmix_hp_sl: BiquadF64,
    upmix_hp_sr: BiquadF64,
    upmix_delay_l: DelayLine,
    upmix_delay_r: DelayLine,
    master_volume: f64,
    max_safe_volume: f64,
    muted: bool,
    degraded_roles: HashMap<String, f32>, // 0.0 -> healthy, 1.0 -> fully rerouted
    mains_limiter_gain: f32,
    lfe_limiter_gain: f32,
    pub drift: VideoDriftController,
    scratch_logical: Vec<Vec<f32>>,
    scratch_outputs: Vec<Vec<f32>>,
}

impl TheaterDspEngine {
    pub fn new(profile: &RoomProfileResponse, eq_profile: RoomEqProfile, max_safe_volume: f64) -> Self {
        let crossover_hz_per_logical = compute_logical_crossovers(&profile.speakers);
        let lfe_apf_hz = crossover_hz_per_logical
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx != ROLE_LFE)
            .map(|(_, &hz)| hz)
            .min()
            .unwrap_or(80) as f64;
        let fs = BUS_SAMPLE_RATE_HZ as f64;
        let eq_delay = eq_profile
            .eq_group_delay_us
            .clamp(0, MAX_EQ_GROUP_DELAY_US);
        let (max_hw_delay_us, _) = compute_room_timing_delays(profile);

        let channels = profile
            .speakers
            .iter()
            .map(|sp| {
                let eq_cfg = eq_profile.channels.get(&sp.role.to_ascii_uppercase());
                PhysicalChannelState::new(sp.clone(), eq_cfg, eq_delay, max_hw_delay_us)
            })
            .collect::<Vec<_>>();

        let out_count = channels.len();
        let has_lfe_output = channels.iter().any(|c| c.is_lfe());
        let (has_downmix_role, present_logical_mask) = compute_role_presence(&channels);
        let main_hp = crossover_hz_per_logical
            .iter()
            .map(|&hz| Lr4Filter::highpass(hz as f64, fs))
            .collect();
        let main_lp = crossover_hz_per_logical
            .iter()
            .map(|&hz| Lr4Filter::lowpass(hz as f64, fs))
            .collect();
        Self {
            main_hp,
            main_lp,
            lfe_apf: BiquadF64::allpass_2nd(lfe_apf_hz, fs),
            crossover_hz_per_logical,
            crossover_ramp_remaining: 0,
            channels,
            has_lfe_output,
            has_downmix_role,
            present_logical_mask,
            eq_profile,
            eq_bypass: false,
            eq_wet_gain: 1.0,
            upmix_mode: UpmixMode::Native,
            upmix_hp_l: BiquadF64::highpass_butterworth(350.0, fs),
            upmix_hp_r: BiquadF64::highpass_butterworth(350.0, fs),
            upmix_hp_sl: BiquadF64::highpass_butterworth(350.0, fs),
            upmix_hp_sr: BiquadF64::highpass_butterworth(350.0, fs),
            upmix_delay_l: DelayLine::new(1024, (0.013 * fs) as usize), // 13 ms decorrelation
            upmix_delay_r: DelayLine::new(1024, (0.019 * fs) as usize), // 19 ms decorrelation
            master_volume: 0.75_f64.min(max_safe_volume),
            max_safe_volume,
            muted: false,
            degraded_roles: HashMap::new(),
            mains_limiter_gain: 1.0,
            lfe_limiter_gain: 1.0,
            drift: VideoDriftController::default(),
            scratch_logical: vec![vec![0.0; DSP_BLOCK_FRAMES]; LOGICAL_BUS_CHANNELS],
            scratch_outputs: vec![vec![0.0; DSP_BLOCK_FRAMES]; out_count],
        }
    }

    /// Total common-mode `dsp_group_delay_us` (always `eq_group_delay_us + 5_000 µs` lookahead,
    /// invariant under `EQ Bypass` toggle!).
    pub fn dsp_group_delay_us(&self) -> i64 {
        (self.eq_profile.eq_group_delay_us.clamp(0, MAX_EQ_GROUP_DELAY_US) + LIMITER_LOOKAHEAD_US)
            .min(MAX_DSP_GROUP_DELAY_US)
    }

    pub fn eq_bypass(&self) -> bool {
        self.eq_bypass
    }

    /// Toggles `EQ Bypass` with strictly `0 µs` change to `dsp_group_delay_us`.
    pub fn set_eq_bypass(&mut self, bypass: bool) -> i64 {
        self.eq_bypass = bypass;
        self.dsp_group_delay_us()
    }

    pub fn upmix_mode(&self) -> UpmixMode {
        self.upmix_mode
    }

    pub fn set_upmix_mode(&mut self, mode: UpmixMode) {
        self.upmix_mode = mode;
    }

    pub fn set_volume(&mut self, volume: f64, muted: bool) -> (f64, bool) {
        self.master_volume = volume.clamp(0.0, self.max_safe_volume);
        self.muted = muted;
        (self.master_volume, self.muted)
    }

    pub fn mark_speaker_degraded(&mut self, role: &str, degraded: bool) {
        let key = role.to_ascii_uppercase();
        if degraded {
            self.degraded_roles.entry(key).or_insert(0.0);
        } else {
            self.degraded_roles.remove(&key);
        }
    }

    pub fn channel_crossover_hz(&self, logical_idx: usize) -> u16 {
        self.crossover_hz_per_logical
            .get(logical_idx)
            .copied()
            .unwrap_or(80)
    }

    /// Rebuilds changed LR4 crossover filters from updated speaker configurations and arms a
    /// 15 ms cosine gain ramp to prevent audible clicks during live playback.
    pub fn update_crossovers(&mut self, speakers: &[RoomSpeakerConfig]) {
        let next = compute_logical_crossovers(speakers);
        self.update_crossovers_hz(&next);
    }

    /// Rebuilds changed LR4 crossover filters from a raw 12-channel Hz array.
    pub fn update_crossovers_hz(&mut self, next: &[u16; LOGICAL_BUS_CHANNELS]) {
        let fs = BUS_SAMPLE_RATE_HZ as f64;
        let mut any_changed = false;
        for (ch, &raw_hz) in next.iter().enumerate().take(LOGICAL_BUS_CHANNELS) {
            let hz = raw_hz.clamp(40, 200);
            if self.crossover_hz_per_logical[ch] != hz {
                self.crossover_hz_per_logical[ch] = hz;
                self.main_hp[ch] = Lr4Filter::highpass(hz as f64, fs);
                self.main_lp[ch] = Lr4Filter::lowpass(hz as f64, fs);
                any_changed = true;
            }
        }
        if any_changed {
            let lfe_apf_hz = self
                .crossover_hz_per_logical
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx != ROLE_LFE)
                .map(|(_, &hz)| hz)
                .min()
                .unwrap_or(80) as f64;
            self.lfe_apf = BiquadF64::allpass_2nd(lfe_apf_hz, fs);
            self.crossover_ramp_remaining = CROSSOVER_RAMP_FRAMES;
        }
    }

    pub fn swap_eq_profile(&mut self, profile: &RoomProfileResponse, eq_profile: RoomEqProfile) {
        let eq_delay = eq_profile
            .eq_group_delay_us
            .clamp(0, MAX_EQ_GROUP_DELAY_US);
        let (max_hw_delay_us, _) = compute_room_timing_delays(profile);
        self.eq_profile = eq_profile;
        self.channels = profile
            .speakers
            .iter()
            .map(|sp| {
                let eq_cfg = self.eq_profile.channels.get(&sp.role.to_ascii_uppercase());
                PhysicalChannelState::new(sp.clone(), eq_cfg, eq_delay, max_hw_delay_us)
            })
            .collect();
        self.has_lfe_output = self.channels.iter().any(|c| c.is_lfe());
        let (has_downmix_role, present_logical_mask) = compute_role_presence(&self.channels);
        self.has_downmix_role = has_downmix_role;
        self.present_logical_mask = present_logical_mask;
        self.update_crossovers(&profile.speakers);
        self.scratch_outputs = vec![vec![0.0; DSP_BLOCK_FRAMES]; self.channels.len()];
    }

    pub fn process_block(&mut self, input: &LogicalAudioBlock) -> ProcessedPhysicalBlock {
        let frames = input.frames;
        for ch in 0..LOGICAL_BUS_CHANNELS {
            if self.scratch_logical[ch].len() < frames {
                self.scratch_logical[ch].resize(frames, 0.0);
            }
            for f in 0..frames {
                // Only apply the -10 dB mains headroom pad when a physical LFE* output is present
                // (+10 dB LFE headroom); full-range mono/stereo targets downmix without attenuation.
                let scale = if !self.has_lfe_output || ch == ROLE_LFE {
                    1.0
                } else {
                    MAINS_HEADROOM_PAD_LINEAR
                };
                self.scratch_logical[ch][f] = input.channels[ch][f] * scale;
            }
        }

        // Milestone 4 live upmix modes (`all_channel_stereo`, `dts_height_upmix`, `neural_height`)
        if self.upmix_mode != UpmixMode::Native && !self.has_downmix_role {
            self.apply_upmix_mode(frames);
        }

        // Phase 2 static neighbor surround reroute (20 ms constant-power ramp upstream of crossover)
        let ramp_step = 1.0_f32 / (0.020 * BUS_SAMPLE_RATE_HZ as f32);
        let degraded_snapshot: Vec<(String, f32)> = self
            .degraded_roles
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (role_name, start_alpha) in degraded_snapshot {
            let Some(src_idx) = crate::spatial::role_to_logical_index(&role_name) else {
                continue;
            };
            let targets = static_neighbor_targets(&role_name);
            if targets.is_empty() {
                continue;
            }
            let split_gain = (1.0 / (targets.len() as f32)).sqrt();
            let mut alpha = start_alpha;
            for f in 0..frames {
                alpha = (alpha + ramp_step).min(1.0);
                let src = self.scratch_logical[src_idx][f];
                let redirect_gain = (alpha * std::f32::consts::FRAC_PI_2).sin() * split_gain;
                let keep_gain = (alpha * std::f32::consts::FRAC_PI_2).cos();
                self.scratch_logical[src_idx][f] = src * keep_gain;
                for &dst in targets {
                    self.scratch_logical[dst][f] += src * redirect_gain;
                }
            }
            if let Some(entry) = self.degraded_roles.get_mut(&role_name) {
                *entry = alpha;
            }
        }

        // Adaptive multi-speaker missing-channel folding (e.g. 5.1/7.1 movie -> 2.0 FL+FR phantom
        // center + surround/height/LFE fold-down). Skipped when explicit downmix roles
        // (MONO / STEREO_L / STEREO_R) are active because they already sum all 12 channels.
        if !self.has_downmix_role {
            let p = self.present_logical_mask;
            let has_lr = p[ROLE_FL] && p[ROLE_FR];
            const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;

            // Fold missing height channels into their corresponding bed channels first
            if !p[ROLE_TFL] && p[ROLE_FL] {
                for f in 0..frames {
                    let s = self.scratch_logical[ROLE_TFL][f];
                    self.scratch_logical[ROLE_FL][f] += s * INV_SQRT2;
                }
            }
            if !p[ROLE_TFR] && p[ROLE_FR] {
                for f in 0..frames {
                    let s = self.scratch_logical[ROLE_TFR][f];
                    self.scratch_logical[ROLE_FR][f] += s * INV_SQRT2;
                }
            }
            if !p[ROLE_TBL] {
                let dst = if p[ROLE_BL] {
                    Some(ROLE_BL)
                } else if p[ROLE_SL] {
                    Some(ROLE_SL)
                } else if p[ROLE_FL] {
                    Some(ROLE_FL)
                } else {
                    None
                };
                if let Some(d) = dst {
                    for f in 0..frames {
                        let s = self.scratch_logical[ROLE_TBL][f];
                        self.scratch_logical[d][f] += s * INV_SQRT2;
                    }
                }
            }
            if !p[ROLE_TBR] {
                let dst = if p[ROLE_BR] {
                    Some(ROLE_BR)
                } else if p[ROLE_SR] {
                    Some(ROLE_SR)
                } else if p[ROLE_FR] {
                    Some(ROLE_FR)
                } else {
                    None
                };
                if let Some(d) = dst {
                    for f in 0..frames {
                        let s = self.scratch_logical[ROLE_TBR][f];
                        self.scratch_logical[d][f] += s * INV_SQRT2;
                    }
                }
            }

            // Fold missing rear surrounds (BL/BR) into side surrounds (SL/SR) or fronts (FL/FR)
            if !p[ROLE_BL] {
                let dst = if p[ROLE_SL] { Some(ROLE_SL) } else if p[ROLE_FL] { Some(ROLE_FL) } else { None };
                if let Some(d) = dst {
                    for f in 0..frames {
                        let s = self.scratch_logical[ROLE_BL][f];
                        self.scratch_logical[d][f] += s * INV_SQRT2;
                    }
                }
            }
            if !p[ROLE_BR] {
                let dst = if p[ROLE_SR] { Some(ROLE_SR) } else if p[ROLE_FR] { Some(ROLE_FR) } else { None };
                if let Some(d) = dst {
                    for f in 0..frames {
                        let s = self.scratch_logical[ROLE_BR][f];
                        self.scratch_logical[d][f] += s * INV_SQRT2;
                    }
                }
            }

            // Fold missing side surrounds (SL/SR) into fronts (FL/FR)
            if !p[ROLE_SL] && p[ROLE_FL] {
                for f in 0..frames {
                    let s = self.scratch_logical[ROLE_SL][f];
                    self.scratch_logical[ROLE_FL][f] += s * INV_SQRT2;
                }
            }
            if !p[ROLE_SR] && p[ROLE_FR] {
                for f in 0..frames {
                    let s = self.scratch_logical[ROLE_SR][f];
                    self.scratch_logical[ROLE_FR][f] += s * INV_SQRT2;
                }
            }

            // Phantom center: fold missing FC dialogue equally into FL + FR at -3 dB
            if !p[ROLE_FC] && has_lr {
                for f in 0..frames {
                    let c = self.scratch_logical[ROLE_FC][f] * INV_SQRT2;
                    self.scratch_logical[ROLE_FL][f] += c;
                    self.scratch_logical[ROLE_FR][f] += c;
                }
            }

            // Fold missing LFE gently (-6 dB) into FL + FR when no dedicated subwoofer is paired
            if !self.has_lfe_output && has_lr {
                for f in 0..frames {
                    let sub = self.scratch_logical[ROLE_LFE][f] * 0.5;
                    self.scratch_logical[ROLE_FL][f] += sub;
                    self.scratch_logical[ROLE_FR][f] += sub;
                }
            }
        }

        // Always-on 24 dB/oct LR4 bass management when an LFE* subwoofer output is present;
        // skipped for full-range single-speaker / 2.0 stereo targets so < 80 Hz bass is preserved.
        if self.has_lfe_output {
            for f in 0..frames {
                let mut bass_sum = 0.0_f32;
                for ch in 0..LOGICAL_BUS_CHANNELS {
                    if ch == ROLE_LFE {
                        continue;
                    }
                    let x = self.scratch_logical[ch][f];
                    let hp = self.main_hp[ch].process(x);
                    let lp = self.main_lp[ch].process(x);
                    self.scratch_logical[ch][f] = hp;
                    bass_sum += lp;
                }
                if self.crossover_ramp_remaining > 0 {
                    let done = CROSSOVER_RAMP_FRAMES.saturating_sub(self.crossover_ramp_remaining);
                    let phase = done as f32 / CROSSOVER_RAMP_FRAMES as f32;
                    let gain = 0.5 * (1.0 - (std::f32::consts::PI * phase).cos());
                    for ch in 0..LOGICAL_BUS_CHANNELS {
                        if ch != ROLE_LFE {
                            self.scratch_logical[ch][f] *= gain;
                        }
                    }
                    bass_sum *= gain;
                    self.crossover_ramp_remaining -= 1;
                }
                let lfe_aligned = self.lfe_apf.process(self.scratch_logical[ROLE_LFE][f]);
                self.scratch_logical[ROLE_LFE][f] = lfe_aligned + bass_sum;
            }
        }

        // Perceptual volume curve (quadratic taper, 0 when muted)
        let vol_gain = if self.muted {
            0.0_f32
        } else {
            let v = self.master_volume.clamp(0.0, self.max_safe_volume) as f32;
            v * v
        };

        let eq_target_wet = if self.eq_bypass { 0.0_f32 } else { 1.0_f32 };
        let eq_step = 1.0_f32 / (0.015 * BUS_SAMPLE_RATE_HZ as f32); // 15 ms crossfade

        for out in &mut self.scratch_outputs {
            if out.len() < frames {
                out.resize(frames, 0.0);
            }
        }

        let num_ch = self.channels.len();
        let mut speaker_clipped = vec![false; num_ch];
        for f in 0..frames {
            // Advance smooth wet/dry crossfade
            if (self.eq_wet_gain - eq_target_wet).abs() > 1e-6 {
                if self.eq_wet_gain < eq_target_wet {
                    self.eq_wet_gain = (self.eq_wet_gain + eq_step).min(eq_target_wet);
                } else {
                    self.eq_wet_gain = (self.eq_wet_gain - eq_step).max(eq_target_wet);
                }
            }
            let wet = self.eq_wet_gain;
            let dry = 1.0 - wet;

            let mut mains_peak = 0.0_f32;
            let mut lfe_peak = 0.0_f32;

            // Compute pre-limiter sample + track lookahead peaks (mains-linked, LFE-decoupled)
            for (idx, clipped_flag) in speaker_clipped.iter_mut().enumerate().take(num_ch) {
                let ch = &mut self.channels[idx];
                let raw_in = if ch.config.role.eq_ignore_ascii_case("MONO") {
                    downmix_mono_sample(&self.scratch_logical, f)
                } else if ch.config.role.eq_ignore_ascii_case("STEREO_L") {
                    downmix_stereo_left_sample(&self.scratch_logical, f)
                } else if ch.config.role.eq_ignore_ascii_case("STEREO_R") {
                    downmix_stereo_right_sample(&self.scratch_logical, f)
                } else {
                    let logical_idx = crate::spatial::role_to_logical_index(&ch.config.role)
                        .unwrap_or(ROLE_FL);
                    self.scratch_logical[logical_idx][f]
                };

                // Wet path (biquads + optional FIR)
                let mut wet_sample = raw_in;
                for bq in &mut ch.eq_biquads {
                    wet_sample = bq.process(wet_sample);
                }
                if !ch.fir_taps.is_empty() {
                    let len = ch.fir_history.len();
                    ch.fir_history[ch.fir_idx] = wet_sample;
                    let mut acc = 0.0_f32;
                    for (k, &tap) in ch.fir_taps.iter().enumerate() {
                        let hist_i = (ch.fir_idx + len - k) % len;
                        acc += ch.fir_history[hist_i] * tap;
                    }
                    ch.fir_idx = (ch.fir_idx + 1) % len;
                    wet_sample = acc;
                }

                // Dry path padded by exact `eq_group_delay_us` -> 0 µs lip-sync delta on EQ Bypass!
                let dry_sample = ch.eq_bypass_delay.process(raw_in);
                let eq_out = wet * wet_sample + dry * dry_sample;

                // Polarity -> trim -> room_geom_delay_us -> master volume
                let shaped = ch.room_geom_delay.process(eq_out * ch.polarity_sign * ch.trim_linear) * vol_gain;
                let abs_shaped = shaped.abs();
                if abs_shaped > LIMITER_CEILING_LINEAR {
                    *clipped_flag = true;
                }

                if ch.is_lfe() {
                    lfe_peak = lfe_peak.max(abs_shaped);
                } else {
                    mains_peak = mains_peak.max(abs_shaped);
                }
                let delayed_for_limiter = ch.limiter_delay.process(shaped);
                self.scratch_outputs[idx][f] = delayed_for_limiter;
            }

            // Always-on -1.5 dBFS 5 ms lookahead sample-peak limiter (mains-linked, LFE-decoupled)
            let target_mains_g = if mains_peak > LIMITER_CEILING_LINEAR {
                LIMITER_CEILING_LINEAR / mains_peak
            } else {
                1.0
            };
            let target_lfe_g = if lfe_peak > LIMITER_CEILING_LINEAR {
                LIMITER_CEILING_LINEAR / lfe_peak
            } else {
                1.0
            };
            // Fast attack (instant clamp if needed), smooth release (~50 ms)
            let release_coeff = 0.9995_f32;
            self.mains_limiter_gain = if target_mains_g < self.mains_limiter_gain {
                target_mains_g
            } else {
                self.mains_limiter_gain * release_coeff + target_mains_g * (1.0 - release_coeff)
            };
            self.lfe_limiter_gain = if target_lfe_g < self.lfe_limiter_gain {
                target_lfe_g
            } else {
                self.lfe_limiter_gain * release_coeff + target_lfe_g * (1.0 - release_coeff)
            };

            for idx in 0..num_ch {
                let g = if self.channels[idx].is_lfe() {
                    self.lfe_limiter_gain
                } else {
                    self.mains_limiter_gain
                };
                let limited = (self.scratch_outputs[idx][f] * g)
                    .clamp(-LIMITER_CEILING_LINEAR, LIMITER_CEILING_LINEAR);
                self.scratch_outputs[idx][f] = limited;
            }
        }

        let speaker_samples = self
            .channels
            .iter()
            .enumerate()
            .map(|(i, ch)| {
                (
                    ch.config.role.clone(),
                    ch.config.client_id.clone(),
                    ch.config.channel_index,
                    self.scratch_outputs[i][..frames].to_vec(),
                )
            })
            .collect();

        ProcessedPhysicalBlock {
            pts_us: input.pts_us,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            frames,
            speaker_samples,
            speaker_clipped,
        }
    }

    /// Applies live surround/height upmix onto `self.scratch_logical` (zero heap allocations).
    fn apply_upmix_mode(&mut self, frames: usize) {
        let p = self.present_logical_mask;
        let energy = |ch: usize, buf: &[Vec<f32>]| -> f32 {
            let mut sum = 0.0_f32;
            for &s in buf[ch].iter().take(frames) {
                sum += s * s;
            }
            sum
        };
        let lr_energy = energy(ROLE_FL, &self.scratch_logical) + energy(ROLE_FR, &self.scratch_logical);
        if lr_energy < 1e-10 {
            return;
        }
        let fc_silent = energy(ROLE_FC, &self.scratch_logical) < lr_energy * 1e-4;
        let surr_silent = (energy(ROLE_SL, &self.scratch_logical)
            + energy(ROLE_SR, &self.scratch_logical)
            + energy(ROLE_BL, &self.scratch_logical)
            + energy(ROLE_BR, &self.scratch_logical))
            < lr_energy * 1e-4;
        let height_silent = (energy(ROLE_TFL, &self.scratch_logical)
            + energy(ROLE_TFR, &self.scratch_logical)
            + energy(ROLE_TBL, &self.scratch_logical)
            + energy(ROLE_TBR, &self.scratch_logical))
            < lr_energy * 1e-4;

        match self.upmix_mode {
            UpmixMode::Native => {}
            UpmixMode::AllChannelStereo => {
                const SURR_GAIN: f32 = std::f32::consts::FRAC_1_SQRT_2; // -3 dB
                const CENTER_FILL: f32 = 0.3536; // -9 dB per side -> -3 dB mono sum
                for f in 0..frames {
                    let fl = self.scratch_logical[ROLE_FL][f];
                    let fr = self.scratch_logical[ROLE_FR][f];
                    if surr_silent {
                        if p[ROLE_SL] {
                            self.scratch_logical[ROLE_SL][f] = fl * SURR_GAIN;
                        }
                        if p[ROLE_SR] {
                            self.scratch_logical[ROLE_SR][f] = fr * SURR_GAIN;
                        }
                        if p[ROLE_BL] {
                            self.scratch_logical[ROLE_BL][f] = fl * SURR_GAIN;
                        }
                        if p[ROLE_BR] {
                            self.scratch_logical[ROLE_BR][f] = fr * SURR_GAIN;
                        }
                    }
                    if fc_silent && p[ROLE_FC] {
                        self.scratch_logical[ROLE_FC][f] = (fl + fr) * CENTER_FILL;
                    }
                }
            }
            UpmixMode::DtsHeightUpmix | UpmixMode::NeuralHeight => {
                // Decorrelated high-passed ambience extraction for heights (and stereo->surround
                // when surrounds are silent). NeuralHeight uses slightly richer overhead ambience.
                let height_gain: f32 = if self.upmix_mode == UpmixMode::NeuralHeight {
                    0.50
                } else {
                    0.42
                };
                let surr_diff_gain: f32 = 0.45;
                for f in 0..frames {
                    let fl = self.scratch_logical[ROLE_FL][f];
                    let fr = self.scratch_logical[ROLE_FR][f];
                    let fc = self.scratch_logical[ROLE_FC][f];
                    // Decorrelate side ambience by subtracting correlated center/dialogue energy
                    let diff_l = fl - 0.5 * fc - 0.35 * fr;
                    let diff_r = fr - 0.5 * fc - 0.35 * fl;
                    let hp_l = self.upmix_hp_l.process(diff_l);
                    let hp_r = self.upmix_hp_r.process(diff_r);
                    let dec_l = self.upmix_delay_l.process(hp_l);
                    let dec_r = self.upmix_delay_r.process(hp_r);

                    if surr_silent {
                        if p[ROLE_SL] {
                            self.scratch_logical[ROLE_SL][f] = dec_l * surr_diff_gain;
                        }
                        if p[ROLE_SR] {
                            self.scratch_logical[ROLE_SR][f] = dec_r * surr_diff_gain;
                        }
                        if p[ROLE_BL] {
                            self.scratch_logical[ROLE_BL][f] = dec_l * (surr_diff_gain * 0.8);
                        }
                        if p[ROLE_BR] {
                            self.scratch_logical[ROLE_BR][f] = dec_r * (surr_diff_gain * 0.8);
                        }
                    }

                    if height_silent {
                        if p[ROLE_TFL] {
                            self.scratch_logical[ROLE_TFL][f] = dec_l * height_gain;
                        }
                        if p[ROLE_TFR] {
                            self.scratch_logical[ROLE_TFR][f] = dec_r * height_gain;
                        }
                        let rear_l = self
                            .upmix_hp_sl
                            .process(self.scratch_logical[ROLE_SL][f] + 0.5 * dec_l);
                        let rear_r = self
                            .upmix_hp_sr
                            .process(self.scratch_logical[ROLE_SR][f] + 0.5 * dec_r);
                        if p[ROLE_TBL] {
                            self.scratch_logical[ROLE_TBL][f] = rear_l * (height_gain * 0.85);
                        }
                        if p[ROLE_TBR] {
                            self.scratch_logical[ROLE_TBR][f] = rear_r * (height_gain * 0.85);
                        }
                    }
                }
            }
        }
    }
}

fn compute_role_presence(channels: &[PhysicalChannelState]) -> (bool, [bool; LOGICAL_BUS_CHANNELS]) {
    let mut has_downmix = false;
    let mut mask = [false; LOGICAL_BUS_CHANNELS];
    for ch in channels {
        if crate::spatial::is_downmix_role(&ch.config.role) {
            has_downmix = true;
        }
        if let Some(idx) = crate::spatial::role_to_logical_index(&ch.config.role) {
            mask[idx] = true;
        }
    }
    (has_downmix, mask)
}

#[inline]
fn downmix_mono_sample(logical: &[Vec<f32>], f: usize) -> f32 {
    let fl = logical[ROLE_FL][f];
    let fr = logical[ROLE_FR][f];
    let fc = logical[ROLE_FC][f];
    let lfe = logical[ROLE_LFE][f];
    let sl = logical[ROLE_SL][f];
    let sr = logical[ROLE_SR][f];
    let bl = logical[ROLE_BL][f];
    let br = logical[ROLE_BR][f];
    let tfl = logical[ROLE_TFL][f];
    let tfr = logical[ROLE_TFR][f];
    let tbl = logical[ROLE_TBL][f];
    let tbr = logical[ROLE_TBR][f];
    // ITU-R BS.775-3 / cinema-safe mono downmix preserving dialogue + full-range LFE gently
    0.35 * (fl + fr)
        + 0.50 * fc
        + 0.25 * (sl + sr + bl + br)
        + 0.18 * (tfl + tfr + tbl + tbr)
        + 0.25 * lfe
}

#[inline]
fn downmix_stereo_left_sample(logical: &[Vec<f32>], f: usize) -> f32 {
    0.50 * logical[ROLE_FL][f]
        + 0.3536 * logical[ROLE_FC][f]
        + 0.3536 * (logical[ROLE_SL][f] + logical[ROLE_BL][f])
        + 0.25 * (logical[ROLE_TFL][f] + logical[ROLE_TBL][f])
        + 0.20 * logical[ROLE_LFE][f]
}

#[inline]
fn downmix_stereo_right_sample(logical: &[Vec<f32>], f: usize) -> f32 {
    0.50 * logical[ROLE_FR][f]
        + 0.3536 * logical[ROLE_FC][f]
        + 0.3536 * (logical[ROLE_SR][f] + logical[ROLE_BR][f])
        + 0.25 * (logical[ROLE_TFR][f] + logical[ROLE_TBR][f])
        + 0.20 * logical[ROLE_LFE][f]
}

#[inline]
fn catmull_rom(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    if t.abs() < 1e-7 {
        return p1;
    }
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

/// Zero-allocation 12-channel cubic-Hermite continuous drift micro-resampler (`±100 ppm`).
pub struct DriftMicroResampler {
    ring: Vec<VecDeque<f32>>,
    frac_pos: f64,
    out_channels: Vec<Vec<f32>>,
}

impl Default for DriftMicroResampler {
    fn default() -> Self {
        Self::new()
    }
}

impl DriftMicroResampler {
    pub fn new() -> Self {
        let mut ring = Vec::with_capacity(LOGICAL_BUS_CHANNELS);
        for _ in 0..LOGICAL_BUS_CHANNELS {
            let mut dq = VecDeque::with_capacity(4096);
            dq.push_back(0.0); // Preload past-1 sample so ring[ch][1] is frame 0
            ring.push(dq);
        }
        Self {
            ring,
            frac_pos: 0.0,
            out_channels: vec![vec![0.0; DSP_BLOCK_FRAMES]; LOGICAL_BUS_CHANNELS],
        }
    }

    pub fn reset(&mut self) {
        for dq in &mut self.ring {
            dq.clear();
            dq.push_back(0.0);
        }
        self.frac_pos = 0.0;
    }

    pub fn buffered_frames(&self) -> usize {
        self.ring[0].len().saturating_sub(1)
    }

    pub fn can_pull_480(&self) -> bool {
        // Max step is 1.0001; over 480 frames need up to 480.05 + index 3 -> 486 elements in ring
        self.ring[0].len() >= DSP_BLOCK_FRAMES + 6
    }

    pub fn push_block(&mut self, block: &LogicalAudioBlock) {
        let chs = block.channels.len().min(LOGICAL_BUS_CHANNELS);
        for ch in 0..chs {
            self.ring[ch].extend(&block.channels[ch][..block.frames]);
        }
        for ch in chs..LOGICAL_BUS_CHANNELS {
            let next_len = self.ring[ch].len() + block.frames;
            self.ring[ch].resize(next_len, 0.0);
        }
    }

    pub fn push_silence(&mut self, frames: usize) {
        for ch in 0..LOGICAL_BUS_CHANNELS {
            let next_len = self.ring[ch].len() + frames;
            self.ring[ch].resize(next_len, 0.0);
        }
    }

    /// Returns `Some((480-frame LogicalAudioBlock, exact_input_frames_consumed))` when enough
    /// lookahead frames are buffered, or `None` if more input frames should be decoded first.
    pub fn pull_480_frames(&mut self, ppm: f64, out_pts_us: i64) -> Option<(LogicalAudioBlock, f64)> {
        if !self.can_pull_480() {
            return None;
        }
        let clamped_ppm = ppm.clamp(-MAX_RESAMPLER_PPM, MAX_RESAMPLER_PPM);
        let step = 1.0 + clamped_ppm * 1e-6;
        let mut total_consumed = 0.0_f64;

        for out in &mut self.out_channels {
            if out.len() != DSP_BLOCK_FRAMES {
                out.resize(DSP_BLOCK_FRAMES, 0.0);
            }
        }

        for f in 0..DSP_BLOCK_FRAMES {
            let t = self.frac_pos as f32;
            for ch in 0..LOGICAL_BUS_CHANNELS {
                let dq = &self.ring[ch];
                self.out_channels[ch][f] = catmull_rom(dq[0], dq[1], dq[2], dq[3], t);
            }
            self.frac_pos += step;
            total_consumed += step;
            while self.frac_pos >= 1.0 {
                for ch in 0..LOGICAL_BUS_CHANNELS {
                    self.ring[ch].pop_front();
                }
                self.frac_pos -= 1.0;
            }
        }

        Some((
            LogicalAudioBlock {
                pts_us: out_pts_us,
                sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                frames: DSP_BLOCK_FRAMES,
                channels: self.out_channels.clone(),
            },
            total_consumed,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_eq_profile_has_active_filters_ignores_trims_and_delays_only() {
        let mut eq = RoomEqProfile::default();
        assert!(!eq.has_active_filters());

        eq.channels.insert(
            "FL".to_string(),
            ChannelEqConfig {
                role: "FL".to_string(),
                biquads: vec![BiquadF64::bypass()],
                fir_taps: vec![0.0, 1.0, 0.0],
                trim_db: -3.5,
                polarity_invert: true,
                room_geom_delay_us: 4_200,
            },
        );
        assert!(!eq.has_active_filters());

        eq.channels.get_mut("FL").unwrap().fir_taps = vec![0.0, 0.0];
        assert!(eq.has_active_filters());

        eq.channels.get_mut("FL").unwrap().fir_taps.clear();
        assert!(!eq.has_active_filters());

        eq.channels.get_mut("FL").unwrap().biquads.push(BiquadF64 {
            b0: 1.05,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        });
        assert!(eq.has_active_filters());
    }
}
