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
