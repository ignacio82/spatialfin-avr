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
    let pcm = vec![[2_000_000_i32; 16]; 40];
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

#[test]
fn phase1_range_validation_rejects_200_on_nonzero_offset_and_detects_truncation() {
    use reqwest::StatusCode;
    use spatialfin_avr::ingest::validate_range_response;

    // 200 OK on non-zero Range offset must be rejected outright
    let err_200 = validate_range_response(1024, StatusCode::OK, None, 4096, Some(10_000))
        .expect_err("200 OK on offset > 0 must be rejected");
    assert_eq!(err_200.stage, "ingest");
    assert!(!err_200.retryable);

    // Mismatched Content-Range start byte must be rejected as retryable truncation
    let err_cr = validate_range_response(
        4096,
        StatusCode::PARTIAL_CONTENT,
        Some("bytes 0-4095/10000"),
        4096,
        Some(10_000),
    )
    .expect_err("Content-Range start mismatch must fail");
    assert_eq!(err_cr.code, "http_truncated");
    assert!(err_cr.retryable);

    // Empty read before content_length must be treated as transient truncation (not EOF)
    let err_trunc = validate_range_response(
        4096,
        StatusCode::PARTIAL_CONTENT,
        Some("bytes 4096-8191/10000"),
        0,
        Some(10_000),
    )
    .expect_err("0 bytes before content_length must fail as http_truncated");
    assert_eq!(err_trunc.code, "http_truncated");
    assert!(err_trunc.retryable);

    // Valid 206 with matching Content-Range updates total length
    let total = validate_range_response(
        4096,
        StatusCode::PARTIAL_CONTENT,
        Some("bytes 4096-8191/16384"),
        4096,
        None,
    )
    .expect("Valid 206 response should pass");
    assert_eq!(total, Some(16_384));

    // Auth / 404 errors are classified non-retryable
    let err_401 = validate_range_response(0, StatusCode::UNAUTHORIZED, None, 0, None)
        .expect_err("401 must fail");
    assert_eq!(err_401.code, "http_auth");
    assert!(!err_401.retryable);
}

#[test]
fn phase1_corrupt_packet_policy_skips_up_to_5_and_resets_on_valid_frame() {
    use spatialfin_avr::ingest::CorruptPacketResyncPolicy;

    let mut policy = CorruptPacketResyncPolicy::new();
    for _ in 0..5 {
        assert!(policy.on_corrupt_packet(), "Up to 5 consecutive corrupt packets should skip");
    }
    assert!(!policy.on_corrupt_packet(), "6th consecutive corrupt packet must fail");
    assert_eq!(policy.total_skipped(), 5);

    policy.on_valid_frame();
    assert!(policy.on_corrupt_packet(), "Valid frame resets consecutive corrupt counter");
}

#[test]
fn phase1_alsa_health_suppresses_heartbeat_and_tracks_reopen_backoff() {
    use spatialfin_avr::local_alsa::{
        is_deterministic_alsa_capability_error, AlsaRecoveryTracker, LocalAlsaHealthState,
        ALSA_REOPEN_BACKOFF_MS,
    };

    let health = LocalAlsaHealthState::new("local-hdmi", "plughw:0,3");
    assert!(health.should_emit_online_heartbeat());
    // Closed with queued audio suppresses online heartbeat
    health.set_closed(true);
    health.set_has_queued_audio(true);
    assert!(!health.should_emit_online_heartbeat());

    // Committing hardware frames restores healthy online heartbeat
    health.record_hw_commit(480, 10_000_000);
    assert!(health.should_emit_online_heartbeat());
    assert!(!health.is_stalled_during_playback(11_000_000, 1_500_000));
    assert!(health.is_stalled_during_playback(12_000_000, 1_500_000));

    // Marking faulted suppresses heartbeat immediately
    health.mark_faulted("EIO");
    assert!(!health.should_emit_online_heartbeat());
    assert!(health.is_stalled_during_playback(10_100_000, 1_500_000));

    // XRUN threshold (3 in 5s) + 3-attempt reopen backoff (100, 300, 600 ms)
    let mut rec = AlsaRecoveryTracker::new();
    assert!(!rec.record_xrun(1_000_000));
    assert!(!rec.record_xrun(2_000_000));
    assert!(rec.record_xrun(3_000_000));
    assert_eq!(rec.next_reopen_backoff_ms(), Some(ALSA_REOPEN_BACKOFF_MS[0]));
    assert_eq!(rec.next_reopen_backoff_ms(), Some(ALSA_REOPEN_BACKOFF_MS[1]));
    assert_eq!(rec.next_reopen_backoff_ms(), Some(ALSA_REOPEN_BACKOFF_MS[2]));
    assert_eq!(rec.next_reopen_backoff_ms(), None);

    // Deterministic vs transient ALSA error classification
    assert!(is_deterministic_alsa_capability_error("ALSA bitstream set_rate(192000) failed: EINVAL"));
    assert!(is_deterministic_alsa_capability_error("HDMI hw rate mismatch for bitstream"));
    assert!(!is_deterministic_alsa_capability_error("ALSA bitstream writei failed: EIO"));
}

