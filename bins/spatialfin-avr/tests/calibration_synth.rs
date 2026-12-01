use avr_protocol::sendspin_wire::SendspinWireFrame;
use avr_protocol::{
    clock_boottime_us, CalibrationSweepStartRequest, RoomProfileResponse, RoomSpeakerConfig,
    BUS_SAMPLE_RATE_HZ, DEFAULT_SENDSPIN_BUFFER_US, MAX_CALIBRATION_GAIN_DBFS,
};
use spatialfin_avr::calibration_audio::{
    build_sweep_signals, dbfs_to_safe_linear, generate_bandlimited_pink_noise_signal,
    generate_chime_signal, generate_lfe_chime_signal, generate_lipsync_chirp_signal,
    generate_pink_noise_signal, pack_role_audio_for_hub, resolve_target_role,
    spawn_calibration_timeline, TimedRoleSignal,
};
use spatialfin_avr::calibration_tier2::{
    build_sweep_plan, deconvolve_sweep_to_ir, generate_log_sweep, generate_reference_chirp,
    optimize_lfe_phase_sum, solve_tier2_sweep, synthesize_bounded_peq, REF_CHIRP_DURATION_S,
};
use spatialfin_avr::dsp::{BiquadF64, ChannelEqConfig, RoomEqProfile, LIMITER_CEILING_LINEAR};
use spatialfin_avr::sendspin::SendspinLiveHub;
use spatialfin_avr::storage::AvrStorage;
use std::collections::HashMap;
use std::f32::consts::PI;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Synthesizes a mono recording with known `+35.0 ppm` free-running USB mic clock drift.
fn synthesize_drifted_recording(clean: &[f32], drift_ppm: f64) -> Vec<f32> {
    let ratio = 1.0 + drift_ppm * 1e-6;
    let out_len = (clean.len() as f64 * ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src = i as f64 / ratio;
        let idx = src.floor() as usize;
        let frac = (src - idx as f64) as f32;
        if idx + 1 < clean.len() {
            out.push(clean[idx] * (1.0 - frac) + clean[idx + 1] * frac);
        } else if idx < clean.len() {
            out.push(clean[idx]);
        }
    }
    out
}

