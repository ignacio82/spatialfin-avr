use crate::calibration_tier2::{
    generate_log_sweep, generate_reference_chirp, ActiveSweepPlan, REF_CHIRP_DURATION_S,
};
use crate::dsp::{Lr4Filter, LIMITER_CEILING_LINEAR};
use crate::sendspin::SendspinLiveHub;
use avr_protocol::{
    clock_boottime_us, RoomProfileResponse, BUS_SAMPLE_RATE_HZ, MAX_CALIBRATION_GAIN_DBFS,
};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// 10 ms frame quantum matching the canonical 48 kHz Sendspin bus.
pub const CALIBRATION_BLOCK_FRAMES: usize = 480;

/// Lead time (650 ms) before the first scheduled sample so 600 ms Sendspin buffers play sample 0 cleanly.
pub const CALIBRATION_LEAD_US: i64 = 650_000;

/// Converts `gain_dbfs` clamped to `[-60.0, MAX_CALIBRATION_GAIN_DBFS]` into linear peak amplitude.
pub fn dbfs_to_safe_linear(gain_dbfs: f64) -> f32 {
    let clamped = gain_dbfs.clamp(-60.0, MAX_CALIBRATION_GAIN_DBFS);
    10.0_f64.powf(clamped / 20.0) as f32
}

/// Generates a pleasant two-tone harmonic chime (`523.25 Hz` C5 -> `659.25 Hz` E5) scaled to `gain_dbfs`.
pub fn generate_chime_signal(sample_rate_hz: u32, duration_ms: u32, gain_dbfs: f64) -> Vec<f32> {
    let fs = sample_rate_hz.max(1) as f64;
    let total_samples = ((fs * duration_ms as f64) / 1_000.0).round().max(1.0) as usize;
    let amp = dbfs_to_safe_linear(gain_dbfs);
    let fade_samples = ((fs * 0.015).round() as usize).clamp(1, total_samples / 2 + 1);
    let split = total_samples / 2;
    let mut out = Vec::with_capacity(total_samples);
    let mut peak = 0.0_f32;

    for i in 0..total_samples {
        let freq = if i < split { 523.25 } else { 659.25 };
        let local_i = if i < split { i } else { i - split };
        let local_t = local_i as f64 / fs;
        let t = i as f64 / fs;

        let tone = (2.0 * PI * freq * t).sin() + 0.22 * (4.0 * PI * freq * t).sin();
        let note_decay = (-2.2 * local_t).exp();
        let attack = if local_i < fade_samples {
            0.5 * (1.0 - (PI * local_i as f64 / fade_samples as f64).cos())
        } else {
            1.0
        };
        let release = if i + fade_samples > total_samples {
            let rem = total_samples.saturating_sub(i);
            0.5 * (1.0 - (PI * rem as f64 / fade_samples as f64).cos())
        } else {
            1.0
        };

        let sample = (tone * note_decay * attack * release) as f32;
        peak = peak.max(sample.abs());
        out.push(sample);
    }

    if peak > 1e-6 {
        let scale = amp / peak;
        for s in &mut out {
            *s *= scale;
        }
    }
    out
}

/// Generates a two-note subwoofer bass chime (`55.0 Hz` A1 -> `73.42 Hz` D2) within a standard
/// LFE passband (`40–100 Hz`) so clicking **Chime** on `LFE1`/`LFE2` is clearly audible/felt
/// through subwoofer low-pass crossovers.
pub fn generate_lfe_chime_signal(
    sample_rate_hz: u32,
    duration_ms: u32,
    gain_dbfs: f64,
) -> Vec<f32> {
    let fs = sample_rate_hz.max(1) as f64;
    let total_samples = ((fs * duration_ms as f64) / 1_000.0).round().max(1.0) as usize;
    let amp = dbfs_to_safe_linear(gain_dbfs);
    let fade_samples = ((fs * 0.025).round() as usize).clamp(1, total_samples / 2 + 1);
    let split = total_samples / 2;
    let mut out = Vec::with_capacity(total_samples);
    let mut peak = 0.0_f32;

    for i in 0..total_samples {
        let freq = if i < split { 55.0 } else { 73.42 };
        let local_i = if i < split { i } else { i - split };
        let local_t = local_i as f64 / fs;
        let t = i as f64 / fs;

        let tone = (2.0 * PI * freq * t).sin();
        let note_decay = (-1.4 * local_t).exp();
        let attack = if local_i < fade_samples {
            0.5 * (1.0 - (PI * local_i as f64 / fade_samples as f64).cos())
        } else {
            1.0
        };
        let release = if i + fade_samples > total_samples {
            let rem = total_samples.saturating_sub(i);
            0.5 * (1.0 - (PI * rem as f64 / fade_samples as f64).cos())
        } else {
            1.0
        };

        let sample = (tone * note_decay * attack * release) as f32;
        peak = peak.max(sample.abs());
        out.push(sample);
    }

    if peak > 1e-6 {
        let scale = amp / peak;
        for s in &mut out {
            *s *= scale;
        }
    }
    out
}

