use spatialfin_avr::dsp::{RoomEqProfile, TheaterDspEngine, DSP_BLOCK_FRAMES};
use spatialfin_avr::ma_bridge::{MaZoneState, MusicAssistantHandoffAdapter};
use spatialfin_avr::sendspin::{
    DownstreamEndpoint, EndpointEvent, SendspinDownstreamBridge, ENDPOINT_DISCONNECT_TIMEOUT,
};
use spatialfin_avr::spatial::{LogicalAudioBlock, ROLE_FL, ROLE_SL};
use spatialfin_avr::storage::default_room_profile;
use std::time::{Duration, Instant};

#[test]
fn sendspin_bridge_isolates_dropped_surround_emits_degraded_restored_and_clears_stream() {
    let mut bridge = SendspinDownstreamBridge::new(8937);
    let t0 = Instant::now();
    bridge.register_endpoint(DownstreamEndpoint::new(
        "pi-front-dac",
        "Front DAC",
        "wired_front_multich",
        vec![
            ("FL".into(), 0),
            ("FR".into(), 1),
            ("FC".into(), 2),
            ("LFE1".into(), 3),
        ],
    ));
    bridge.register_endpoint(DownstreamEndpoint::new(
        "spk-surround-pair",
        "Surround Pair",
        "wifi_stereo",
        vec![("SL".into(), 0), ("SR".into(), 1)],
    ));
    assert!(bridge.critical_front_roles_online());

    // Keep front alive, let surround miss heartbeats past ENDPOINT_DISCONNECT_TIMEOUT (400 ms)
    let t1 = t0 + ENDPOINT_DISCONNECT_TIMEOUT + Duration::from_millis(50);
    bridge.record_heartbeat("pi-front-dac", 20, t1);
    let events = bridge.check_disconnects(t1);
    assert_eq!(events.len(), 2);
    assert!(events.iter().any(|e| matches!(e, EndpointEvent::Degraded { role, .. } if role == "SL")));
    assert!(bridge.critical_front_roles_online());

    // Fan-out isolates offline surround while still delivering 4-ch 24-bit interleaved PCM to front DAC
    let profile = default_room_profile("Test Room");
    let mut dsp = TheaterDspEngine::new(&profile, RoomEqProfile::default(), 0.9);
    dsp.mark_speaker_degraded("SL", true);
    let mut input = LogicalAudioBlock::silence(0, 48_000, DSP_BLOCK_FRAMES);
    for f in 0..DSP_BLOCK_FRAMES {
        input.channels[ROLE_FL][f] = 0.25;
        input.channels[ROLE_SL][f] = 0.5;
    }
    let processed = dsp.process_block(&input);
    let packets = bridge.fan_out_interleaved_s24le(&processed);
    assert!(packets.contains_key("pi-front-dac"));
    assert!(!packets.contains_key("spk-surround-pair"));
    assert_eq!(packets["pi-front-dac"].len(), DSP_BLOCK_FRAMES * 4 * 3);

    // stream/clear flushes online endpoint queues immediately
    assert_eq!(bridge.stream_clear_all(), 1);
    assert_eq!(bridge.endpoint("pi-front-dac").unwrap().stream_clear_count, 1);
    assert_eq!(bridge.endpoint("pi-front-dac").unwrap().queued_frames, 0);

    // Reconnecting surround restores cleanly
    let restored = bridge.record_heartbeat("spk-surround-pair", 55, t1 + Duration::from_millis(500));
    assert_eq!(restored.len(), 2);
    assert!(restored.iter().any(|e| matches!(e, EndpointEvent::Restored { role, .. } if role == "SL")));
}

#[test]
fn ma_virtual_zone_pauses_on_cinema_start_and_returns_idle_on_stop() {
    let mut ma = MusicAssistantHandoffAdapter::new("Living Room Theater");
    assert_eq!(ma.state, MaZoneState::Idle);
    ma.on_ma_stream_started();
    assert_eq!(ma.state, MaZoneState::PlayingMa);

    let was_playing = ma.on_cinema_session_start();
    assert!(was_playing);
    assert_eq!(ma.state, MaZoneState::PausedForCinema);
    assert_eq!(ma.controller_pause_count, 1);

    let faded = ma.process_inbound_stereo(&vec![0.5; 2000], 48_000).unwrap();
    assert!(faded.last().copied().unwrap().abs() < 0.2);

    ma.on_cinema_session_stop();
    assert_eq!(ma.state, MaZoneState::Idle);
}

#[tokio::test]
async fn ma_remote_api_handoff_pauses_matching_speaker_and_resumes_when_enabled() {
    use avr_protocol::ssrf::SsrfPolicy;
    use avr_protocol::RedactedSecret;
    use axum::{routing::post, Json, Router};
    use serde_json::{json, Value};
    use spatialfin_avr::ma_bridge::{
        pause_matching_ma_players, resume_ma_players, MusicAssistantClientConfig,
    };
    use std::sync::{Arc, Mutex};

    let commands_seen: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = commands_seen.clone();

    let app = Router::new().route(
        "/api",
        post(move |Json(req): Json<Value>| {
            let seen = seen_clone.clone();
            async move {
                let cmd = req
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let pid = req
                    .get("args")
                    .and_then(|a| a.get("player_id"))
                    .and_then(Value::as_str)
                    .map(String::from);
                seen.lock().unwrap().push((cmd.clone(), pid));
                if cmd == "players/all" {
                    Json(json!([
                        {
                            "player_id": "esp-big-bedroom-assistant",
                            "display_name": "Big bedroom assistant",
                            "state": "playing"
                        },
                        {
                            "player_id": "kitchen-speaker",
                            "display_name": "Kitchen Speaker",
                            "state": "playing"
                        },
                        {
                            "player_id": "office-speaker",
                            "display_name": "Big bedroom idle",
                            "state": "idle"
                        }
                    ]))
                } else {
                    Json(json!({ "ok": true }))
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cfg = MusicAssistantClientConfig {
        base_url: format!("http://{addr}"),
        token: Some(RedactedSecret::new("ma-test-token".to_string())),
        auto_resume: true,
    };
    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    let paused = pause_matching_ma_players(
        &cfg,
        &ssrf,
        &["Big bedroom assistant".to_string(), "Big Bedroom".to_string()],
    )
    .await
    .unwrap();
    assert_eq!(paused, vec!["esp-big-bedroom-assistant".to_string()]);

    let resumed = resume_ma_players(&cfg, &ssrf, &paused).await.unwrap();
    assert_eq!(resumed, 1);

    let log = commands_seen.lock().unwrap().clone();
    assert!(log
        .iter()
        .any(|(c, p)| c == "players/cmd/pause" && p.as_deref() == Some("esp-big-bedroom-assistant")));
    assert!(!log
        .iter()
        .any(|(c, p)| c == "players/cmd/pause" && p.as_deref() == Some("kitchen-speaker")));
    assert!(log
        .iter()
        .any(|(c, p)| c == "players/cmd/play" && p.as_deref() == Some("esp-big-bedroom-assistant")));

    task.abort();
}
