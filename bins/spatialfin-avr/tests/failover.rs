use spatialfin_avr::ingest::IngestPacket;
use spatialfin_avr::spatial::{SpatialRenderer, ROLE_FC, ROLE_FL, ROLE_LFE};
use spatialfin_avr::storage::default_room_profile;
use spatialfin_avr::truehd_vbap::{TrueHdAtmosRenderer, VbapPanner};

#[test]
fn truehd_vbap_excludes_lfe_normalizes_gains_and_fails_over_to_bed_under_200ms() {
    let mut profile = default_room_profile("Atmos Room");
    // Add overhead height speakers so 3D VBAP hull activates
    let mut tfl = profile.speakers[0].clone();
    tfl.role = "TFL".to_string();
    tfl.coord_m = vec![-1.2, 1.4, -1.5];
    let mut tfr = profile.speakers[1].clone();
    tfr.role = "TFR".to_string();
    tfr.coord_m = vec![1.2, 1.4, -1.5];
    profile.speakers.push(tfl);
    profile.speakers.push(tfr);

    let panner = VbapPanner::from_room_speakers(&profile.speakers);
    assert!(panner.is_3d(), "Expected 3D VBAP mode with elevated speakers");

    // Front-center OAMD object (x=0.5, y=0.0, z=0.0) -> concentrates on FC, zero LFE energy
    let fc_dir = VbapPanner::oamd_to_mlp_dir(0.5, 0.0, 0.0);
    let gains = panner.compute_gains(fc_dir);
    assert_eq!(gains[ROLE_LFE], 0.0, "VBAP must exclude LFE*");
    assert!(gains[ROLE_FC] > 0.7, "Expected dominant FC gain, got {:?}", gains);
    let sum_sq: f32 = gains.iter().map(|g| g * g).sum();
    assert!((sum_sq - 1.0).abs() < 1e-3, "Expected unity constant-power normalization");

    // 1-Major-Sync cache + < 200 ms lazy failover to bed decoder on malformed TrueHD frame
    let mut renderer = TrueHdAtmosRenderer::new("5.1.2", &profile.speakers);
    assert_eq!(renderer.status().renderer_mode, "truehd_vbap");

    // Good Major Sync frame cached (~1 KiB)
    let sync_pkt = IngestPacket::Compressed {
        codec: "truehd".to_string(),
        pts_us: 0,
        data: vec![0xF8, 0x72, 0x6F, 0xBA, 0x00, 0x01],
        is_major_sync: true,
    };
    assert!(renderer.render(&sync_pkt).is_ok());
    assert_eq!(renderer.cached_major_sync_len(), 6);

    // Render an object frame smoothly
    let obj_block = renderer.render_object_frame(10_000, &vec![0.5; 480], (0.0, 0.0, 0.0));
    assert!(obj_block.channels[ROLE_FL][479].abs() > 0.1);

    // Malformed packet triggers lazy bed failover in < 200 ms
    let bad_pkt = IngestPacket::Compressed {
        codec: "truehd".to_string(),
        pts_us: 20_000,
        data: vec![0xDE, 0xAD, 0xBE, 0xEF],
        is_major_sync: false,
    };
    assert!(renderer.render(&bad_pkt).is_ok());
    let st = renderer.status();
    assert_eq!(st.renderer_mode, "bed");
    assert!(st.fallback_active);
    assert!(renderer.last_failover_ms.unwrap() < 200);
}

#[test]
fn truehd_real_bitstream_and_oamd_vbap_object_rendering_works_end_to_end() {
    let mut profile = default_room_profile("Atmos 5.1.2 Room");
    let mut tfl = profile.speakers[0].clone();
    tfl.role = "TFL".to_string();
    tfl.coord_m = vec![-1.2, 1.4, -1.5];
    let mut tfr = profile.speakers[1].clone();
    tfr.role = "TFR".to_string();
    tfr.coord_m = vec![1.2, 1.4, -1.5];
    profile.speakers.push(tfl);
    profile.speakers.push(tfr);

    let mut renderer = TrueHdAtmosRenderer::new("5.1.2", &profile.speakers);
    // 1. Feed real TrueHD bitstream example from `truehd` crate
    let pkt = IngestPacket::Compressed {
        codec: "truehd".to_string(),
        pts_us: 0,
        data: truehd::process::EXAMPLE_DATA.to_vec(),
        is_major_sync: true,
    };
    let rendered = renderer.render(&pkt).unwrap();
    assert!(!renderer.status().fallback_active, "Valid TrueHD bitstream must not fail over");
    assert!(
        renderer.decoded_access_units > 0 && rendered.frames > 0,
        "Expected decoded TrueHD access units and audio frames (aus={}, frames={})",
        renderer.decoded_access_units,
        rendered.frames
    );

    // 2. Parse real OAMD payload from `oamd` crate via `truehd::structs::oamd` and render with synthetic 16-ch PCM
    let payload = truehd::structs::oamd::ObjectAudioMetadataPayload::read(oamd::EXAMPLE_DATA).unwrap();
    assert!(payload.object_count > 0);
    let mut pcm = vec![[0_i32; 16]; 40];
    for s in 0..40 {
        for ch in 0..16 {
            pcm[s][ch] = 2_000_000;
        }
    }
    let obj_block = renderer.render_oamd_payload_with_pcm(
        10_000,
        48_000,
        40,
        16,
        &pcm,
        &payload,
    );
    let total_energy: f32 = obj_block
        .channels
        .iter()
        .flat_map(|c| c.iter())
        .map(|s| s * s)
        .sum();
    assert!(
        total_energy > 0.01,
        "Expected non-zero 12-ch logical bus output from OAMD + VBAP rendering"
    );
}