#[test]
fn synthetic_35ppm_drifted_sweep_recovers_within_0_5_ppm_and_supports_single_channel_patch() {
    let fs = 48_000_u32;
    let req = CalibrationSweepStartRequest {
        roles: vec!["FL".to_string(), "FR".to_string()],
        ref_role: "FL".to_string(),
        sweep_duration_s: 2.0,
        gain_dbfs: -18.0,
        sample_rate_hz: fs,
        calibration_id: None,
    };
    let (plan, _) = build_sweep_plan(&req, 10_000_000).unwrap();

    // Construct clean AVR playback timeline (with 0.5s lead before T_0 and 0.5s tail after T_end)
    let lead_samples = (0.5 * fs as f64) as usize;
    let span_samples = ((plan.tend_ref_avr_us - plan.t0_ref_avr_us) as f64 * fs as f64 / 1_000_000.0).round() as usize;
    let ref_chirp = generate_reference_chirp(fs, REF_CHIRP_DURATION_S, 0.25);
    let log_sweep = generate_log_sweep(fs, plan.sweep_duration_s, 0.25);
    let total_samples = lead_samples + span_samples + ref_chirp.len() + (0.5 * fs as f64) as usize;
    let mut clean = vec![0.0_f32; total_samples];

    // Place leading T_0 ref chirp
    clean[lead_samples..lead_samples + ref_chirp.len()].copy_from_slice(&ref_chirp);
    // Place channel sweeps at scheduled offsets (+ small acoustic flight delay)
    for (idx, slot) in plan.schedule.iter().enumerate() {
        let rel_samples = ((slot.start_avr_us - plan.t0_ref_avr_us) as f64 * fs as f64 / 1_000_000.0).round() as usize;
        let acoustic_delay = 480 + idx * 48; // 10 ms / 11 ms flight
        let pos = lead_samples + rel_samples + acoustic_delay;
        for (i, &s) in log_sweep.iter().enumerate() {
            if pos + i < clean.len() {
                clean[pos + i] += s;
            }
        }
    }
    // Place trailing T_end ref chirp
    let tend_idx = lead_samples + span_samples;
    clean[tend_idx..tend_idx + ref_chirp.len()].copy_from_slice(&ref_chirp);

    // Apply synthetic +35.0 ppm free-running UMIK-1 clock drift
    let drifted = synthesize_drifted_recording(&clean, 35.0);
    let (resp, draft) = solve_tier2_sweep(&plan, &drifted, None, None).unwrap();

    assert!(
        (resp.clock_ratio_ppm - 35.0).abs() < 0.5,
        "Expected clock_ratio_ppm within 0.5 ppm of 35.0, got {}",
        resp.clock_ratio_ppm
    );
    assert_eq!(resp.channels.len(), 2);
    assert!(resp.ready_to_apply);

    // Single-channel re-measure patches FR while preserving FL in the same calibration_id draft
    let patch_req = CalibrationSweepStartRequest {
        roles: vec!["FR".to_string()],
        ref_role: "FL".to_string(),
        sweep_duration_s: 2.0,
        gain_dbfs: -18.0,
        sample_rate_hz: fs,
        calibration_id: Some(draft.calibration_id.clone()),
    };
    let (patch_plan, _) = build_sweep_plan(&patch_req, 20_000_000).unwrap();
    let patch_span = ((patch_plan.tend_ref_avr_us - patch_plan.t0_ref_avr_us) as f64 * fs as f64 / 1_000_000.0).round() as usize;
    let mut patch_clean = vec![0.0_f32; lead_samples + patch_span + ref_chirp.len() + 24_000];
    patch_clean[lead_samples..lead_samples + ref_chirp.len()].copy_from_slice(&ref_chirp);
    let fr_rel = ((patch_plan.schedule[0].start_avr_us - patch_plan.t0_ref_avr_us) as f64 * fs as f64 / 1_000_000.0).round() as usize;
    let fr_pos = lead_samples + fr_rel + 480;
    patch_clean[fr_pos..fr_pos + log_sweep.len()].copy_from_slice(&log_sweep);
    patch_clean[lead_samples + patch_span..lead_samples + patch_span + ref_chirp.len()].copy_from_slice(&ref_chirp);

    let patch_drifted = synthesize_drifted_recording(&patch_clean, 35.0);
    let (patch_resp, _) = solve_tier2_sweep(&patch_plan, &patch_drifted, None, Some(&draft)).unwrap();
    assert_eq!(patch_resp.calibration_id, draft.calibration_id);
    assert_eq!(patch_resp.channels.len(), 2, "Patched draft must retain both FL and FR");
}

#[test]
fn lfe_phase_sum_recovers_inverted_subwoofer_polarity_and_delay() {
    let fs = 48_000_u32;
    let n = 4096;
    let mut mains = vec![0.0_f32; n];
    let mut lfe = vec![0.0_f32; n];
    // 80 Hz burst: mains delayed by 4 ms (192 samples), LFE at 0 ms with inverted polarity
    let delay_samples = 192;
    for i in 0..1200 {
        let env = (PI * i as f32 / 1200.0).sin();
        let w = (2.0 * PI * 80.0 * i as f32 / fs as f32).sin() * env;
        mains[i + delay_samples] = w;
        lfe[i] = -w; // inverted polarity & 4 ms early -> optimizer should delay ~4000 µs and invert=true
    }
    let (best_delay_us, best_invert) = optimize_lfe_phase_sum(&mains, &lfe, fs);
    assert!(best_invert, "Expected optimizer to detect inverted LFE polarity");
    assert!(
        (best_delay_us - 4_000).abs() <= 750,
        "Expected ~4000 µs delay alignment, got {} µs",
        best_delay_us
    );
}