#[test]
fn phase1_drift_controller_bounds_extrapolation_and_flags_staleness() {
    use spatialfin_avr::dsp::{VideoDriftController, MAX_EMITTED_EXTRAPOLATION_US};

    let mut ctrl = VideoDriftController::default();
    assert!(ctrl.is_emitted_stale(1_000_000, 1_500_000));
    ctrl.record_emitted(5_000_000, 1_000_000);
    // Within 1.5s bound -> valid extrapolation and not stale
    assert!(ctrl.audio_heard_pts_us(5_000_000 + MAX_EMITTED_EXTRAPOLATION_US).is_some());
    assert!(!ctrl.is_emitted_stale(5_000_000 + MAX_EMITTED_EXTRAPOLATION_US, 1_500_000));
    // Beyond 1.5s bound -> stops extrapolating and flags stale
    assert!(ctrl.audio_heard_pts_us(5_000_000 + MAX_EMITTED_EXTRAPOLATION_US + 1).is_none());
    assert!(ctrl.is_emitted_stale(5_000_000 + MAX_EMITTED_EXTRAPOLATION_US + 1, 1_500_000));
}

#[tokio::test]
async fn phase1_http_range_client_retries_transient_truncation_and_tracks_health() {
    use avr_protocol::ssrf::SsrfPolicy;
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use spatialfin_avr::ingest::{HttpRangeIngestClient, RangeReaderConfig};
    use spatialfin_avr::runtime::PipelineHealthTracker;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = attempts.clone();
    let payload: Vec<u8> = (0..16_384).map(|i| (i % 251) as u8).collect();
    let payload_clone = payload.clone();

    let app = Router::new().route(
        "/media/retry.bin",
        get(move |req: axum::extract::Request| {
            let att = attempts_clone.clone();
            let body = payload_clone.clone();
            async move {
                if req.method() == axum::http::Method::HEAD {
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_LENGTH, body.len().to_string())],
                    )
                        .into_response();
                }
                let n = att.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Simulate transient 503 proxy error
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                if n == 1 {
                    // Simulate truncated 0-byte 206 response before content_length
                    return (
                        StatusCode::PARTIAL_CONTENT,
                        [(header::CONTENT_RANGE, format!("bytes 0-1023/{}", body.len()))],
                        Vec::<u8>::new(),
                    )
                        .into_response();
                }
                (
                    StatusCode::PARTIAL_CONTENT,
                    [(header::CONTENT_RANGE, format!("bytes 0-1023/{}", body.len()))],
                    body[0..1024].to_vec(),
                )
                    .into_response()
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let health = Arc::new(PipelineHealthTracker::new(1, 1));
    let mut client = HttpRangeIngestClient::connect_with_health(
        RangeReaderConfig {
            url: format!("http://{}/media/retry.bin", addr),
            jellyfin_token: None,
            skip_threshold_bytes: 256 * 1024,
            ssrf_policy: SsrfPolicy {
                self_listen_port: 1984,
                allow_loopback_jellyfin: true,
                allowed_origins: vec![],
            },
        },
        Some(health.clone()),
        None,
    )
    .await
    .expect("HEAD connect should succeed");

    let chunk = client
        .read_range_classified(0, 1024)
        .await
        .expect("Transient 503 + truncation should succeed on retry");
    assert_eq!(chunk.len(), 1024);
    assert_eq!(chunk, payload[0..1024]);
    assert_eq!(health.counters().http_retries, 2);

    srv.abort();
}
