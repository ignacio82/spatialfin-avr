use spatialfin_avr::calibration_tier1::import_camilladsp_bundle;
use spatialfin_avr::dsp::{
    RoomEqProfile, TheaterDspEngine, VideoDriftController, DSP_BLOCK_FRAMES, LIMITER_CEILING_LINEAR,
    LIMITER_LOOKAHEAD_US, MAX_RESAMPLER_PPM,
};
use spatialfin_avr::spatial::{LogicalAudioBlock, ROLE_FL, ROLE_LFE, ROLE_SL};
use spatialfin_avr::storage::default_room_profile;

#[test]
fn limiter_enforces_minus_1_5_dbfs_ceiling_and_eq_bypass_has_zero_delay_delta() {
    let profile = default_room_profile("Test Room");
    let eq_profile = RoomEqProfile {
        calibration_id: "cal-fir-10ms".to_string(),
        eq_group_delay_us: 10_000,
        channels: Default::default(),
    };
    let mut dsp = TheaterDspEngine::new(&profile, eq_profile, 0.95);
    dsp.set_volume(0.95, false);

    // EQ Bypass MUST keep dsp_group_delay_us strictly invariant (0 µs lip-sync shift!)
    let delay_active = dsp.dsp_group_delay_us();
    assert_eq!(delay_active, 10_000 + LIMITER_LOOKAHEAD_US);
    let delay_bypass = dsp.set_eq_bypass(true);
    assert_eq!(delay_bypass, delay_active);
    let delay_restored = dsp.set_eq_bypass(false);
    assert_eq!(delay_restored, delay_active);

    // Feed +12 dBFS hot sine wave on FL and LFE across multiple blocks -> output must stay <= -1.5 dBFS
    let mut peak_seen = 0.0_f32;
    for b in 0..8 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        for f in 0..DSP_BLOCK_FRAMES {
            let s = ((b as usize * DSP_BLOCK_FRAMES + f) as f32 * 0.1).sin() * 4.0;
            block.channels[ROLE_FL][f] = s;
            block.channels[ROLE_LFE][f] = s;
            block.channels[ROLE_SL][f] = s;
        }
        let out = dsp.process_block(&block);
        for (_, _, _, samples) in out.speaker_samples {
            for s in samples {
                peak_seen = peak_seen.max(s.abs());
            }
        }
    }
    assert!(
        peak_seen <= LIMITER_CEILING_LINEAR + 1e-4,
        "Limiter peak {} exceeded -1.5 dBFS ceiling {}",
        peak_seen,
        LIMITER_CEILING_LINEAR
    );
    assert!(peak_seen > 0.2, "Expected non-silent output through DSP chain");
}

#[test]
fn slow_pi_drift_controller_clamps_100ppm_freezes_in_deadband_and_sustains_1000ms_resync() {
    let mut ctrl = VideoDriftController::default();
    ctrl.record_emitted(1_000_000, 0);
    ctrl.record_emitted(2_000_000, 1_000_000);

    // Inside [-10_000, +15_000] µs deadband -> zero ppm trim
    let (d_dead, ppm_dead, resync_dead) = ctrl.on_video_timing(1_008_000, 2_000_000, 500, 2_000_000, 0.5);
    assert_eq!(d_dead, 8_000);
    assert_eq!(ppm_dead, 0.0);
    assert!(!resync_dead);

    // High clock uncertainty (> 5_000 µs) freezes integration even with large drift
    let (_, ppm_unc, _) = ctrl.on_video_timing(1_050_000, 2_000_000, 8_000, 2_500_000, 0.5);
    assert_eq!(ppm_unc, 0.0);

    // Sustained > 80_000 µs drift: must NOT trigger resync at 500 ms, MUST trigger after > 1_000 ms
    let (_, ppm1, resync1) = ctrl.on_video_timing(1_120_000, 2_000_000, 500, 3_000_000, 0.5);
    assert!(ppm1.abs() > 0.0 && ppm1.abs() <= MAX_RESAMPLER_PPM);
    assert!(!resync1);
    let (_, _, resync2) = ctrl.on_video_timing(1_120_000, 2_000_000, 500, 3_500_000, 0.5);
    assert!(!resync2);
    let (_, ppm3, resync3) = ctrl.on_video_timing(1_120_000, 2_000_000, 500, 4_200_000, 0.5);
    assert!(resync3, "Expected resync_required after > 1000 ms sustained > 80 ms drift");
    assert!(ppm3.abs() <= MAX_RESAMPLER_PPM);
}

#[test]
fn camilladsp_importer_hardens_aliases_paths_and_delay_budget() {
    // Reject YAML anchors/aliases
    let alias_yaml = "filters:\n  a: &ref\n    type: Gain\n    parameters:\n      gain: -2.0\n  b: *ref\npipeline: []\n";
    assert!(import_camilladsp_bundle(alias_yaml, &[]).is_err());

    // Reject path traversal in FIR filename
    let trav_yaml = "filters:\n  f1:\n    type: Conv\n    parameters:\n      filename: ../etc/passwd\npipeline:\n  - type: Filter\n    channels: [0]\n    names: [f1]\n";
    assert!(import_camilladsp_bundle(trav_yaml, &[]).is_err());

    // Valid PEQ + Gain bundle succeeds with <= 100 ms total dsp_group_delay_us
    let valid_yaml = r#"
filters:
  peq_fl:
    type: Biquad
    parameters:
      type: Peaking
      freq: 120.0
      q: 2.5
      gain: -4.5
  trim_fl:
    type: Gain
    parameters:
      gain: -1.2
      inverted: false
pipeline:
  - type: Filter
    channels: [0]
    names: [peq_fl, trim_fl]
"#;
    let imported = import_camilladsp_bundle(valid_yaml, &[]).unwrap();
    assert!(imported.response.ready_to_apply);
    assert!(imported.response.dsp_group_delay_us <= 100_000);
    assert!(imported.profile.channels.contains_key("FL"));
}
