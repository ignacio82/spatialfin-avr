use avr_protocol::http::ControlPlaneBackend;
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{
    clock_boottime_us, ArmSyncReferenceRequest, SessionStartRequest, SyncReferenceRequest,
    BUS_SAMPLE_RATE_HZ,
};
use axum::http::StatusCode;
use spatialfin_avr::auto_sync_ref::{
    extract_8k_mono_reference, AutoSyncReferenceTap, BitstreamCodecParamsSnapshot,
    SyncRefErrorCode, TapCaptureMode, AUTO_SYNC_REF_SAMPLE_RATE_HZ,
};
use spatialfin_avr::dsp::VideoDriftController;
use spatialfin_avr::multi_room::MultiRoomAvrBackend;
use spatialfin_avr::storage::AvrStorage;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fresh_storage(label: &str) -> AvrStorage {
    let idx = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "spatialfin_avr_auto_sync_ref_{}_{}_{}",
        std::process::id(),
        label,
        idx
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    AvrStorage::open(dir).unwrap()
}

#[test]
fn lpcm_tap_extracts_8k_mono_aligned_to_t_dac_and_disarms_to_zero_bytes() {
    let tap = AutoSyncReferenceTap::new();
    assert_eq!(tap.buffered_stats(), (0, 0));

    let now_us = 10_000_000_i64;
    // Steady-state disarmed push must store 0 samples.
    tap.push_lpcm_mono_48k_block(now_us, 1, now_us, vec![1000; 480]);
    assert_eq!(tap.buffered_stats(), (0, 0));

    // Arm for 15 s
    tap.arm(
        now_us,
        15_000,
        "sess-lpcm".to_string(),
        2,
        7,
        TapCaptureMode::Lpcm,
        "lpcm".to_string(),
    );
    // Push 3.5 s (350 blocks of 10 ms @ 48 kHz) containing a 440 Hz tone.
    for b in 0..350_i64 {
        let block_t_dac_us = now_us + b * 10_000;
        let mut samples = Vec::with_capacity(480);
        for s in 0..480 {
            let t = ((b * 480 + s as i64) as f64) / (BUS_SAMPLE_RATE_HZ as f64);
            let val = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12000.0).round() as i16;
            samples.push(val);
        }
        tap.push_lpcm_mono_48k_block(now_us + 100, 2, block_t_dac_us, samples);
    }
    assert!(tap.buffered_stats().1 > 0);

    let snap = tap
        .take_snapshot_and_disarm(now_us + 500, "sess-lpcm", 2, 2, 7)
        .expect("snapshot must succeed");
    // Immediately disarmed & cleared to 0 bytes
    assert!(!tap.is_armed(now_us + 500));
    assert_eq!(tap.buffered_stats(), (0, 0));

    let drift = VideoDriftController::default();
    let extracted = extract_8k_mono_reference(
        snap,
        now_us + 500_000,
        now_us + 3_000_000,
        25_000,
        8_000,
        &drift,
    )
    .expect("LPCM extraction must succeed");

    assert_eq!(extracted.sample_rate_hz, AUTO_SYNC_REF_SAMPLE_RATE_HZ);
    assert_eq!(extracted.output_mode, "lpcm");
    assert_eq!(extracted.codec_family, "lpcm");
    assert_eq!(extracted.ref_start_avr_us, now_us + 500_000);
    // 2.5 s @ 8 kHz * 2 bytes = 40_000 bytes (allow small rubato edge tolerance)
    assert!(
        (extracted.pcm_8k_le_i16.len() as i64 - 40_000).abs() <= 64,
        "expected ~40000 bytes, got {}",
        extracted.pcm_8k_le_i16.len()
    );
}

