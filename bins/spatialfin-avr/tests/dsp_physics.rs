use avr_protocol::{RoomProfileResponse, RoomSpeakerConfig};
use spatialfin_avr::calibration_tier1::import_camilladsp_bundle;
use spatialfin_avr::dsp::{
    DriftMicroResampler, RoomEqProfile, TheaterDspEngine, VideoDriftController, DSP_BLOCK_FRAMES,
    LIMITER_CEILING_LINEAR, LIMITER_LOOKAHEAD_US, MAX_RESAMPLER_PPM,
};
use spatialfin_avr::spatial::{LogicalAudioBlock, ROLE_FC, ROLE_FL, ROLE_FR, ROLE_LFE, ROLE_SL, ROLE_SR};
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

#[test]
fn full_range_mono_downmix_preserves_bass_and_dialogue_and_caps_at_limiter() {
    let profile = RoomProfileResponse {
        schema_version: 1,
        room_profile_version: 1,
        room_name: "Big bedroom".to_string(),
        layout: "1.0".to_string(),
        lcr_screen_plane: None,
        speakers: vec![RoomSpeakerConfig {
            role: "MONO".to_string(),
            client_id: "home-assistant-voice-091085".to_string(),
            channel_index: 0,
            transport_tier: "wifi_sendspin_ws".to_string(),
            coord_m: vec![0.0, 0.0, -2.5],
            fixed_hw_delay_us: 15_000,
            room_geom_delay_us: 0,
            trim_db: 0.0,
            polarity_invert: false,
            crossover_hz: 80,
            crossover_slope_db_oct: 24,
        }],
    };
    let mut dsp = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.95);
    dsp.set_volume(0.95, false);

    // Low 50 Hz LFE/bass + 1 kHz dialogue center must both pass through cleanly
    let mut peak = 0.0_f32;
    for b in 0..8 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        for f in 0..DSP_BLOCK_FRAMES {
            let idx = (b as usize * DSP_BLOCK_FRAMES + f) as f32;
            block.channels[ROLE_LFE][f] = (2.0 * std::f32::consts::PI * 50.0 * idx / 48_000.0).sin() * 0.8;
            block.channels[ROLE_FC][f] = (2.0 * std::f32::consts::PI * 1_000.0 * idx / 48_000.0).sin() * 0.8;
        }
        let out = dsp.process_block(&block);
        assert_eq!(out.speaker_samples.len(), 1);
        for &s in &out.speaker_samples[0].3 {
            peak = peak.max(s.abs());
        }
    }
    assert!(peak > 0.25, "Expected full-range MONO downmix peak > 0.25, got {}", peak);
    assert!(peak <= LIMITER_CEILING_LINEAR + 1e-4);
}

#[test]
fn drift_micro_resampler_tracks_plus_minus_100ppm_accurately_across_500_blocks() {
    for ppm in [100.0, -100.0] {
        let mut resampler = DriftMicroResampler::new();
        let mut consumed_total = 0.0_f64;
        let mut blocks_pulled = 0usize;
        let mut sample_idx = 0usize;

        while blocks_pulled < 500 {
            let mut in_block = LogicalAudioBlock::silence(0, 48_000, DSP_BLOCK_FRAMES);
            for f in 0..DSP_BLOCK_FRAMES {
                in_block.channels[ROLE_FL][f] =
                    (2.0 * std::f32::consts::PI * 440.0 * sample_idx as f32 / 48_000.0).sin() * 0.5;
                sample_idx += 1;
            }
            resampler.push_block(&in_block);
            while let Some((out_b, consumed)) = resampler.pull_480_frames(ppm, 0) {
                consumed_total += consumed;
                blocks_pulled += 1;
                for &s in &out_b.channels[ROLE_FL] {
                    assert!(s.is_finite() && s.abs() <= 0.6);
                }
                if blocks_pulled >= 500 {
                    break;
                }
            }
        }

        let nominal = 500.0 * DSP_BLOCK_FRAMES as f64;
        let expected = nominal * (1.0 + ppm * 1e-6);
        assert!(
            (consumed_total - expected).abs() < 1e-3,
            "ppm={}: consumed {} vs expected {}",
            ppm,
            consumed_total,
            expected
        );
    }
}