#[test]
fn calibration_signal_generators_enforce_safe_amplitude_duration_and_role_routing() {
    let max_safe_amp = dbfs_to_safe_linear(MAX_CALIBRATION_GAIN_DBFS);

    let chime = generate_chime_signal(BUS_SAMPLE_RATE_HZ, 400, 0.0); // requested > -12 dBFS gets clamped!
    assert_eq!(chime.len(), (BUS_SAMPLE_RATE_HZ as usize * 400) / 1000);
    let chime_peak = chime.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    assert!(chime_peak > 0.05 && chime_peak <= max_safe_amp + 1e-4);

    let lfe_chime = generate_lfe_chime_signal(BUS_SAMPLE_RATE_HZ, 1200, -18.0);
    assert_eq!(lfe_chime.len(), (BUS_SAMPLE_RATE_HZ as usize * 1200) / 1000);
    let lfe_peak = lfe_chime.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    assert!((lfe_peak - dbfs_to_safe_linear(-18.0)).abs() < 1e-3);

    let pink = generate_pink_noise_signal(BUS_SAMPLE_RATE_HZ, 500, -24.0);
    assert_eq!(pink.len(), (BUS_SAMPLE_RATE_HZ as usize * 500) / 1000);
    let expected_24 = dbfs_to_safe_linear(-24.0);
    let pink_peak = pink.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    assert!((pink_peak - expected_24).abs() < 1e-3);

    let chirp = generate_lipsync_chirp_signal(BUS_SAMPLE_RATE_HZ, "midband", -18.0);
    assert_eq!(chirp.len(), (BUS_SAMPLE_RATE_HZ as usize * 40) / 1000);
    let chirp_peak = chirp.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    assert!(chirp_peak > 0.01 && chirp_peak <= dbfs_to_safe_linear(-18.0) + 1e-4);

    let room = RoomProfileResponse {
        schema_version: 1,
        room_profile_version: 1,
        room_name: "Test".into(),
        layout: "2.0".into(),
        lcr_screen_plane: None,
        speakers: vec![
            RoomSpeakerConfig {
                role: "FL".into(),
                client_id: "front-dac".into(),
                channel_index: 0,
                transport_tier: "wired".into(),
                coord_m: vec![-1.0, 0.0, -2.5],
                fixed_hw_delay_us: 10_000,
                room_geom_delay_us: 0,
                trim_db: 0.0,
                polarity_invert: false,
                crossover_hz: 80,
                crossover_slope_db_oct: 24,
            },
            RoomSpeakerConfig {
                role: "FR".into(),
                client_id: "front-dac".into(),
                channel_index: 1,
                transport_tier: "wired".into(),
                coord_m: vec![1.0, 0.0, -2.5],
                fixed_hw_delay_us: 10_000,
                room_geom_delay_us: 0,
                trim_db: 0.0,
                polarity_invert: false,
                crossover_hz: 80,
                crossover_slope_db_oct: 24,
            },
            RoomSpeakerConfig {
                role: "SL".into(),
                client_id: "rear-ws".into(),
                channel_index: 0,
                transport_tier: "wifi".into(),
                coord_m: vec![-1.0, 0.0, 0.5],
                fixed_hw_delay_us: 15_000,
                room_geom_delay_us: 0,
                trim_db: 0.0,
                polarity_invert: false,
                crossover_hz: 80,
                crossover_slope_db_oct: 24,
            },
        ],
    };
    assert_eq!(resolve_target_role(&room, "fl", false), Some("FL".into()));
    assert_eq!(resolve_target_role(&room, "FC", false), None);
    assert_eq!(resolve_target_role(&room, "FC", true), Some("FL".into()));

    let samples = vec![0.25_f32; 480];
    let packed = pack_role_audio_for_hub(&room, Some("FR"), &samples, 480);
    let (front_ch, front_bytes) = &packed["front-dac"];
    assert_eq!(*front_ch, 2);
    // ch0 (FL) must be zero, ch1 (FR) must be non-zero
    assert_eq!(&front_bytes[0..3], &[0, 0, 0]);
    assert_ne!(&front_bytes[3..6], &[0, 0, 0]);
    // Unrelated endpoint receives silence so clock stays locked
    let (rear_ch, rear_bytes) = &packed["rear-ws"];
    assert_eq!(*rear_ch, 1);
    assert!(rear_bytes.iter().all(|&b| b == 0));
}