#[test]
fn bitstream_tap_anchors_via_drift_controller_and_rejects_discontinuity() {
    let tap = AutoSyncReferenceTap::new();
    let now_us = 20_000_000_i64;
    let applied_hw_delay_us = 145_000_i64;
    let air_flight_us = 8_000_i64;

    tap.set_bitstream_codec_params(BitstreamCodecParamsSnapshot {
        codec_name: "pcm_s16le_test".to_string(),
        sample_rate_hz: BUS_SAMPLE_RATE_HZ,
        channels: 1,
        extradata: Vec::new(),
    });

    let mut drift = VideoDriftController::default();
    drift.set_bitstream_mode(true);
    let initial_epoch = drift.drift_edit_epoch();

    tap.arm(
        now_us,
        15_000,
        "sess-bs".to_string(),
        4,
        initial_epoch,
        TapCaptureMode::Bitstream,
        "truehd".to_string(),
    );

    // Emit 3.5 s of 10 ms packets; every 10th packet is a major sync frame.
    for i in 0..350_i64 {
        let pts_us = 1_000_000 + i * 10_000;
        let wire_us = now_us + i * 10_000;
        let mlp_us = wire_us + applied_hw_delay_us + air_flight_us;
        drift.record_emitted(mlp_us, pts_us);

        let mut bytes = Vec::with_capacity(480 * 2);
        for s in 0..480 {
            let t = ((i * 480 + s as i64) as f64) / (BUS_SAMPLE_RATE_HZ as f64);
            let sample = ((2.0 * std::f64::consts::PI * 660.0 * t).sin() * 14000.0).round() as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        tap.push_bitstream_packet(now_us + 100, 4, pts_us, i % 10 == 0, &bytes);
    }

    // Discontinuity if drift_edit_epoch advanced
    let err = tap
        .take_snapshot_and_disarm(now_us + 200, "sess-bs", 4, 4, initial_epoch + 1)
        .unwrap_err();
    assert_eq!(err.code, SyncRefErrorCode::Discontinuity);
    // Disarmed after discontinuity
    assert!(!tap.is_armed(now_us + 200));

    // Re-arm and extract cleanly
    tap.arm(
        now_us,
        15_000,
        "sess-bs".to_string(),
        4,
        initial_epoch,
        TapCaptureMode::Bitstream,
        "truehd".to_string(),
    );
    for i in 0..350_i64 {
        let pts_us = 1_000_000 + i * 10_000;
        let mut bytes = Vec::with_capacity(480 * 2);
        for s in 0..480 {
            let t = ((i * 480 + s as i64) as f64) / (BUS_SAMPLE_RATE_HZ as f64);
            let sample = ((2.0 * std::f64::consts::PI * 660.0 * t).sin() * 14000.0).round() as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        tap.push_bitstream_packet(now_us + 100, 4, pts_us, i % 10 == 0, &bytes);
    }

    let snap = tap
        .take_snapshot_and_disarm(now_us + 300, "sess-bs", 4, 4, initial_epoch)
        .expect("bitstream snapshot must succeed");
    let extracted = extract_8k_mono_reference(
        snap,
        now_us + 600_000,
        now_us + 3_100_000,
        applied_hw_delay_us,
        air_flight_us,
        &drift,
    )
    .expect("bitstream extraction must succeed");

    assert_eq!(extracted.output_mode, "hdmi_bitstream");
    assert_eq!(extracted.codec_family, "truehd");
    assert_eq!(extracted.applied_hw_delay_us, applied_hw_delay_us);
    assert_eq!(extracted.air_flight_us, air_flight_us);
    assert!(
        (extracted.ref_start_avr_us - (now_us + 600_000)).abs() <= 1_000,
        "expected ref_start near {}, got {}",
        now_us + 600_000,
        extracted.ref_start_avr_us
    );
}

#[tokio::test]
async fn room_backend_enforces_owner_auth_not_armed_busy_and_zero_temp_files() {
    let storage = fresh_storage("backend_guards");
    let temp_dir = storage.temp_dir();
    let state = storage.load_or_init_state("Living Room").unwrap();
    let keys = storage.load_or_init_sendspin_keys().unwrap();
    let backend = MultiRoomAvrBackend::new(
        storage,
        state,
        Arc::new(RwLock::new(keys)),
        SsrfPolicy {
            self_listen_port: 1984,
            allow_loopback_jellyfin: true,
            allowed_origins: vec![],
        },
        1984,
        &[],
    )
    .unwrap();
    let room = backend.default_room().await;

    // Capability advertised
    let info = room.info().await;
    assert_eq!(info.capabilities.get("live_auto_sync"), Some(&serde_json::json!(true)));

    // Start a cinema session owned by "owner-tablet"
    room.session_start(
        "owner-tablet".to_string(),
        "sess-1".to_string(),
        SessionStartRequest {
            source_type: "jellyfin".to_string(),
            stream_url: "http://127.0.0.1:8096/Audio/test/stream?static=true".to_string(),
            stream_layout: "multi_stream_container".to_string(),
            media_source_id: Some("ms-1".to_string()),
            audio_stream_index: 1,
            source_codec: Some("eac3".to_string()),
            target_pts_us: 0,
            jellyfin_token: None,
            force_takeover: false,
        },
    )
    .await
    .expect("session_start");

    // Put session into playing state (playback_ready without native stream fails open? No, wait:
    // without a real HTTP server, test playback_ready failure vs direct arm check)
    // Wait: let's check non-owner rejection on arm_sync_reference first:
    let non_owner_arm = room
        .arm_sync_reference(
            "static-admin".to_string(),
            "sess-1".to_string(),
            ArmSyncReferenceRequest {
                duration_ms: Some(15_000),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(non_owner_arm.status, StatusCode::FORBIDDEN);
    assert_eq!(non_owner_arm.code, "sync_not_owner");

    // Non-owner rejection on get_sync_reference (including static-admin!)
    let now_us = clock_boottime_us();
    let non_owner_get = room
        .get_sync_reference(
            "static-admin".to_string(),
            "sess-1".to_string(),
            SyncReferenceRequest {
                window_start_avr_us: now_us,
                window_end_avr_us: now_us + 3_000_000,
                barrier_seq: 1,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(non_owner_get.status, StatusCode::FORBIDDEN);
    assert_eq!(non_owner_get.code, "sync_not_owner");

    // Owner request while disarmed returns 409 sync_not_armed
    let not_armed = room
        .get_sync_reference(
            "owner-tablet".to_string(),
            "sess-1".to_string(),
            SyncReferenceRequest {
                window_start_avr_us: now_us,
                window_end_avr_us: now_us + 3_000_000,
                barrier_seq: 1,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(not_armed.status, StatusCode::CONFLICT);
    assert_eq!(not_armed.code, "sync_not_armed");

    // Invalid window (< 2.0 s) returns 400 invalid_sync_window
    let bad_win = room
        .get_sync_reference(
            "owner-tablet".to_string(),
            "sess-1".to_string(),
            SyncReferenceRequest {
                window_start_avr_us: now_us,
                window_end_avr_us: now_us + 500_000,
                barrier_seq: 1,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(bad_win.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_win.code, "invalid_sync_window");

    // Concurrent in-flight guard returns 429 sync_busy
    let tap = room.auto_sync_tap();
    let _busy_guard = tap.try_acquire_in_flight().expect("first guard");
    let busy_err = room
        .get_sync_reference(
            "owner-tablet".to_string(),
            "sess-1".to_string(),
            SyncReferenceRequest {
                window_start_avr_us: now_us,
                window_end_avr_us: now_us + 3_000_000,
                barrier_seq: 1,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(busy_err.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(busy_err.code, "sync_busy");
    drop(_busy_guard);

    // Zero disk writes in storage.temp_dir()
    let entries: Vec<_> = std::fs::read_dir(&temp_dir)
        .map(|it| it.filter_map(Result::ok).collect())
        .unwrap_or_default();
    assert!(
        entries.is_empty(),
        "storage.temp_dir() must remain empty during Auto-Sync (found {} files)",
        entries.len()
    );
}