#[test]
fn stereo_2_0_folds_phantom_center_surrounds_and_lfe_while_keeping_fl_fr_discrete() {
    let profile = RoomProfileResponse {
        schema_version: 1,
        room_profile_version: 1,
        room_name: "Stereo Test".to_string(),
        layout: "2.0".to_string(),
        lcr_screen_plane: None,
        speakers: vec![
            RoomSpeakerConfig {
                role: "FL".to_string(),
                client_id: "spk-l".to_string(),
                channel_index: 0,
                transport_tier: "wifi_sendspin_ws".to_string(),
                coord_m: vec![-1.25, 0.0, -2.5],
                fixed_hw_delay_us: 15_000,
                room_geom_delay_us: 0,
                trim_db: 0.0,
                polarity_invert: false,
                crossover_hz: 80,
                crossover_slope_db_oct: 24,
            },
            RoomSpeakerConfig {
                role: "FR".to_string(),
                client_id: "spk-r".to_string(),
                channel_index: 0,
                transport_tier: "wifi_sendspin_ws".to_string(),
                coord_m: vec![1.25, 0.0, -2.5],
                fixed_hw_delay_us: 15_000,
                room_geom_delay_us: 0,
                trim_db: 0.0,
                polarity_invert: false,
                crossover_hz: 80,
                crossover_slope_db_oct: 24,
            },
        ],
    };

    // 1. Pure FL tone must stay discrete on FL (FR stays silent)
    let mut dsp_fl = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.95);
    dsp_fl.set_volume(0.8, false);
    let mut peak_l = 0.0_f32;
    let mut peak_r = 0.0_f32;
    for b in 0..4 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        for f in 0..DSP_BLOCK_FRAMES {
            block.channels[ROLE_FL][f] = 0.5 * ((b as usize * DSP_BLOCK_FRAMES + f) as f32 * 0.08).sin();
        }
        let out = dsp_fl.process_block(&block);
        for &s in &out.speaker_samples[0].3 {
            peak_l = peak_l.max(s.abs());
        }
        for &s in &out.speaker_samples[1].3 {
            peak_r = peak_r.max(s.abs());
        }
    }
    assert!(peak_l > 0.25, "Expected strong FL output, got {}", peak_l);
    assert!(peak_r < 1e-6, "Expected silent FR when only FL driven, got {}", peak_r);

    // 2. Pure FC dialogue + SL/SR + LFE must fold symmetrically into FL and FR (phantom center!)
    let mut dsp_fc = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.95);
    dsp_fc.set_volume(0.8, false);
    let mut fc_l = 0.0_f32;
    let mut fc_r = 0.0_f32;
    for b in 0..4 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        for f in 0..DSP_BLOCK_FRAMES {
            let s = 0.4 * ((b as usize * DSP_BLOCK_FRAMES + f) as f32 * 0.06).sin();
            block.channels[ROLE_FC][f] = s;
            block.channels[ROLE_LFE][f] = 0.2 * s;
            block.channels[ROLE_SL][f] = 0.1 * s;
            block.channels[ROLE_SR][f] = 0.1 * s;
        }
        let out = dsp_fc.process_block(&block);
        for &s in &out.speaker_samples[0].3 {
            fc_l = fc_l.max(s.abs());
        }
        for &s in &out.speaker_samples[1].3 {
            fc_r = fc_r.max(s.abs());
        }
    }
    assert!(fc_l > 0.15 && fc_r > 0.15, "Expected phantom center on both FL={} FR={}", fc_l, fc_r);
    assert!((fc_l - fc_r).abs() < 1e-4, "Phantom center must balance FL={} vs FR={}", fc_l, fc_r);

    // 3. Pure FR stays on FR
    let mut dsp_fr = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.95);
    dsp_fr.set_volume(0.8, false);
    let mut only_l = 0.0_f32;
    let mut only_r = 0.0_f32;
    for b in 0..4 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        for f in 0..DSP_BLOCK_FRAMES {
            block.channels[ROLE_FR][f] = 0.5 * ((b as usize * DSP_BLOCK_FRAMES + f) as f32 * 0.08).sin();
        }
        let out = dsp_fr.process_block(&block);
        for &s in &out.speaker_samples[0].3 {
            only_l = only_l.max(s.abs());
        }
        for &s in &out.speaker_samples[1].3 {
            only_r = only_r.max(s.abs());
        }
    }
    assert!(only_l < 1e-6 && only_r > 0.25);
}