/// Generates deterministic pink noise (xorshift64 + Paul Kellet 7-pole filter) with 20 ms fades.
pub fn generate_pink_noise_signal(
    sample_rate_hz: u32,
    duration_ms: u32,
    gain_dbfs: f64,
) -> Vec<f32> {
    let fs = sample_rate_hz.max(1) as f64;
    let total_samples = ((fs * duration_ms as f64) / 1_000.0).round().max(1.0) as usize;
    let amp = dbfs_to_safe_linear(gain_dbfs);
    let fade_samples = ((fs * 0.020).round() as usize).clamp(1, total_samples / 2 + 1);
    let mut rng: u64 = 0x5EED_CAFE_1234_5678;
    let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
        (0.0_f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);

    let mut out = Vec::with_capacity(total_samples);
    let mut peak = 0.0_f32;

    for i in 0..total_samples {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let white = ((rng as f64) / (u64::MAX as f64)) * 2.0 - 1.0;

        b0 = 0.99886 * b0 + white * 0.0555179;
        b1 = 0.99332 * b1 + white * 0.0750759;
        b2 = 0.96900 * b2 + white * 0.1538520;
        b3 = 0.86650 * b3 + white * 0.3104856;
        b4 = 0.55000 * b4 + white * 0.5329522;
        b5 = -0.7616 * b5 - white * 0.0168980;
        let pink = b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362;
        b6 = white * 0.115926;

        let env = if i < fade_samples {
            0.5 * (1.0 - (PI * i as f64 / fade_samples as f64).cos())
        } else if i + fade_samples > total_samples {
            let rem = total_samples.saturating_sub(i);
            0.5 * (1.0 - (PI * rem as f64 / fade_samples as f64).cos())
        } else {
            1.0
        };
        let s = (pink * 0.11 * env) as f32;
        peak = peak.max(s.abs());
        out.push(s);
    }

    if peak > 1e-6 {
        let scale = amp / peak;
        for s in &mut out {
            *s *= scale;
        }
    }
    out
}