#[test]
fn sweep_deconvolution_recovers_flat_ir_and_storage_persists_active_backup_eq() {
    let fs = BUS_SAMPLE_RATE_HZ;
    let sweep = generate_log_sweep(fs, 2.0, 0.25);
    let mut rec = vec![0.0_f32; 2400 + sweep.len() + 2400];
    rec[480..480 + sweep.len()].copy_from_slice(&sweep);

    let ir = deconvolve_sweep_to_ir(&rec, &sweep);
    let biquads = synthesize_bounded_peq(&ir, fs, &[]);
    assert!(
        biquads.len() <= 1,
        "Expected near-flat deconvolved sweep IR without -3 dB/oct tilt, got {} biquads",
        biquads.len()
    );

    let dir = std::env::temp_dir().join(format!("spatialfin_eq_persist_{}", uuid::Uuid::new_v4().simple()));
    let storage = AvrStorage::open(dir.clone()).unwrap();
    let mut channels = HashMap::new();
    channels.insert(
        "MONO".to_string(),
        ChannelEqConfig {
            role: "MONO".to_string(),
            biquads: vec![BiquadF64::peaking(125.0, 2.8, -4.5, fs as f64)],
            fir_taps: Vec::new(),
            trim_db: -1.5,
            polarity_invert: false,
            room_geom_delay_us: 2_500,
        },
    );
    let profile = RoomEqProfile {
        calibration_id: "cal-persist-1".to_string(),
        eq_group_delay_us: 0,
        channels,
    };
    storage.save_active_eq_profile(&profile).unwrap();
    storage.save_backup_eq_profile(&RoomEqProfile::default()).unwrap();

    let loaded_active = storage.load_active_eq_profile();
    let loaded_backup = storage.load_backup_eq_profile().unwrap();
    assert_eq!(loaded_active.calibration_id, "cal-persist-1");
    assert_eq!(loaded_active.channels["MONO"].biquads.len(), 1);
    assert_eq!(loaded_backup.calibration_id, "tier0-default");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn spawn_calibration_timeline_streams_sweep_chunks_and_supports_abort() {
    let hub = SendspinLiveHub::new();
    let (tx, mut rx) = mpsc::channel::<SendspinWireFrame>(256);
    hub.register_peer("mono-spk".to_string(), tx);

    let room = RoomProfileResponse {
        schema_version: 1,
        room_profile_version: 1,
        room_name: "Cal Room".into(),
        layout: "1.0".into(),
        lcr_screen_plane: None,
        speakers: vec![RoomSpeakerConfig {
            role: "MONO".into(),
            client_id: "mono-spk".into(),
            channel_index: 0,
            transport_tier: "wifi_sendspin_ws".into(),
            coord_m: vec![0.0, 0.0, -2.5],
            fixed_hw_delay_us: 15_000,
            room_geom_delay_us: 0,
            trim_db: 0.0,
            polarity_invert: false,
            crossover_hz: 80,
            crossover_slope_db_oct: 24,
        }],
    };

    let now_us = clock_boottime_us();
    let req = CalibrationSweepStartRequest {
        roles: vec!["MONO".to_string()],
        ref_role: "MONO".to_string(),
        sweep_duration_s: 2.0,
        gain_dbfs: -18.0,
        sample_rate_hz: BUS_SAMPLE_RATE_HZ,
        calibration_id: None,
    };
    let (plan, _) = build_sweep_plan(&req, now_us).unwrap();
    let signals = build_sweep_signals(&plan);
    assert_eq!(signals.len(), 3); // T_0 ref + 1 channel + T_end ref

    // Verify natural completion on a short chime
    let completed = Arc::new(Mutex::new(None::<bool>));
    let c_ref = completed.clone();
    let t_start = clock_boottime_us() + 50_000;
    let t_end = t_start + 100_000;
    let chime = generate_chime_signal(BUS_SAMPLE_RATE_HZ, 100, -18.0);
    let _handle = spawn_calibration_timeline(
        room.clone(),
        vec![TimedRoleSignal {
            role: "MONO".into(),
            start_avr_us: t_start,
            samples: chime,
        }],
        t_start,
        t_end,
        hub.clone(),
        DEFAULT_SENDSPIN_BUFFER_US,
        move |ok| {
            *c_ref.lock().unwrap() = Some(ok);
        },
    );

    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    let mut audio_count = 0usize;
    while let Ok(frame) = rx.try_recv() {
        if matches!(frame, SendspinWireFrame::AudioChunk { .. }) {
            audio_count += 1;
        }
    }
    assert!(audio_count >= 10, "Expected >=10 audio chunks for 100ms chime + tail, got {}", audio_count);
    assert_eq!(*completed.lock().unwrap(), Some(true));

    // Verify clean abort stops immediately with completed_naturally=false
    let aborted = Arc::new(Mutex::new(None::<bool>));
    let a_ref = aborted.clone();
    let t2 = clock_boottime_us() + 50_000;
    let handle2 = spawn_calibration_timeline(
        room,
        vec![TimedRoleSignal {
            role: "MONO".into(),
            start_avr_us: t2,
            samples: generate_pink_noise_signal(BUS_SAMPLE_RATE_HZ, 2000, -18.0),
        }],
        t2,
        t2 + 2_000_000,
        hub,
        DEFAULT_SENDSPIN_BUFFER_US,
        move |ok| {
            *a_ref.lock().unwrap() = Some(ok);
        },
    );
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    handle2.cancel();
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert_eq!(*aborted.lock().unwrap(), Some(false));
}

#[test]
fn bandlimited_pink_noise_concentrates_energy_in_500_to_2000_hz_below_limiter() {
    let fs = BUS_SAMPLE_RATE_HZ;
    // Request -12 dBFS -> must clamp RMS to -18 dBFS and stay strictly below LIMITER_CEILING_LINEAR
    let sig = generate_bandlimited_pink_noise_signal(fs, 1_000, -12.0);
    assert_eq!(sig.len(), fs as usize);

    let peak = sig.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    assert!(
        peak < LIMITER_CEILING_LINEAR,
        "peak {} must stay below limiter ceiling {}",
        peak,
        LIMITER_CEILING_LINEAR
    );

    // Steady-state RMS must match -18 dBFS within 0.5 dB
    let steady = &sig[4_800..sig.len() - 4_800];
    let rms = (steady.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / steady.len() as f64)
        .sqrt();
    let rms_dbfs = 20.0 * rms.log10();
    assert!(
        (rms_dbfs - (-18.0)).abs() < 0.5,
        "expected RMS near -18.0 dBFS, got {:.2} dBFS",
        rms_dbfs
    );

    // Compute Real FFT power spectrum over a 32768-sample steady segment (~0.68 s)
    // and verify >= 90% spectral energy lies inside the 500 Hz – 2 kHz passband (with LR4 -6 dB corners).
    use realfft::RealFftPlanner;
    let n = 32_768usize;
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let mut input: Vec<f64> = steady[..n]
        .iter()
        .enumerate()
        .map(|(i, &s)| {
            let win = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos());
            (s as f64) * win
        })
        .collect();
    let mut spectrum = fft.make_output_vec();
    fft.process(&mut input, &mut spectrum).unwrap();

    let mut total_energy = 0.0_f64;
    let mut band_energy = 0.0_f64;
    for (k, c) in spectrum.iter().enumerate() {
        let freq = (k as f64) * (fs as f64) / (n as f64);
        let pwr = c.norm_sqr();
        total_energy += pwr;
        if (450.0..=2_200.0).contains(&freq) {
            band_energy += pwr;
        }
    }
    let ratio = band_energy / total_energy.max(1e-12);
    assert!(
        ratio >= 0.90,
        "expected >= 90% spectral energy in 500..2000 Hz passband, got {:.1}%",
        ratio * 100.0
    );
}