#[test]
fn multi_speaker_heterogeneous_hw_delay_aligns_faster_dac_to_slowest() {
    let profile = RoomProfileResponse {
        schema_version: 1,
        room_profile_version: 1,
        room_name: "Mixed Hardware Delay".to_string(),
        layout: "2.0".to_string(),
        lcr_screen_plane: None,
        speakers: vec![
            RoomSpeakerConfig {
                role: "FL".to_string(),
                client_id: "wired-dac".to_string(),
                channel_index: 0,
                transport_tier: "wired_front_multich".to_string(),
                coord_m: vec![-1.25, 0.0, -2.5],
                fixed_hw_delay_us: 12_000, // 20 ms faster than FR -> must be delayed 960 samples!
                room_geom_delay_us: 0,
                trim_db: 0.0,
                polarity_invert: false,
                crossover_hz: 80,
                crossover_slope_db_oct: 24,
            },
            RoomSpeakerConfig {
                role: "FR".to_string(),
                client_id: "wifi-dsp-speaker".to_string(),
                channel_index: 0,
                transport_tier: "wifi_sendspin_ws".to_string(),
                coord_m: vec![1.25, 0.0, -2.5],
                fixed_hw_delay_us: 32_000,
                room_geom_delay_us: 0,
                trim_db: 0.0,
                polarity_invert: false,
                crossover_hz: 80,
                crossover_slope_db_oct: 24,
            },
        ],
    };

    let mut dsp = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.95);
    dsp.set_volume(0.8, false);

    let mut fl_trace = Vec::new();
    let mut fr_trace = Vec::new();
    for b in 0..5 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        if b == 0 {
            block.channels[ROLE_FL][10] = 0.8;
            block.channels[ROLE_FR][10] = 0.8;
        }
        let out = dsp.process_block(&block);
        fl_trace.extend_from_slice(&out.speaker_samples[0].3);
        fr_trace.extend_from_slice(&out.speaker_samples[1].3);
    }

    let fl_peak_idx = fl_trace
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
        .map(|(i, _)| i)
        .unwrap();
    let fr_peak_idx = fr_trace
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
        .map(|(i, _)| i)
        .unwrap();

    // 20 ms at 48 kHz = 960 samples exact relative delay
    assert_eq!(
        fl_peak_idx.saturating_sub(fr_peak_idx),
        960,
        "Expected FL peak ({}) to trail FR peak ({}) by 960 samples (20 ms)",
        fl_peak_idx,
        fr_peak_idx
    );
}

