use avr_protocol::ssrf::SsrfPolicy;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use spatialfin_avr::sendspin::SendspinLiveHub;
use spatialfin_avr::sendspin_ws::{
    validate_ws_target_url, SendspinWsEndpointConfig, SendspinWsSessionManager,
};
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
            &[ep.clone()],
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

    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    mgr.disconnect_all().await;
}