/// Generates deterministic band-limited (`500 Hz – 2 kHz` LR4) pink noise for auto speaker
/// level-matching, RMS-calibrated to `gain_dbfs.min(-18.0)` and peak-guarded below
/// `LIMITER_CEILING_LINEAR` with 20 ms Hann fade-in/out.
pub fn generate_bandlimited_pink_noise_signal(
    sample_rate_hz: u32,
    duration_ms: u32,
    gain_dbfs: f64,
) -> Vec<f32> {
    let fs = sample_rate_hz.max(1) as f64;
    let total_samples = ((fs * duration_ms as f64) / 1_000.0).round().max(1.0) as usize;
    let target_rms = dbfs_to_safe_linear(gain_dbfs.min(-18.0));
    let fade_samples = ((fs * 0.020).round() as usize).clamp(1, total_samples / 2 + 1);
    let mut hp = Lr4Filter::highpass(500.0, fs);
    let mut lp = Lr4Filter::lowpass(2_000.0, fs);

    let mut rng: u64 = 0x5EED_CAFE_1234_5678;
    let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
        (0.0_f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);

    let mut out = Vec::with_capacity(total_samples);
    let mut sum_sq = 0.0_f64;
    let mut steady_count = 0usize;

    for i in 0..total_samples {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let white = ((rng as f64) / (u64::MAX as f64)) * 2.0 - 1.0;

        b0 = 0.99886 * b0 + white * 0.0555179;
        b1 = 0.99332 * b1 + white * 0.0750759;
        b2 = 0.96900 * b2 + white * 0.1538520;
        b3 = 0.86650 * b3 + white * 0.3104856;
        b4 = 0.55000 * b4 + white * 0.5329522;
        b5 = -0.7616 * b5 - white * 0.0168980;
        let pink = b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362;
        b6 = white * 0.115926;

        let filtered = lp.process(hp.process(pink as f32));
        let env = if i < fade_samples {
            0.5 * (1.0 - (PI * i as f64 / fade_samples as f64).cos())
        } else if i + fade_samples > total_samples {
            let rem = total_samples.saturating_sub(i);
            0.5 * (1.0 - (PI * rem as f64 / fade_samples as f64).cos())
        } else {
            1.0
        };
        let s = filtered * (env as f32);
        if i >= fade_samples && i + fade_samples <= total_samples {
            sum_sq += (s as f64) * (s as f64);
            steady_count += 1;
        }
        out.push(s);
    }

    let rms = if steady_count > 0 {
        (sum_sq / steady_count as f64).sqrt() as f32
    } else {
        let all_sq: f64 = out.iter().map(|&x| (x as f64) * (x as f64)).sum();
        (all_sq / out.len().max(1) as f64).sqrt() as f32
    };
    let peak = out.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    if rms > 1e-6 && peak > 1e-6 {
        let rms_scale = target_rms / rms;
        let ceiling_scale = (LIMITER_CEILING_LINEAR * 0.98) / peak;
        let scale = rms_scale.min(ceiling_scale);
        for s in &mut out {
            *s *= scale;
        }
    }
    out
}

/// Generates deterministic band-limited (`40 Hz – 100 Hz` LR4) subwoofer pink noise for LFE
/// calibration and verification, RMS-calibrated to `gain_dbfs.min(-18.0)` and peak-guarded
/// below `LIMITER_CEILING_LINEAR` with 25 ms Hann fade-in/out.
pub fn generate_lfe_pink_noise_signal(
    sample_rate_hz: u32,
    duration_ms: u32,
    gain_dbfs: f64,
) -> Vec<f32> {
    let fs = sample_rate_hz.max(1) as f64;
    let total_samples = ((fs * duration_ms as f64) / 1_000.0).round().max(1.0) as usize;
    let target_rms = dbfs_to_safe_linear(gain_dbfs.min(-18.0));
    let fade_samples = ((fs * 0.025).round() as usize).clamp(1, total_samples / 2 + 1);
    let mut hp = Lr4Filter::highpass(40.0, fs);
    let mut lp = Lr4Filter::lowpass(100.0, fs);

    let mut rng: u64 = 0x5EED_CAFE_1234_5678;
    let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
        (0.0_f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);

    let mut out = Vec::with_capacity(total_samples);
    let mut sum_sq = 0.0_f64;
    let mut steady_count = 0usize;

    for i in 0..total_samples {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let white = ((rng as f64) / (u64::MAX as f64)) * 2.0 - 1.0;

        b0 = 0.99886 * b0 + white * 0.0555179;
        b1 = 0.99332 * b1 + white * 0.0750759;
        b2 = 0.96900 * b2 + white * 0.1538520;
        b3 = 0.86650 * b3 + white * 0.3104856;
        b4 = 0.55000 * b4 + white * 0.5329522;
        b5 = -0.7616 * b5 - white * 0.0168980;
        let pink = b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362;
        b6 = white * 0.115926;

        let filtered = lp.process(hp.process(pink as f32));
        let env = if i < fade_samples {
            0.5 * (1.0 - (PI * i as f64 / fade_samples as f64).cos())
        } else if i + fade_samples > total_samples {
            let rem = total_samples.saturating_sub(i);
            0.5 * (1.0 - (PI * rem as f64 / fade_samples as f64).cos())
        } else {
            1.0
        };
        let s = filtered * (env as f32);
        if i >= fade_samples && i + fade_samples <= total_samples {
            sum_sq += (s as f64) * (s as f64);
            steady_count += 1;
        }
        out.push(s);
    }

    let rms = if steady_count > 0 {
        (sum_sq / steady_count as f64).sqrt() as f32
    } else {
        let all_sq: f64 = out.iter().map(|&x| (x as f64) * (x as f64)).sum();
        (all_sq / out.len().max(1) as f64).sqrt() as f32
    };
    let peak = out.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    if rms > 1e-6 && peak > 1e-6 {
        let rms_scale = target_rms / rms;
        let ceiling_scale = (LIMITER_CEILING_LINEAR * 0.98) / peak;
        let scale = rms_scale.min(ceiling_scale);
        for s in &mut out {
            *s *= scale;
        }
    }
    out
}

