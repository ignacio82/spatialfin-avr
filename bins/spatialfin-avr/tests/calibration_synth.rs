use avr_protocol::CalibrationSweepStartRequest;
use spatialfin_avr::calibration_tier2::{
    build_sweep_plan, generate_log_sweep, generate_reference_chirp, optimize_lfe_phase_sum,
    solve_tier2_sweep, REF_CHIRP_DURATION_S,
};
use std::f32::consts::PI;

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
