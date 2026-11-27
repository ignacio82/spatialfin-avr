use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{
    all_canonical_codec_tokens, validate_calibration_bundle_delay, validate_calibration_chime,
    validate_hello_request, validate_playback_load, validate_session_start, AvrStatusResponse,
    CalibrationApplyRequest, CalibrationBundleResponse, CalibrationCenterSnapPayload,
    CalibrationChimeRequest, CalibrationLipSyncChirpPayload, CalibrationRevertResponse,
    CalibrationSweepStartRequest, CalibrationSweepUploadResponse, ClockPingOkPayload,
    ClockPingRequest, DecoderFallbackPayload, HelloOkPayload, HelloRequest, HttpErrorResponse,
    MaStateChangedPayload, PairClaimRequest, PairClaimResponse, PlaybackLoadRequest,
    PlaybackPauseRequest, PlaybackReadyOkPayload, PlaybackReadyRequest,
    PlaybackResyncRequiredPayload, PlaybackStallRequest, PlaybackVideoTimingPayload,
    RoomProfileResponse, RoomProfileUpdatedPayload, RoomSetEqBypassRequest,
    RoomSetUpmixModeRequest, RoomSetVolumeRequest, RoomStateChangedPayload, RpcErrorPayload,
    SessionHeartbeatPayload, SessionReleasedPayload, SessionStartOkPayload, SessionStartRequest,
    SessionStopRequest, SpeakerDegradedPayload, SpeakerRestoredPayload, TelemetrySessionPayload,
    WsEnvelope,
};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, Deserialize)]
struct FixtureManifest {
    protocol_version: u32,
    fixtures: Vec<FixtureEntry>,
}

#[derive(Debug, Deserialize)]
struct FixtureEntry {
    path: String,
    transport: String,
    schema_kind: String,
    expect_valid: bool,
    expected_error_code: Option<String>,
}

fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas/theater-audio/v1/fixtures")
}

