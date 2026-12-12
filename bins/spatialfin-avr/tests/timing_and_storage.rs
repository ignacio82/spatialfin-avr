use avr_protocol::http::ControlPlaneBackend;
use avr_protocol::{
    LearnedHardwareDelay, PlaybackReadyRequest, RoomProfileResponse, SessionStartRequest,
    SetSyncDelayRequest,
};
use spatialfin_avr::bitstream::FirstPacketBurstPtsTracker;
use spatialfin_avr::dsp::{VideoDriftController, DRIFT_RING_CAPACITY};
use spatialfin_avr::local_alsa::{
    compute_lpcm_mlp_anchor_us, compute_warm_lpcm_padding_or_trim_frames,
};
use spatialfin_avr::multi_room::MultiRoomAvrBackend;
use spatialfin_avr::runtime::align_bitstream_first_burst_play_at_us;
use spatialfin_avr::storage::AvrStorage;
use spatialfin_avr::timing::{
    canonical_codec_family, compute_unified_causal_launch, format_delay_key,
    resolve_effective_hw_delay, BITSTREAM_DECODE_PRIME_US, BITSTREAM_PREROLL_COLD_US,
    BITSTREAM_PREROLL_WARM_US, LAUNCH_MARGIN_US, LPCM_DECODE_PRIME_US, MAX_HW_DELAY_US,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::RwLock;

#[test]
fn unified_launch_math_aligns_cold_warm_lpcm_and_bitstream_and_clamps_500ms() {
    let now = 50_000_000;
    let (t_dac_lpcm, t_play_lpcm, _, budget_lpcm) = compute_unified_causal_launch(
        now,
        LPCM_DECODE_PRIME_US,
        18_500,
        420_000,
        9_000,
        600_000,
        0,
        LAUNCH_MARGIN_US,
    );
    assert_eq!(t_dac_lpcm, now + 40_000 + 600_000 + 40_000);
    assert_eq!(t_play_lpcm, t_dac_lpcm + 18_500 + 420_000 + 9_000);
    assert_eq!(budget_lpcm.effective_hw_delay_us, 420_000);

    // Clamp > 500 ms ceiling
    let (_, _, _, clamped) = compute_unified_causal_launch(
        now,
        BITSTREAM_DECODE_PRIME_US,
        0,
        900_000,
        9_000,
        600_000,
        BITSTREAM_PREROLL_COLD_US,
        LAUNCH_MARGIN_US,
    );
    assert_eq!(clamped.effective_hw_delay_us, MAX_HW_DELAY_US);

    // Warm bitstream uses 80 ms preroll vs cold 300 ms
    let (_, _, _, warm_bs) = compute_unified_causal_launch(
        now,
        BITSTREAM_DECODE_PRIME_US,
        0,
        150_000,
        9_000,
        600_000,
        BITSTREAM_PREROLL_WARM_US,
        LAUNCH_MARGIN_US,
    );
    assert_eq!(warm_bs.actual_preroll_us, BITSTREAM_PREROLL_WARM_US);
}

#[test]
fn truehd_mat_burst_pts_uses_first_packet_and_negative_seek_delta_never_precedes_t_dac_0() {
    let mut tracker = FirstPacketBurstPtsTracker::default();
    let first_pts = 1_000_000;
    for i in 0..24_i64 {
        tracker.on_packet_in(first_pts + i * 833);
    }
    assert_eq!(
        tracker.take_for_emitted_burst(first_pts + 23 * 833),
        first_pts
    );

    // Negative backward-seek delta clamps cleanly to t_dac_0
    let t_dac_0 = 20_000_000;
    assert_eq!(
        align_bitstream_first_burst_play_at_us(t_dac_0, 5_000_000, 4_960_000),
        t_dac_0
    );
    assert_eq!(
        align_bitstream_first_burst_play_at_us(t_dac_0, 5_000_000, 5_025_000),
        t_dac_0 + 25_000
    );
}

#[test]
fn lpcm_warm_phase_alignment_and_drift_anchor_and_2048_ring_inverse_lookup() {
    // Ring holds 960 frames (20 ms) at 48 kHz; play_at_us is 30 ms from now -> pad 480 frames (10 ms)
    let pad = compute_warm_lpcm_padding_or_trim_frames(1_030_000, 1_000_000, 960, 48_000);
    assert_eq!(pad, 480);
    // Late play_at_us (15 ms from now while ring has 20 ms) -> trim -240 frames (-5 ms)
    let trim = compute_warm_lpcm_padding_or_trim_frames(1_015_000, 1_000_000, 960, 48_000);
    assert_eq!(trim, -240);

    // LPCM MLP anchor includes snd_delay_us + dsp_group_delay_us + effective_hw_delay_us + max_air_flight_us
    assert_eq!(
        compute_lpcm_mlp_anchor_us(10_000_000, 20_000, 18_500, 120_000, 9_000),
        10_167_500
    );

    // 2048-entry drift ring holds >= 21s at 94 bursts/s and supports inverse PTS lookup + drift_edit_epoch
    let mut ctrl = VideoDriftController::default();
    let e0 = ctrl.drift_edit_epoch();
    for i in 0..(DRIFT_RING_CAPACITY as i64) {
        let step_us = i * 10_667; // ~94 bursts/s DTS-HD
        ctrl.record_emitted(100_000_000 + step_us, step_us);
    }
    assert_eq!(ctrl.ring_len(), DRIFT_RING_CAPACITY);
    let mid_pts = 10_000_000;
    let mlp = ctrl.expected_mlp_avr_us_for_pts(mid_pts).unwrap();
    assert!((mlp - (100_000_000 + mid_pts)).abs() <= 5);
    ctrl.notify_discrete_edit();
    assert_eq!(ctrl.drift_edit_epoch(), e0 + 1);
}

fn make_temp_dir(prefix: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "spatialfin-avr-{prefix}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn atomic_bak_rotation_recovers_corrupt_primary_and_fails_closed_when_both_corrupt() {
    let tmp = make_temp_dir("bak-test");
    let storage = AvrStorage::open(tmp.clone()).unwrap();
    let mut state = storage.load_or_init_state("Cinema").unwrap();
    state.rooms[0].learned_hw_delays.insert(
        format_delay_key("alsa-0", "hdmi_bitstream", "truehd"),
        LearnedHardwareDelay {
            delay_us: 145_000,
            eld_monitor_name: Some("SONOS ARC".into()),
            source: "manual".into(),
            confidence: None,
            updated_at_ms: 1_700_000_000_000,
        },
    );
    // First save puts state into avr_state.json; second save rotates verified state into .bak
    storage.save_state(&state).unwrap();
    storage.save_state(&state).unwrap();
    assert!(tmp.join("avr_state.json.bak").exists());

    // Corrupt primary avr_state.json
    std::fs::write(tmp.join("avr_state.json"), b"{ corrupt json").unwrap();

    // Reopen storage and verify automatic rename to .corrupt.<ts> + restore from .bak
    let storage2 = AvrStorage::open(tmp.clone()).unwrap();
    let recovered = storage2.load_or_init_state("Cinema").unwrap();
    assert!(storage2.is_storage_degraded());
    assert_eq!(
        recovered.rooms[0]
            .learned_hw_delays
            .get("alsa-0|hdmi_bitstream|truehd")
            .unwrap()
            .delay_us,
        145_000
    );
    let has_corrupt_renamed = std::fs::read_dir(&tmp)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("avr_state.json.corrupt."));
    assert!(has_corrupt_renamed);

    // Corrupt BOTH primary and .bak -> must fail closed (Err), never wipe state
    std::fs::write(tmp.join("avr_state.json"), b"{ bad 1").unwrap();
    std::fs::write(tmp.join("avr_state.json.bak"), b"{ bad 2").unwrap();
    let storage3 = AvrStorage::open(tmp.clone()).unwrap();
    assert!(storage3.load_or_init_state("Cinema").is_err());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn put_room_profile_preserves_learned_hw_delays_and_set_delete_sync_delay_work() {
    let tmp = make_temp_dir("profile-delays");
    let storage = AvrStorage::open(tmp.clone()).unwrap();
    let state = storage.load_or_init_state("Theater").unwrap();
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));
    let backend = MultiRoomAvrBackend::new(
        storage,
        state,
        keys,
        avr_protocol::ssrf::SsrfPolicy::default(),
        8937,
        &[],
    )
    .unwrap();

    // Start an active session owned by "tablet-1"
    backend
        .session_start(
            "tablet-1".into(),
            "sess-sync-1".into(),
            SessionStartRequest {
                source_type: "jellyfin".into(),
                stream_url: "http://127.0.0.1:8096/Audio/1/stream".into(),
                stream_layout: "multi_stream_container".into(),
                media_source_id: Some("src-1".into()),
                audio_stream_index: 1,
                source_codec: Some("truehd".into()),
                target_pts_us: 0,
                jellyfin_token: None,
                force_takeover: true,
            },
        )
        .await
        .unwrap();
    let ready = backend
        .playback_ready(
            "sess-sync-1".into(),
            PlaybackReadyRequest {
                barrier_seq: 1,
                actual_pts_us: 0,
            },
        )
        .await
        .unwrap();
    assert!(ready.delay_budget_us.is_some());

    // Non-owner rejected with sync_not_owner
    let err = backend
        .set_sync_delay(
            "other-client".into(),
            "sess-sync-1".into(),
            SetSyncDelayRequest {
                delay_us: 140_000,
                persist: true,
                source: "manual".into(),
                confidence: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "sync_not_owner");

    // Owner persists learned delay
    let saved = backend
        .set_sync_delay(
            "tablet-1".into(),
            "sess-sync-1".into(),
            SetSyncDelayRequest {
                delay_us: 140_000,
                persist: true,
                source: "manual".into(),
                confidence: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(saved.applied_delay_us, 140_000);
    assert!(saved.persisted);

    // Legacy PUT /api/v1/room/profile must NOT overwrite learned_hw_delays!
    let (mut profile, etag): (RoomProfileResponse, String) = backend.get_room_profile().await;
    profile.room_name = "Theater Renamed".into();
    backend
        .put_room_profile(Some(etag), profile)
        .await
        .unwrap();
    let st = backend.status().await;
    assert_eq!(
        st.learned_hw_delays.get(&saved.delay_key).unwrap().delay_us,
        140_000
    );

    // DELETE single key removes it cleanly
    let del = backend
        .delete_sync_delays(Some(saved.delay_key.clone()))
        .await
        .unwrap();
    assert_eq!(del.deleted_count, 1);
    assert!(backend.status().await.learned_hw_delays.is_empty());

    // Verify canonical codec family mapping and ELD mismatch fallback
    assert_eq!(canonical_codec_family("truehd-atmos"), "truehd");
    assert_eq!(canonical_codec_family("eac3-joc"), "eac3");
    assert_eq!(canonical_codec_family("dtsx"), "dts-hd");
    let (d, src, _) = resolve_effective_hw_delay(
        &BTreeMap::new(),
        "alsa-0",
        "hdmi_bitstream",
        "truehd",
        Some("NEW BAR"),
        20_000,
        40_000,
        Some("OLD BAR"),
    );
    assert_eq!(d, 0);
    assert_eq!(src, "default");
    let _ = std::fs::remove_dir_all(&tmp);
}
