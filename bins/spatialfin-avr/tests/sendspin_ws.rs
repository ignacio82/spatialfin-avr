use avr_protocol::ssrf::SsrfPolicy;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use spatialfin_avr::sendspin::SendspinLiveHub;
use spatialfin_avr::sendspin_ws::{
    probe_ws_speaker_chime, validate_ws_target_url, SendspinWsEndpointConfig,
    SendspinWsSessionManager,
};
use spatialfin_avr::storage::{infer_layout_from_speakers, AvrStorage};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn sendspin_ws_handshakes_syncs_clock_streams_binary_0x04_clears_and_ends_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_hello_seen = Arc::new(Mutex::new(None::<Value>));
    let stream_start_seen = Arc::new(Mutex::new(None::<Value>));
    let binary_timestamps = Arc::new(Mutex::new(Vec::<(i64, usize)>::new()));
    let clear_seen = Arc::new(Mutex::new(false));
    let end_seen = Arc::new(Mutex::new(false));
    let pong_received = Arc::new(Mutex::new(false));

    let sh_c = server_hello_seen.clone();
    let ss_c = stream_start_seen.clone();
    let bt_c = binary_timestamps.clone();
    let cl_c = clear_seen.clone();
    let en_c = end_seen.clone();
    let pg_c = pong_received.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();

        // Speaker sends `client/hello` advertising 2-ch PCM 48kHz 16-bit (testing 1->2 dup!)
        let hello = json!({
            "type": "client/hello",
            "payload": {
                "client_id": "home-assistant-voice-091085",
                "name": "Big bedroom assistant",
                "version": 1,
                "supported_roles": ["player@v1"],
                "player@v1_support": {
                    "supported_formats": [
                        { "codec": "pcm", "channels": 2, "sample_rate": 48000, "bit_depth": 16 }
                    ],
                    "buffer_capacity": 65536,
                    "supported_commands": ["volume", "mute"]
                }
            }
        });
        ws.send(Message::Text(hello.to_string().into())).await.unwrap();

        // Wait for server/hello
        let msg = ws.next().await.unwrap().unwrap();
        if let Message::Text(t) = msg {
            *sh_c.lock().unwrap() = Some(serde_json::from_str(&t).unwrap());
        }

        // Speaker sends client/time
        let t_req = json!({
            "type": "client/time",
            "payload": { "client_transmitted": 123_456 }
        });
        ws.send(Message::Text(t_req.to_string().into())).await.unwrap();

        while let Some(Ok(frame)) = ws.next().await {
            match frame {
                Message::Text(t) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    match v["type"].as_str().unwrap_or("") {
                        "server/time" => {
                            assert_eq!(v["payload"]["client_transmitted"], 123_456);
                            *pg_c.lock().unwrap() = true;
                        }
                        "stream/start" => *ss_c.lock().unwrap() = Some(v),
                        "stream/clear" => *cl_c.lock().unwrap() = true,
                        "stream/end" => *en_c.lock().unwrap() = true,
                        _ => {}
                    }
                }
                Message::Binary(b) => {
                    assert_eq!(b[0], 0x04_u8);
                    let mut ts_bytes = [0u8; 8];
                    ts_bytes.copy_from_slice(&b[1..9]);
                    let ts = i64::from_be_bytes(ts_bytes);
                    bt_c.lock().unwrap().push((ts, b.len() - 9));
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    // Public IPs must be rejected by SSRF guard
    assert!(validate_ws_target_url("ws://8.8.8.8:8928/sendspin", &ssrf).await.is_err());

    let hub = SendspinLiveHub::new();
    let mgr = SendspinWsSessionManager::new();
    let ep = SendspinWsEndpointConfig {
        client_id: "home-assistant-voice-091085".to_string(),
        name: "Big bedroom assistant".to_string(),
        ws_url: format!("ws://{}/sendspin", addr),
        roles: vec!["MONO".to_string()],
        fixed_hw_delay_us: 15_000,
    };

    let connected = mgr
        .connect_all(
            std::slice::from_ref(&ep),
            "avr-test-id",
            "Living Room Theater",
            &ssrf,
            &hub,
            Arc::new(|_, _, _| {}),
        )
        .await;
    assert_eq!(connected, vec!["home-assistant-voice-091085"]);
    assert_eq!(hub.connected_peer_count(), 1);

    // Push a 480-frame mono s24le block (value 0x400000 -> ~0.5)
    let mut mono_s24 = Vec::with_capacity(480 * 3);
    for _ in 0..480 {
        mono_s24.extend_from_slice(&[0x00, 0x00, 0x40]);
    }
    let mut map = std::collections::HashMap::new();
    map.insert("home-assistant-voice-091085".to_string(), (1_u32, mono_s24));
    hub.send_audio_chunks(0, 999_000, map);

    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    hub.broadcast_stream_clear();
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    mgr.disconnect_all().await;
    let _ = server_task.await;

    let sh = server_hello_seen.lock().unwrap().clone().unwrap();
    assert_eq!(sh["type"], "server/hello");
    assert_eq!(sh["payload"]["connection_reason"], "playback");

    let ss = stream_start_seen.lock().unwrap().clone().unwrap();
    assert_eq!(ss["payload"]["player"]["codec"], "pcm");
    assert_eq!(ss["payload"]["player"]["channels"], 2);
    assert_eq!(ss["payload"]["player"]["bit_depth"], 16);

    assert!(*pong_received.lock().unwrap());
    let bins = binary_timestamps.lock().unwrap().clone();
    assert_eq!(bins.len(), 1);
    assert_eq!(bins[0], (999_000, 480 * 2 * 2)); // 480 frames * 2 ch * 2 bytes (s16le)
    assert!(*clear_seen.lock().unwrap());
    assert!(*end_seen.lock().unwrap());
}

#[tokio::test]
#[ignore = "Requires live Sendspin WS speaker (TEST_SENDSPIN_WS_URL)"]
async fn live_sendspin_ws_handshake_probe() {
    let url = std::env::var("TEST_SENDSPIN_WS_URL")
        .expect("Set TEST_SENDSPIN_WS_URL=ws://<speaker-ip>:8928/sendspin to run live probe");
    let ssrf = SsrfPolicy::default();
    let hub = SendspinLiveHub::new();
    let mgr = SendspinWsSessionManager::new();
    let ep = SendspinWsEndpointConfig {
        client_id: "live-probe-speaker".to_string(),
        name: "Live Probe Speaker".to_string(),
        ws_url: url,
        roles: vec!["MONO".to_string()],
        fixed_hw_delay_us: 15_000,
    };

    let connected = mgr
        .connect_all(
            &[ep],
            "avr-live-probe",
            "Living Room Theater",
            &ssrf,
            &hub,
            Arc::new(|_, _, _| {}),
        )
        .await;
    assert_eq!(connected, vec!["live-probe-speaker"]);

    // Stream 100 ms of quiet test audio then flush via stream/clear to verify live playback + clear.
    for b in 0..10_u64 {
        let mut mono_s24 = Vec::with_capacity(480 * 3);
        for f in 0..480 {
            let s = (2.0 * std::f64::consts::PI * 440.0 * (f as f64) / 48_000.0).sin();
            let v = (s * 400_000.0).round() as i32;
            mono_s24.push((v & 0xFF) as u8);
            mono_s24.push(((v >> 8) & 0xFF) as u8);
            mono_s24.push(((v >> 16) & 0xFF) as u8);
        }
        let mut map = std::collections::HashMap::new();
        map.insert("live-probe-speaker".to_string(), (1_u32, mono_s24));
        hub.send_audio_chunks((b as i64) * 10_000, avr_protocol::clock_boottime_us() + 120_000, map);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    hub.broadcast_stream_clear();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    mgr.disconnect_all().await;
}

#[tokio::test]
async fn multi_speaker_stereo_pair_streams_independent_fl_fr_and_probe_chime_and_storage_layouts() {
    async fn spawn_mock_speaker(
        client_id: &'static str,
        name: &'static str,
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<(i64, Vec<u8>)>>>,
        Arc<Mutex<bool>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let frames = Arc::new(Mutex::new(Vec::<(i64, Vec<u8>)>::new()));
        let ended = Arc::new(Mutex::new(false));
        let frames_c = frames.clone();
        let ended_c = ended.clone();

        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let hello = json!({
                "type": "client/hello",
                "payload": {
                    "client_id": client_id,
                    "name": name,
                    "version": 1,
                    "supported_roles": ["player@v1"],
                    "player@v1_support": {
                        "supported_formats": [
                            { "codec": "pcm", "channels": 1, "sample_rate": 48000, "bit_depth": 16 }
                        ]
                    }
                }
            });
            ws.send(Message::Text(hello.to_string().into())).await.unwrap();
            let _ = ws.next().await; // server/hello
            let t_req = json!({
                "type": "client/time",
                "payload": { "client_transmitted": 42_000 }
            });
            ws.send(Message::Text(t_req.to_string().into())).await.unwrap();

            while let Some(Ok(frame)) = ws.next().await {
                match frame {
                    Message::Text(t) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            if v["type"].as_str() == Some("stream/end") {
                                *ended_c.lock().unwrap() = true;
                            }
                        }
                    }
                    Message::Binary(b) if b.len() > 9 && b[0] == 0x04 => {
                        let mut ts_bytes = [0u8; 8];
                        ts_bytes.copy_from_slice(&b[1..9]);
                        let ts = i64::from_be_bytes(ts_bytes);
                        frames_c.lock().unwrap().push((ts, b[9..].to_vec()));
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        (addr, frames, ended, task)
    }

    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    // 1. Connect TWO independent Sendspin WS speakers simultaneously (FL + FR stereo 2.0)
    let (addr_l, frames_l, ended_l, task_l) = spawn_mock_speaker("spk-left", "Left Speaker").await;
    let (addr_r, frames_r, ended_r, task_r) = spawn_mock_speaker("spk-right", "Right Speaker").await;

    let hub = SendspinLiveHub::new();
    let mgr = SendspinWsSessionManager::new();
    let ep_l = SendspinWsEndpointConfig {
        client_id: "spk-left".to_string(),
        name: "Left Speaker".to_string(),
        ws_url: format!("ws://{addr_l}/sendspin"),
        roles: vec!["FL".to_string()],
        fixed_hw_delay_us: 15_000,
    };
    let ep_r = SendspinWsEndpointConfig {
        client_id: "spk-right".to_string(),
        name: "Right Speaker".to_string(),
        ws_url: format!("ws://{addr_r}/sendspin"),
        roles: vec!["FR".to_string()],
        fixed_hw_delay_us: 15_000,
    };

    let connected = mgr
        .connect_all(
            &[ep_l.clone(), ep_r.clone()],
            "avr-stereo-test",
            "Stereo Room",
            &ssrf,
            &hub,
            Arc::new(|_, _, _| {}),
        )
        .await;
    assert_eq!(connected.len(), 2);
    assert_eq!(hub.connected_peer_count(), 2);

    // Send distinct PCM payloads to FL (+0.5) and FR (-0.25) at the exact same play_at_avr_us
    let mut pcm_l = Vec::with_capacity(480 * 3);
    let mut pcm_r = Vec::with_capacity(480 * 3);
    for _ in 0..480 {
        pcm_l.extend_from_slice(&[0x00, 0x00, 0x40]); // +0.5
        pcm_r.extend_from_slice(&[0x00, 0x00, 0xE0]); // -0.25
    }
    let mut map = std::collections::HashMap::new();
    map.insert("spk-left".to_string(), (1_u32, pcm_l));
    map.insert("spk-right".to_string(), (1_u32, pcm_r));
    hub.send_audio_chunks(0, 777_777, map);

    tokio::time::sleep(std::time::Duration::from_millis(90)).await;
    mgr.disconnect_all().await;
    let _ = task_l.await;
    let _ = task_r.await;

    let fl_rec = frames_l.lock().unwrap().clone();
    let fr_rec = frames_r.lock().unwrap().clone();
    assert_eq!(fl_rec.len(), 1);
    assert_eq!(fr_rec.len(), 1);
    assert_eq!(fl_rec[0].0, 777_777);
    assert_eq!(fr_rec[0].0, 777_777);
    assert_ne!(fl_rec[0].1, fr_rec[0].1, "FL and FR must carry independent audio payloads");
    assert!(*ended_l.lock().unwrap());
    assert!(*ended_r.lock().unwrap());

    // 2. Verify unpaired probe chime streams real binary frames and closes cleanly
    let (addr_p, frames_p, ended_p, task_p) = spawn_mock_speaker("spk-probe", "Probe Speaker").await;
    probe_ws_speaker_chime(
        &format!("ws://{addr_p}/sendspin"),
        Some("spk-probe"),
        "avr-probe-test",
        "Stereo Room",
        "chime",
        -24.0,
        220,
        &ssrf,
    )
    .await
    .expect("probe chime must succeed");
    let _ = task_p.await;
    assert!(
        frames_p.lock().unwrap().len() >= 20,
        "Expected >= 20 chime blocks (220 ms / 10 ms)"
    );
    assert!(*ended_p.lock().unwrap());

    // 3. Verify storage multi-speaker pairing + layout inference + unpair
    let tmp_dir = std::env::temp_dir().join(format!("spatialfin_m3_{}", uuid::Uuid::new_v4().simple()));
    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();
    let (s1, _) = storage.upsert_ws_endpoint("Test Room", ep_l).unwrap();
    assert_eq!(s1.room_profile.layout, "1.0");
    let (s2, _) = storage.upsert_ws_endpoint("Test Room", ep_r).unwrap();
    assert_eq!(s2.room_profile.layout, "2.0");
    assert_eq!(s2.room_profile.speakers.len(), 2);

    let ep_sub = SendspinWsEndpointConfig {
        client_id: "spk-sub".to_string(),
        name: "Subwoofer".to_string(),
        ws_url: "ws://192.168.1.250:8928/sendspin".to_string(),
        roles: vec!["LFE1".to_string()],
        fixed_hw_delay_us: 20_000,
    };
    let (s3, _) = storage.upsert_ws_endpoint("Test Room", ep_sub).unwrap();
    assert_eq!(s3.room_profile.layout, "2.1");
    assert_eq!(infer_layout_from_speakers(&s3.room_profile.speakers), "2.1");

    let (removed, s4, _) = storage.remove_speaker_endpoint("Test Room", "spk-sub").unwrap();
    assert!(removed);
    assert_eq!(s4.room_profile.layout, "2.0");
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