#[test]
fn all_spec0_manifest_fixtures_roundtrip_and_validate() {
    let root = fixtures_root();
    let manifest_raw = std::fs::read_to_string(root.join("manifest.json"))
        .expect("schemas/theater-audio/v1/fixtures/manifest.json missing");
    let manifest: FixtureManifest =
        serde_json::from_str(&manifest_raw).expect("manifest.json must parse");
    assert_eq!(manifest.protocol_version, 1);
    assert!(manifest.fixtures.len() >= 50);

    let ssrf = SsrfPolicy::default();

    for entry in &manifest.fixtures {
        let raw = std::fs::read_to_string(root.join(&entry.path))
            .unwrap_or_else(|e| panic!("Missing fixture {}: {}", entry.path, e));

        let payload_val: serde_json::Value = if entry.transport == "ws" {
            let env: WsEnvelope = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("WS envelope parse failed for {}: {}", entry.path, e));
            assert_eq!(env.v, 1, "fixture {} envelope version", entry.path);
            env.payload
        } else {
            serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("HTTP JSON parse failed for {}: {}", entry.path, e))
        };

        let validation_err = match entry.schema_kind.as_str() {
            "hello_req" => {
                let req: HelloRequest = serde_json::from_value(payload_val).unwrap();
                validate_hello_request(&req).err()
            }
            "hello_ok" => {
                let _: HelloOkPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "clock_ping_req" => {
                let _: ClockPingRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "clock_ping_ok" => {
                let _: ClockPingOkPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "session_start_req" => {
                let req: SessionStartRequest = serde_json::from_value(payload_val).unwrap();
                validate_session_start(&req, &ssrf).err()
            }
            "session_start_ok" => {
                let _: SessionStartOkPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "session_heartbeat" => {
                let _: SessionHeartbeatPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "session_stop_req" => {
                let _: SessionStopRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "session_released" => {
                let _: SessionReleasedPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "playback_load_req" => {
                let req: PlaybackLoadRequest = serde_json::from_value(payload_val).unwrap();
                validate_playback_load(&req, &ssrf).err()
            }
            "playback_ready_req" => {
                let _: PlaybackReadyRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "playback_ready_ok" => {
                let _: PlaybackReadyOkPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "playback_pause_req" => {
                let _: PlaybackPauseRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "playback_stall_req" => {
                let _: PlaybackStallRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "playback_video_timing" => {
                let _: PlaybackVideoTimingPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "playback_resync_required" => {
                let _: PlaybackResyncRequiredPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "room_set_volume_req" => {
                let _: RoomSetVolumeRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "room_set_eq_bypass_req" => {
                let _: RoomSetEqBypassRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "room_set_upmix_mode_req" => {
                let _: RoomSetUpmixModeRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "room_state_changed" => {
                let _: RoomStateChangedPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "room_profile_get_ok" => {
                let _: RoomProfileResponse = serde_json::from_value(payload_val).unwrap();
                None
            }
            "room_profile_updated" => {
                let _: RoomProfileUpdatedPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "calibration_chime_req" => {
                let req: CalibrationChimeRequest = serde_json::from_value(payload_val).unwrap();
                validate_calibration_chime(&req).err()
            }
            "calibration_center_snap_req" => {
                let _: CalibrationCenterSnapPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "calibration_lip_sync_chirp_req" => {
                let _: CalibrationLipSyncChirpPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "calibration_sweep_start_req" => {
                let _: CalibrationSweepStartRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "calibration_sweep_upload_ok" => {
                let _: CalibrationSweepUploadResponse = serde_json::from_value(payload_val).unwrap();
                None
            }
            "calibration_bundles_ok" => {
                let b: CalibrationBundleResponse = serde_json::from_value(payload_val).unwrap();
                validate_calibration_bundle_delay(b.dsp_group_delay_us).err()
            }
            "calibration_apply_req" => {
                let _: CalibrationApplyRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "calibration_revert_ok" => {
                let _: CalibrationRevertResponse = serde_json::from_value(payload_val).unwrap();
                None
            }
            "telemetry_session" => {
                let _: TelemetrySessionPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "status_idle" => {
                let _: AvrStatusResponse = serde_json::from_value(payload_val).unwrap();
                None
            }
            "speaker_degraded" => {
                let _: SpeakerDegradedPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "speaker_restored" => {
                let _: SpeakerRestoredPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "decoder_fallback" => {
                let _: DecoderFallbackPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "ma_state_changed" => {
                let _: MaStateChangedPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "pair_claim_req" => {
                let _: PairClaimRequest = serde_json::from_value(payload_val).unwrap();
                None
            }
            "pair_claim_ok" => {
                let _: PairClaimResponse = serde_json::from_value(payload_val).unwrap();
                None
            }
            "rpc_error" => {
                let _: RpcErrorPayload = serde_json::from_value(payload_val).unwrap();
                None
            }
            "http_error" => {
                let _: HttpErrorResponse = serde_json::from_value(payload_val).unwrap();
                None
            }
            other => panic!("Unhandled schema_kind '{}' in fixture {}", other, entry.path),
        };

        if entry.expect_valid {
            assert!(
                validation_err.is_none(),
                "Expected fixture {} to be valid, got {:?}",
                entry.path,
                validation_err
            );
        } else {
            let err = validation_err
                .unwrap_or_else(|| panic!("Expected invalid fixture {} to fail validation", entry.path));
            if let Some(expected_code) = entry.expected_error_code.as_deref() {
                assert_eq!(
                    err.code, expected_code,
                    "Fixture {} error code mismatch",
                    entry.path
                );
            }
        }
    }
}

#[test]
fn canonical_19_audio_codec_tokens_match_hello_ok_fixture() {
    let raw = std::fs::read_to_string(fixtures_root().join("valid/hello_ok.json")).unwrap();
    let env: WsEnvelope = serde_json::from_str(&raw).unwrap();
    let hello: HelloOkPayload = serde_json::from_value(env.payload).unwrap();
    let expected: BTreeSet<String> = hello.supported_audio_codecs.into_iter().collect();
    let actual: BTreeSet<String> = all_canonical_codec_tokens()
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(actual.len(), 19);
    assert_eq!(actual, expected);
}