/// Generates an inaudible `-72 dBFS` deterministic dither carrier to wake HDMI soundbar/AVR
/// digital zero-detect mute circuits before a calibration tone begins.
pub fn generate_hdmi_wakeup_dither(sample_rate_hz: u32, duration_ms: u32) -> Vec<f32> {
    let fs = sample_rate_hz.max(1) as f64;
    let total_samples = ((fs * duration_ms as f64) / 1_000.0).round().max(1.0) as usize;
    let amp = dbfs_to_safe_linear(-60.0) * 0.25; // ~-72 dBFS (~8 LSB in S16_LE, inaudible)
    let mut rng: u64 = 0xD174_E900_CAFE_BABE;
    let mut out = Vec::with_capacity(total_samples);
    for _ in 0..total_samples {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let white = ((rng as f64) / (u64::MAX as f64)) * 2.0 - 1.0;
        out.push((white as f32) * amp);
    }
    out
}

/// Generates a 40 ms Hann-windowed log chirp for lip-sync verification (`lowband` or `midband`).
pub fn generate_lipsync_chirp_signal(
    sample_rate_hz: u32,
    mode: &str,
    gain_dbfs: f64,
) -> Vec<f32> {
    let fs = sample_rate_hz.max(1) as f64;
    let dur_s = 0.040_f64;
    let total_samples = (fs * dur_s).round().max(8.0) as usize;
    let amp = dbfs_to_safe_linear(gain_dbfs);
    let (f0, f1) = if mode.eq_ignore_ascii_case("lowband") {
        (200.0_f64, 1_000.0_f64)
    } else {
        (800.0_f64, 3_200.0_f64)
    };
    let k = (f1 / f0).ln() / dur_s;
    let mut out = Vec::with_capacity(total_samples);
    for i in 0..total_samples {
        let t = i as f64 / fs;
        let phase = 2.0 * PI * f0 * ((k * t).exp() - 1.0) / k;
        let win = 0.5 * (1.0 - (2.0 * PI * i as f64 / total_samples.saturating_sub(1).max(1) as f64).cos());
        out.push((phase.sin() * win) as f32 * amp);
    }
    out
}

/// Resolves a requested speaker role against `room_profile.speakers`, optionally falling back to
/// `MONO` or the first speaker for Center Snap cues in non-LCR rooms.
pub fn resolve_target_role(
    room_profile: &RoomProfileResponse,
    requested_role: &str,
    allow_mono_fallback: bool,
) -> Option<String> {
    if let Some(sp) = room_profile
        .speakers
        .iter()
        .find(|sp| sp.role.eq_ignore_ascii_case(requested_role))
    {
        return Some(sp.role.clone());
    }
    if allow_mono_fallback {
        if let Some(mono) = room_profile
            .speakers
            .iter()
            .find(|sp| sp.role.eq_ignore_ascii_case("MONO"))
        {
            return Some(mono.role.clone());
        }
        return room_profile.speakers.first().map(|sp| sp.role.clone());
    }
    None
}

