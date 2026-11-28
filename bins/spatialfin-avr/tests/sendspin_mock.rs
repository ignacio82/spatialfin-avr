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

    type CommandLog = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let commands_seen: CommandLog = Arc::new(Mutex::new(Vec::new()));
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

#[tokio::test]
async fn noise_wire_supports_json_pcm24_bin_pcm24_and_stateful_bin_flac_with_stream_clear_reset() {
    use avr_protocol::sendspin_wire::{
        write_client_id_intro, NoiseTcpTransport, NoiseWirePacket, SendspinNoiseKeys,
        SendspinWireFrame, BINARY_CODEC_FLAC_FRAME, BINARY_CODEC_PCM24LE,
    };
    use avr_protocol::BUS_SAMPLE_RATE_HZ;
    use spatialfin_avr::sendspin::{spawn_sendspin_tcp_server, SendspinLiveHub};
    use spatialfin_avr::storage::AvrStorage;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::RwLock;

    let tmp_dir = std::env::temp_dir().join(format!(
        "spatialfin_noise_codecs_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();
    let psk_json = storage
        .generate_endpoint_psk("peer-json", vec!["FL".into(), "FR".into()], "wired_front_multich", 5_000)
        .unwrap();
    let psk_bin = storage
        .generate_endpoint_psk("peer-bin", vec!["SL".into(), "SR".into()], "wifi_stereo", 5_000)
        .unwrap();
    let psk_flac = storage
        .generate_endpoint_psk(
            "peer-flac",
            vec![
                "FL".into(),
                "FR".into(),
                "FC".into(),
                "LFE1".into(),
                "SL".into(),
                "SR".into(),
                "TFL".into(),
                "TFR".into(),
            ],
            "wifi_tdm_8ch",
            5_000,
        )
        .unwrap();
    let persisted_keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hub = SendspinLiveHub::new();
    let server_task = spawn_sendspin_tcp_server(
        listener,
        persisted_keys,
        hub.clone(),
        Arc::new(|_, _, _| {}),
    );

    async fn connect_peer(
        addr: std::net::SocketAddr,
        cfg: &avr_protocol::sendspin_wire::SinkPskFileConfig,
        channels: u32,
        codec: &str,
    ) -> NoiseTcpTransport {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = stream.set_nodelay(true);
        write_client_id_intro(&mut stream, &cfg.client_id)
            .await
            .unwrap();
        let keys = SendspinNoiseKeys::from_base64(
            &cfg.client_noise_priv_b64,
            &cfg.server_noise_pub_b64,
            &cfg.psk_b64,
        )
        .unwrap();
        let mut t = NoiseTcpTransport::handshake_initiator(stream, &keys)
            .await
            .unwrap();
        t.send_frame(&SendspinWireFrame::Hello {
            client_id: cfg.client_id.clone(),
            channels,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            codec: codec.to_string(),
        })
        .await
        .unwrap();
        t
    }

    let mut t_json = connect_peer(addr, &psk_json, 2, "pcm24").await;
    let mut t_bin = connect_peer(addr, &psk_bin, 2, "bin_pcm24").await;
    let mut t_flac = connect_peer(addr, &psk_flac, 8, "bin_flac").await;

    // Wait briefly for all three Hellos to be processed by server tasks.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(hub.connected_peer_count(), 3);

    // Build 480-frame smooth 440 Hz 24-bit sine blocks (2-ch and 8-ch).
    let build_sine_s24le = |channels: usize, phase_offset: usize| -> Vec<u8> {
        let mut buf = Vec::with_capacity(480 * channels * 3);
        for f in 0..480 {
            let s = (2.0 * std::f64::consts::PI * 440.0 * (f + phase_offset) as f64
                / BUS_SAMPLE_RATE_HZ as f64)
                .sin();
            let v = (s * 4_000_000.0).round() as i32;
            for _ in 0..channels {
                buf.push((v & 0xFF) as u8);
                buf.push(((v >> 8) & 0xFF) as u8);
                buf.push(((v >> 16) & 0xFF) as u8);
            }
        }
        buf
    };

    let pcm2 = build_sine_s24le(2, 0);
    let pcm8 = build_sine_s24le(8, 0);
    let mut packets = HashMap::new();
    packets.insert("peer-json".to_string(), (2_u32, pcm2.clone()));
    packets.insert("peer-bin".to_string(), (2_u32, pcm2.clone()));
    packets.insert("peer-flac".to_string(), (8_u32, pcm8.clone()));
    hub.send_audio_chunks(10_000, 110_000, packets);

    // 1. Legacy JSON pcm24 peer receives JSON AudioChunk.
    match t_json.recv_packet().await.unwrap() {
        NoiseWirePacket::Json(SendspinWireFrame::AudioChunk {
            pts_us,
            play_at_avr_us,
            channels,
            pcm_s24le,
            ..
        }) => {
            assert_eq!(pts_us, 10_000);
            assert_eq!(play_at_avr_us, 110_000);
            assert_eq!(channels, 2);
            assert_eq!(pcm_s24le, pcm2);
        }
        other => panic!("Expected legacy JSON AudioChunk, got {other:?}"),
    }

    // 2. Binary PCM24 peer receives compact 0x02 packet directly.
    match t_bin.recv_packet().await.unwrap() {
        NoiseWirePacket::BinaryAudio {
            pts_us,
            play_at_avr_us,
            channels,
            codec_tag,
            payload,
        } => {
            assert_eq!(pts_us, 10_000);
            assert_eq!(play_at_avr_us, 110_000);
            assert_eq!(channels, 2);
            assert_eq!(codec_tag, BINARY_CODEC_PCM24LE);
            assert_eq!(payload, pcm2);
        }
        other => panic!("Expected binary PCM24 packet, got {other:?}"),
    }

    // 3. Binary FLAC peer receives 0x03 fLaC+STREAMINFO header once, then 0x02 FLAC frame.
    match t_flac.recv_packet().await.unwrap() {
        NoiseWirePacket::FlacStreamInfo { header } => {
            assert!(header.starts_with(b"fLaC"), "FLAC header must start with fLaC");
            assert_eq!(header.len(), 42, "fLaC + STREAMINFO block must be 42 bytes");
        }
        other => panic!("Expected FLAC STREAMINFO packet first, got {other:?}"),
    }
    match t_flac.recv_packet().await.unwrap() {
        NoiseWirePacket::BinaryAudio {
            pts_us,
            play_at_avr_us,
            channels,
            codec_tag,
            payload,
        } => {
            assert_eq!(pts_us, 10_000);
            assert_eq!(play_at_avr_us, 110_000);
            assert_eq!(channels, 8);
            assert_eq!(codec_tag, BINARY_CODEC_FLAC_FRAME);
            assert_eq!(&payload[0..2], &[0xFF, 0xF8], "FLAC fixed-block frame sync");
            assert!(
                payload.len() < pcm8.len(),
                "8-ch FLAC frame ({} B) must compress below raw 24-bit PCM ({} B)",
                payload.len(),
                pcm8.len()
            );
        }
        other => panic!("Expected binary FLAC frame packet, got {other:?}"),
    }

    // Second block on bin_flac must NOT re-emit STREAMINFO.
    let mut packets2 = HashMap::new();
    packets2.insert("peer-flac".to_string(), (8_u32, build_sine_s24le(8, 480)));
    hub.send_audio_chunks(20_000, 120_000, packets2);
    match t_flac.recv_packet().await.unwrap() {
        NoiseWirePacket::BinaryAudio {
            pts_us,
            codec_tag,
            ..
        } => {
            assert_eq!(pts_us, 20_000);
            assert_eq!(codec_tag, BINARY_CODEC_FLAC_FRAME);
        }
        other => panic!("Expected second FLAC frame without redundant STREAMINFO, got {other:?}"),
    }

    // StreamClear must reset stateful FLAC encoder so next block re-emits STREAMINFO.
    hub.broadcast_stream_clear();
    match t_flac.recv_packet().await.unwrap() {
        NoiseWirePacket::Json(SendspinWireFrame::StreamClear { seq }) => assert!(seq >= 1),
        other => panic!("Expected StreamClear JSON frame, got {other:?}"),
    }

    let mut packets3 = HashMap::new();
    packets3.insert("peer-flac".to_string(), (8_u32, build_sine_s24le(8, 960)));
    hub.send_audio_chunks(30_000, 130_000, packets3);
    assert!(matches!(
        t_flac.recv_packet().await.unwrap(),
        NoiseWirePacket::FlacStreamInfo { .. }
    ));
    assert!(matches!(
        t_flac.recv_packet().await.unwrap(),
        NoiseWirePacket::BinaryAudio {
            pts_us: 30_000,
            codec_tag: BINARY_CODEC_FLAC_FRAME,
            ..
        }
    ));

    server_task.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