#[test]
fn upmix_modes_route_all_channel_stereo_and_height_ambience_within_limiter_ceiling() {
    use spatialfin_avr::dsp::UpmixMode;

    let mut profile = default_room_profile("Atmos 5.1.2 Upmix");
    let mut tfl = profile.speakers[0].clone();
    tfl.role = "TFL".to_string();
    tfl.channel_index = 4;
    let mut tfr = profile.speakers[1].clone();
    tfr.role = "TFR".to_string();
    tfr.channel_index = 5;
    profile.speakers.push(tfl);
    profile.speakers.push(tfr);

    let peak_for_role = |out: &spatialfin_avr::dsp::ProcessedPhysicalBlock, role: &str| -> f32 {
        out.speaker_samples
            .iter()
            .find(|(r, _, _, _)| r == role)
            .map(|(_, _, _, samples)| samples.iter().fold(0.0_f32, |m, s| m.max(s.abs())))
            .unwrap_or(0.0)
    };

    // 1. Native mode: stereo 2.0 input keeps SL/SR/TFL/TFR silent
    let mut dsp_native = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.95);
    dsp_native.set_volume(0.9, false);
    dsp_native.set_upmix_mode(UpmixMode::Native);
    let mut native_sl = 0.0_f32;
    let mut native_tfl = 0.0_f32;
    for b in 0..5 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        for f in 0..DSP_BLOCK_FRAMES {
            let t = (b as usize * DSP_BLOCK_FRAMES + f) as f32;
            block.channels[ROLE_FL][f] = 0.5 * (t * 0.09).sin();
            block.channels[ROLE_FR][f] = 0.5 * (t * 0.13).sin();
        }
        let out = dsp_native.process_block(&block);
        native_sl = native_sl.max(peak_for_role(&out, "SL"));
        native_tfl = native_tfl.max(peak_for_role(&out, "TFL"));
    }
    assert!(native_sl < 1e-6 && native_tfl < 1e-6);

    // 2. AllChannelStereo: mirrors stereo FL/FR into SL/SR and phantom FC
    let mut dsp_all = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.95);
    dsp_all.set_volume(0.9, false);
    dsp_all.set_upmix_mode(UpmixMode::AllChannelStereo);
    let mut all_sl = 0.0_f32;
    let mut all_sr = 0.0_f32;
    let mut all_fc = 0.0_f32;
    for b in 0..5 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        for f in 0..DSP_BLOCK_FRAMES {
            let t = (b as usize * DSP_BLOCK_FRAMES + f) as f32;
            block.channels[ROLE_FL][f] = 0.5 * (t * 0.09).sin();
            block.channels[ROLE_FR][f] = 0.5 * (t * 0.13).sin();
        }
        let out = dsp_all.process_block(&block);
        all_sl = all_sl.max(peak_for_role(&out, "SL"));
        all_sr = all_sr.max(peak_for_role(&out, "SR"));
        all_fc = all_fc.max(peak_for_role(&out, "FC"));
    }
    assert!(all_sl > 0.05 && all_sr > 0.05 && all_fc > 0.05);

    // 3. DtsHeightUpmix: extracts decorrelated ambience into TFL/TFR and obeys -1.5 dBFS limiter
    let mut dsp_height = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.95);
    dsp_height.set_volume(0.9, false);
    dsp_height.set_upmix_mode(UpmixMode::DtsHeightUpmix);
    let mut h_tfl = 0.0_f32;
    let mut h_tfr = 0.0_f32;
    let mut max_any = 0.0_f32;
    for b in 0..6 {
        let mut block = LogicalAudioBlock::silence(b * 10_000, 48_000, DSP_BLOCK_FRAMES);
        for f in 0..DSP_BLOCK_FRAMES {
            let t = (b as usize * DSP_BLOCK_FRAMES + f) as f32;
            block.channels[ROLE_FL][f] = 0.6 * (t * 0.14).sin();
            block.channels[ROLE_FR][f] = 0.6 * (t * 0.21).sin();
        }
        let out = dsp_height.process_block(&block);
        h_tfl = h_tfl.max(peak_for_role(&out, "TFL"));
        h_tfr = h_tfr.max(peak_for_role(&out, "TFR"));
        for (_, _, _, samples) in &out.speaker_samples {
            for &s in samples {
                max_any = max_any.max(s.abs());
            }
        }
    }
    assert!(h_tfl > 0.02 && h_tfr > 0.02, "Expected decorrelated height energy TFL={} TFR={}", h_tfl, h_tfr);
    assert!(max_any <= LIMITER_CEILING_LINEAR + 1e-4);
}