/// Packs multi-role mono float signals into per-endpoint `s24le` buffers, zero-padding idle
/// endpoints so all Sendspin speakers stay clock-locked without underrunning.
pub fn pack_multi_role_audio_for_hub(
    room_profile: &RoomProfileResponse,
    role_samples: &[(&str, &[f32])],
    frames: usize,
) -> HashMap<String, (u32, Vec<u8>)> {
    let mut by_client_channels: HashMap<String, usize> = HashMap::new();
    for sp in &room_profile.speakers {
        let entry = by_client_channels.entry(sp.client_id.clone()).or_insert(1);
        *entry = (*entry).max(sp.channel_index as usize + 1);
    }

    let mut mix_f32: HashMap<String, Vec<f32>> = HashMap::new();
    for (client_id, &ch_count) in &by_client_channels {
        mix_f32.insert(client_id.clone(), vec![0.0_f32; frames * ch_count]);
    }

    for sp in &room_profile.speakers {
        let Some(buf) = mix_f32.get_mut(&sp.client_id) else {
            continue;
        };
        let ch_count = by_client_channels[&sp.client_id];
        let ch_idx = sp.channel_index as usize;
        for &(role, samples) in role_samples {
            if sp.role.eq_ignore_ascii_case(role) {
                for f in 0..frames.min(samples.len()) {
                    buf[f * ch_count + ch_idx] += samples[f];
                }
            }
        }
    }

    let mut out = HashMap::new();
    for (client_id, ch_count) in by_client_channels {
        let float_buf = &mix_f32[&client_id];
        let mut s24 = vec![0u8; frames * ch_count * 3];
        for (idx, &sample) in float_buf.iter().enumerate() {
            let scaled = (sample.clamp(-LIMITER_CEILING_LINEAR, LIMITER_CEILING_LINEAR)
                * 8_388_607.0)
                .round() as i32;
            let off = idx * 3;
            s24[off] = (scaled & 0xFF) as u8;
            s24[off + 1] = ((scaled >> 8) & 0xFF) as u8;
            s24[off + 2] = ((scaled >> 16) & 0xFF) as u8;
        }
        out.insert(client_id, (ch_count as u32, s24));
    }
    out
}

/// Packs one active speaker role (or full silence if `active_role == None`) for `SendspinLiveHub`.
pub fn pack_role_audio_for_hub(
    room_profile: &RoomProfileResponse,
    active_role: Option<&str>,
    mono_samples: &[f32],
    frames: usize,
) -> HashMap<String, (u32, Vec<u8>)> {
    if let Some(role) = active_role {
        pack_multi_role_audio_for_hub(room_profile, &[(role, mono_samples)], frames)
    } else {
        pack_multi_role_audio_for_hub(room_profile, &[], frames)
    }
}

#[derive(Debug, Clone)]
pub struct TimedRoleSignal {
    pub role: String,
    pub start_avr_us: i64,
    pub samples: Vec<f32>,
}

/// Synthesizes `[T_0 ref chirp -> Channel 1..N Farina ESS -> T_end ref chirp]` on the canonical
/// 48 kHz Sendspin bus for an [ActiveSweepPlan].
pub fn build_sweep_signals(plan: &ActiveSweepPlan) -> Vec<TimedRoleSignal> {
    let amp = dbfs_to_safe_linear(plan.gain_dbfs);
    let bus_rate = BUS_SAMPLE_RATE_HZ;
    let ref_chirp = generate_reference_chirp(bus_rate, REF_CHIRP_DURATION_S, amp);
    let log_sweep = generate_log_sweep(bus_rate, plan.sweep_duration_s, amp);

    let mut signals = Vec::with_capacity(plan.schedule.len() + 2);
    signals.push(TimedRoleSignal {
        role: plan.ref_role.clone(),
        start_avr_us: plan.t0_ref_avr_us,
        samples: ref_chirp.clone(),
    });
    for slot in &plan.schedule {
        signals.push(TimedRoleSignal {
            role: slot.role.clone(),
            start_avr_us: slot.start_avr_us,
            samples: log_sweep.clone(),
        });
    }
    signals.push(TimedRoleSignal {
        role: plan.ref_role.clone(),
        start_avr_us: plan.tend_ref_avr_us,
        samples: ref_chirp,
    });
    signals
}

pub struct CalibrationPlaybackHandle {
    stop_flag: Arc<AtomicBool>,
}

impl CalibrationPlaybackHandle {
    pub fn cancel(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }
}

impl Drop for CalibrationPlaybackHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }
}

/// Streams a timed calibration sequence over `live_hub` in 10 ms (480-frame) Sendspin blocks
/// using demand-driven burst fill up to `sendspin_buffer_us`, then waits for playback tail drain
/// before invoking `on_complete(completed_naturally)`.
pub fn spawn_calibration_timeline<F>(
    room_profile: RoomProfileResponse,
    signals: Vec<TimedRoleSignal>,
    timeline_start_us: i64,
    timeline_end_us: i64,
    live_hub: SendspinLiveHub,
    sendspin_buffer_us: i64,
    on_complete: F,
) -> CalibrationPlaybackHandle
where
    F: FnOnce(bool) + Send + 'static,
{
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_ref = stop_flag.clone();
    let launch_clear_seq = live_hub.current_clear_seq();

    tokio::spawn(async move {
        let tail_end_us = timeline_end_us.saturating_add(200_000);
        let mut block_idx: i64 = 0;

        loop {
            if stop_ref.load(Ordering::SeqCst) || live_hub.current_clear_seq() != launch_clear_seq {
                on_complete(false);
                return;
            }
            let play_at_avr_us = timeline_start_us.saturating_add(block_idx * 10_000);
            if play_at_avr_us >= tail_end_us {
                break;
            }

            let mut block_by_role: Vec<(&str, Vec<f32>)> = Vec::new();
            for sig in &signals {
                let sig_end_us = sig.start_avr_us.saturating_add(
                    (sig.samples.len() as i64) * 1_000_000 / BUS_SAMPLE_RATE_HZ as i64 + 10_000,
                );
                if play_at_avr_us + 10_000 <= sig.start_avr_us || play_at_avr_us >= sig_end_us {
                    continue;
                }
                let start_sample =
                    ((play_at_avr_us - sig.start_avr_us) * BUS_SAMPLE_RATE_HZ as i64) / 1_000_000;
                let mut slice = vec![0.0_f32; CALIBRATION_BLOCK_FRAMES];
                let mut any = false;
                for (f, dst) in slice.iter_mut().enumerate() {
                    let s_idx = start_sample + f as i64;
                    if s_idx >= 0 && (s_idx as usize) < sig.samples.len() {
                        *dst = sig.samples[s_idx as usize];
                        any = true;
                    }
                }
                if any {
                    if let Some((_, existing)) = block_by_role
                        .iter_mut()
                        .find(|(r, _)| r.eq_ignore_ascii_case(&sig.role))
                    {
                        for (d, s) in existing.iter_mut().zip(slice.iter()) {
                            *d += *s;
                        }
                    } else {
                        block_by_role.push((sig.role.as_str(), slice));
                    }
                }
            }

            let role_refs: Vec<(&str, &[f32])> = block_by_role
                .iter()
                .map(|(r, v)| (*r, v.as_slice()))
                .collect();
            let packets =
                pack_multi_role_audio_for_hub(&room_profile, &role_refs, CALIBRATION_BLOCK_FRAMES);
            let pts_us = block_idx * 10_000;
            live_hub.send_audio_chunks_for_epoch(launch_clear_seq, pts_us, play_at_avr_us, packets);

            block_idx += 1;
            loop {
                if stop_ref.load(Ordering::SeqCst)
                    || live_hub.current_clear_seq() != launch_clear_seq
                {
                    on_complete(false);
                    return;
                }
                let now_us = clock_boottime_us();
                let lead_ahead_us = play_at_avr_us - now_us;
                if lead_ahead_us <= sendspin_buffer_us {
                    break;
                }
                let sleep_us = (lead_ahead_us - sendspin_buffer_us).min(10_000) as u64;
                if sleep_us > 0 {
                    tokio::time::sleep(Duration::from_micros(sleep_us)).await;
                }
            }
        }

        // Wait until buffered calibration audio has played out on downstream endpoints
        let drain_until_us = timeline_end_us.saturating_add(250_000);
        while clock_boottime_us() < drain_until_us {
            if stop_ref.load(Ordering::SeqCst) || live_hub.current_clear_seq() != launch_clear_seq {
                warn!("Calibration playback aborted during tail drain");
                on_complete(false);
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        on_complete(true);
    });

    CalibrationPlaybackHandle { stop_flag }
}
