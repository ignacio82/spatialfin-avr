use avr_protocol::auth::AuthManager;
use avr_protocol::http::{build_router, validate_cors_origins, ControlPlaneState};
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{
    CreateRoomRequest, PairClaimResponse, PairPinResponse, RoomSummary,
    TelemetryVisualizerPayload, WsEnvelope, WsTicketResponse, MAX_VISUALIZER_OBSERVERS,
};
use futures_util::{SinkExt, StreamExt};
use spatialfin_avr::config::AvrConfig;
use spatialfin_avr::multi_room::MultiRoomAvrBackend;
use spatialfin_avr::spatial::VisualizerObjectSlot;
use spatialfin_avr::storage::AvrStorage;
use spatialfin_avr::tls::{install_crypto_provider, prepare_self_signed, prepare_tls, TlsMode};
use spatialfin_avr::visualizer::{linear_to_dbfs_clamped, VisualizerSpeakerSlot};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "spatialfin-avr-tls-test-{}-{}",
        name,
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn cors_origin_validation_fails_closed_on_wildcards_and_paths() {
    assert!(validate_cors_origins("").unwrap().is_empty());
    assert_eq!(
        validate_cors_origins("https://spatialfin.martinez.fyi, http://localhost:5173").unwrap(),
        vec![
            "https://spatialfin.martinez.fyi".to_string(),
            "http://localhost:5173".to_string()
        ]
    );
    assert!(validate_cors_origins("*").is_err());
    assert!(validate_cors_origins("https://*.martinez.fyi").is_err());
    assert!(validate_cors_origins("https://spatialfin.martinez.fyi/web").is_err());
    assert!(validate_cors_origins("ftp://example.com").is_err());
}

#[tokio::test]
async fn self_signed_tls_persists_keypair_reuses_spki_on_san_change_and_enforces_pem_pair() {
    install_crypto_provider();
    let dir = temp_dir("selfsigned");

    // 1. Half-configured PEM must fail fast.
    let half_cfg = AvrConfig {
        port: 1984,
        sendspin_port: 8937,
        data_dir: dir.clone(),
        room_name: "Test".into(),
        static_token: None,
        allowed_jellyfin_origins: String::new(),
        allow_loopback_jellyfin: true,
        advertised_host: "192.168.1.50".into(),
        use_tls: true,
        tls_cert: Some(dir.join("cert.pem")),
        tls_key: None,
        tls_port: None,
        disable_http: true,
        cors_origins: String::new(),
        sendspin_ws_targets: vec![],
        music_assistant: None,
        disable_eac3_joc: false,
        cec_device: None,
        disable_bitstream_edits: String::new(),
    };
    assert!(prepare_tls(&half_cfg).await.is_err());

    // 2. First self-signed generation creates 0600 key.pem + SPKI + 8-char SAS.
    let first = prepare_self_signed(&dir, "192.168.1.50").await.unwrap();
    let (spki_1, sas_1, cert_path, key_path) = match &first.mode {
        TlsMode::SelfSigned {
            cert_path,
            key_path,
            spki_sha256,
            sas,
        } => (
            spki_sha256.clone(),
            sas.clone(),
            cert_path.clone(),
            key_path.clone(),
        ),
        other => panic!("Expected SelfSigned mode, got {:?}", other),
    };
    assert_eq!(sas_1.len(), 8);
    assert!(!spki_1.is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 3. Changing advertised_host re-signs cert with new SAN while preserving key.pem & SPKI!
    let second = prepare_self_signed(&dir, "192.168.1.99").await.unwrap();
    assert_eq!(second.self_signed_spki(), Some(spki_1.as_str()));
    assert_eq!(second.self_signed_sas(), Some(sas_1.as_str()));

    // 4. User PEM mode loads the generated PEM pair and reloads cleanly.
    let mut pem_cfg = half_cfg;
    pem_cfg.tls_cert = Some(cert_path.clone());
    pem_cfg.tls_key = Some(key_path.clone());
    let loaded_pem = prepare_tls(&pem_cfg).await.unwrap();
    assert!(loaded_pem.self_signed_spki().is_none());
    loaded_pem
        .rustls_config
        .reload_from_pem_file(&cert_path, &key_path)
        .await
        .unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn https_pna_cors_ws_ticket_and_cswsh_origin_enforcement() {
    install_crypto_provider();
    let dir = temp_dir("https-pna-ws");
    let prepared = prepare_self_signed(&dir, "127.0.0.1").await.unwrap();
    let spki = prepared.self_signed_spki().unwrap().to_string();
    let sas = prepared.self_signed_sas().unwrap().to_string();
    let ca_pem = prepared.local_ca_pem.clone();

    let storage = AvrStorage::open(dir.clone()).unwrap();
    let persisted = storage.load_or_init_state("Theater").unwrap();
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));
    let auth = AuthManager::new(persisted.server_id.clone(), None, persisted.clients.clone()).unwrap();
    let backend = MultiRoomAvrBackend::new(
        storage,
        persisted,
        keys,
        SsrfPolicy::default(),
        8937,
        &[],
    )
    .unwrap();
    let ws_tx = backend.default_ws_tx().await;
    let cors_origins =
        validate_cors_origins("https://spatialfin.martinez.fyi").unwrap();

    let probe_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let https_port = probe_listener.local_addr().unwrap().port();
    drop(probe_listener);

    let state = Arc::new(ControlPlaneState {
        started_at: Instant::now(),
        advertised_host: "127.0.0.1".to_string(),
        advertised_port: https_port,
        use_tls: true,
        tls_spki_sha256: Some(spki.clone()),
        cors_origins: cors_origins.clone(),
        temp_dir: dir.join("tmp"),
        local_admin_secret: Some("adm-tls-test".to_string()),
        ssrf_policy: SsrfPolicy::default(),
        auth: Mutex::new(auth),
        backend: backend.clone(),
        ws_events_tx: ws_tx.clone(),
        ws_observer_count: AtomicUsize::new(0),
        ws_visualizer_observer_count: AtomicUsize::new(0),
    });
    let app = build_router(state.clone());

    // Spawn HTTPS listener
    let handle = axum_server::Handle::new();
    let handle_clone = handle.clone();
    let tls_addr: SocketAddr = format!("127.0.0.1:{}", https_port).parse().unwrap();
    let rustls_cfg = prepared.rustls_config.clone();
    let https_app = app.clone();
    let https_task = tokio::spawn(async move {
        let _ = axum_server::bind_rustls(tls_addr, rustls_cfg)
            .handle(handle_clone)
            .serve(https_app.into_make_service_with_connect_info::<SocketAddr>())
            .await;
    });

    // Also spawn a plain HTTP test listener for WS ticket + CSWSH upgrade verification
    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let http_app = app;
    let http_task = tokio::spawn(async move {
        let _ = axum::serve(
            http_listener,
            http_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    tokio::time::sleep(Duration::from_millis(120)).await;

    // 1. HTTPS /health trusting local PEM cert (matches CLI healthcheck behavior)
    let https_client = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(&ca_pem).unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let health = https_client
        .get(format!("https://127.0.0.1:{}/health", https_port))
        .send()
        .await
        .unwrap();
    assert!(health.status().is_success());

    // 2. Pair PIN over HTTPS embeds &spki= in qr_uri and returns tls_spki_sha256 + tls_sas
    let pin_resp: PairPinResponse = https_client
        .post(format!("https://127.0.0.1:{}/api/v1/pair/pin", https_port))
        .header("X-Avr-Local-Admin", "adm-tls-test")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pin_resp.tls_spki_sha256.as_deref(), Some(spki.as_str()));
    assert_eq!(pin_resp.tls_sas.as_deref(), Some(sas.as_str()));
    assert!(pin_resp.qr_uri.contains(&format!("&spki={}", spki)));

    // Claim PIN to get a Bearer token
    let claim: PairClaimResponse = https_client
        .post(format!("https://127.0.0.1:{}/api/v1/pair/claim", https_port))
        .json(&serde_json::json!({
            "pin": pin_resp.pin,
            "client_id": "webxr-client-1",
            "client_name": "WebXR Browser"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 3. Strict CORS + Chrome PNA preflight for allowed origin vs disallowed origin
    let pna_ok = https_client
        .request(
            reqwest::Method::OPTIONS,
            format!("https://127.0.0.1:{}/api/v1/info", https_port),
        )
        .header("Origin", "https://spatialfin.martinez.fyi")
        .header("Access-Control-Request-Method", "GET")
        .header("Access-Control-Request-Private-Network", "true")
        .send()
        .await
        .unwrap();
    assert_eq!(
        pna_ok
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://spatialfin.martinez.fyi")
    );
    assert_eq!(
        pna_ok
            .headers()
            .get("access-control-allow-private-network")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );

    let pna_denied = https_client
        .request(
            reqwest::Method::OPTIONS,
            format!("https://127.0.0.1:{}/api/v1/info", https_port),
        )
        .header("Origin", "https://evil.example")
        .header("Access-Control-Request-Method", "GET")
        .header("Access-Control-Request-Private-Network", "true")
        .send()
        .await
        .unwrap();
    assert!(pna_denied
        .headers()
        .get("access-control-allow-private-network")
        .is_none());
    assert!(pna_denied
        .headers()
        .get("access-control-allow-origin")
        .is_none());

    // 4. POST /api/v1/ws/ticket mints single-use ticket
    let ticket_resp: WsTicketResponse = https_client
        .post(format!("https://127.0.0.1:{}/api/v1/ws/ticket", https_port))
        .header("Authorization", format!("Bearer {}", claim.avr_token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ticket_resp.expires_in_s, 15);
    assert!(ticket_resp.ticket.starts_with("savr_wst_"));

    // 5. Disallowed Origin is rejected by CSWSH guard (HTTP 403)
    let mut bad_ws_req = format!("ws://{}/ws/v1/control", http_addr)
        .into_client_request()
        .unwrap();
    bad_ws_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://evil.example"));
    bad_ws_req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("spatialfin-avr.v1, ticket.{}", ticket_resp.ticket))
            .unwrap(),
    );
    let bad_err = tokio_tungstenite::connect_async(bad_ws_req)
        .await
        .expect_err("CSWSH disallowed origin must fail");
    assert!(
        bad_err.to_string().contains("403"),
        "expected 403, got: {}",
        bad_err
    );

    // 6. Allowed Origin + valid ticket succeeds and negotiates spatialfin-avr.v1
    let mut ok_ws_req = format!("ws://{}/ws/v1/control", http_addr)
        .into_client_request()
        .unwrap();
    ok_ws_req.headers_mut().insert(
        "Origin",
        HeaderValue::from_static("https://spatialfin.martinez.fyi"),
    );
    ok_ws_req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("spatialfin-avr.v1, ticket.{}", ticket_resp.ticket))
            .unwrap(),
    );
    let (mut ws_stream, upgrade_resp) = tokio_tungstenite::connect_async(ok_ws_req)
        .await
        .expect("Valid ticket + allowed origin must upgrade");
    assert_eq!(
        upgrade_resp
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some("spatialfin-avr.v1")
    );
    let _ = ws_stream.close(None).await;
    let _ = ws_stream.next().await;

    // 7. Reusing the exact same single-use ticket fails with 401
    let mut replay_req = format!("ws://{}/ws/v1/control", http_addr)
        .into_client_request()
        .unwrap();
    replay_req.headers_mut().insert(
        "Origin",
        HeaderValue::from_static("https://spatialfin.martinez.fyi"),
    );
    replay_req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("spatialfin-avr.v1, ticket.{}", ticket_resp.ticket))
            .unwrap(),
    );
    let replay_err = tokio_tungstenite::connect_async(replay_req)
        .await
        .expect_err("Reused WS ticket must be rejected");
    assert!(
        replay_err.to_string().contains("401"),
        "expected 401, got: {}",
        replay_err
    );

    handle.shutdown();
    http_task.abort();
    let _ = https_task.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn visualizer_ws_read_only_quota_room_delete_and_per_host_csp() {
    let dir = temp_dir("visualizer-ws");
    let storage = AvrStorage::open(dir.clone()).unwrap();
    let persisted = storage.load_or_init_state("Living Room").unwrap();
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));
    let auth = AuthManager::new(persisted.server_id.clone(), None, persisted.clients.clone()).unwrap();
    let backend = MultiRoomAvrBackend::new(
        storage,
        persisted,
        keys,
        SsrfPolicy::default(),
        8937,
        &[],
    )
    .unwrap();
    let ws_tx = backend.default_ws_tx().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(ControlPlaneState {
        started_at: Instant::now(),
        advertised_host: "127.0.0.1".to_string(),
        advertised_port: addr.port(),
        use_tls: false,
        tls_spki_sha256: None,
        cors_origins: vec![],
        temp_dir: dir.join("tmp"),
        local_admin_secret: Some("adm-vis-test".to_string()),
        ssrf_policy: SsrfPolicy::default(),
        auth: Mutex::new(auth),
        backend: backend.clone(),
        ws_events_tx: ws_tx,
        ws_observer_count: AtomicUsize::new(0),
        ws_visualizer_observer_count: AtomicUsize::new(0),
    });

    let router = build_router(state.clone());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let client = reqwest::Client::new();

    // 1. Verify per-host CSP header on GET /
    let root_resp = client
        .get(format!("http://{}/", addr))
        .header("Host", "avr.local:1984")
        .send()
        .await
        .unwrap();
    assert_eq!(root_resp.status(), reqwest::StatusCode::OK);
    let csp = root_resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        csp.contains("connect-src 'self' ws://avr.local:1984 wss://avr.local:1984"),
        "expected per-host connect-src, got: {}",
        csp
    );

    // Pair a client to obtain Bearer token
    let pin_resp: PairPinResponse = client
        .post(format!("http://{}/api/v1/pair/pin", addr))
        .header("X-Avr-Local-Admin", "adm-vis-test")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let claim: PairClaimResponse = client
        .post(format!("http://{}/api/v1/pair/claim", addr))
        .json(&serde_json::json!({
            "pin": pin_resp.pin,
            "client_id": "vis-test-client",
            "client_name": "Visualizer Test"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = claim.avr_token;

    // Create a second room so we can delete it later to test Close(1001)
    let created: RoomSummary = client
        .post(format!("http://{}/api/v1/rooms", addr))
        .header("Authorization", format!("Bearer {}", token))
        .json(&CreateRoomRequest {
            room_name: "Visualizer Room".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let vis_room_id = created.room_id.clone();

    // Helper to mint a WS ticket
    let mint_ticket = |client: reqwest::Client, token: String| async move {
        let resp: WsTicketResponse = client
            .post(format!("http://{}/api/v1/ws/ticket", addr))
            .header("Authorization", format!("Bearer {}", token))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        resp.ticket
    };

    // 2. Connect a visualizer observer on the created room
    let ticket = mint_ticket(client.clone(), token.clone()).await;
    let mut ws_req = format!(
        "ws://{}/ws/v1/control?room_id={}&visualizer=true",
        addr, vis_room_id
    )
    .into_client_request()
    .unwrap();
    ws_req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("spatialfin-avr.v1, ticket.{}", ticket)).unwrap(),
    );
    let (mut vis_ws, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("visualizer ws must connect");

    // 3. Verify read-only observer enforcement rejects inbound RPC text frames
    let rpc_msg = serde_json::json!({
        "v": 1,
        "type": "room.set_controls",
        "id": "mut-1",
        "payload": { "muted": true }
    })
    .to_string();
    vis_ws.send(Message::Text(rpc_msg.into())).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(2), vis_ws.next())
        .await
        .expect("timed out waiting for forbidden_observer_mode")
        .unwrap()
        .unwrap();
    let reply_text = reply.into_text().unwrap();
    let env: WsEnvelope = serde_json::from_str(&reply_text).unwrap();
    assert_eq!(env.msg_type, "rpc.error");
    assert_eq!(env.id.as_deref(), Some("mut-1"));
    assert_eq!(
        env.payload.get("code").and_then(|v| v.as_str()),
        Some("forbidden_observer_mode")
    );

    // 4. Publish a live VisualizerFrame (including -96.0 silence floor and pre-limiter clip)
    //    and verify the observer receives telemetry.visualizer
    let room_backend = backend.get_room(Some(&vis_room_id)).await.unwrap();
    let vis_handle = room_backend.visualizer_handle();
    vis_handle.prepare_session(
        "sess-vis-1".to_string(),
        7,
        vec!["FL".to_string(), "FR".to_string()],
    );
    let mut objs = [VisualizerObjectSlot::default(); 16];
    objs[0] = VisualizerObjectSlot {
        id: 3,
        active: 1,
        x: 0.25,
        y: 0.75,
        z: -0.5,
        gain_db: -6.0,
    };
    let mut spks = [VisualizerSpeakerSlot::default(); 16];
    spks[0] = VisualizerSpeakerSlot {
        rms_dbfs: linear_to_dbfs_clamped(0.0),
        peak_dbfs: linear_to_dbfs_clamped(0.0),
        clipped: false,
    };
    spks[1] = VisualizerSpeakerSlot {
        rms_dbfs: -3.0,
        peak_dbfs: -1.2,
        clipped: true,
    };
    vis_handle.publish_rt("truehd_vbap", &objs, 1, &spks, 2);

    let vis_msg = tokio::time::timeout(Duration::from_secs(2), vis_ws.next())
        .await
        .expect("timed out waiting for telemetry.visualizer")
        .unwrap()
        .unwrap();
    let vis_env: WsEnvelope = serde_json::from_str(&vis_msg.into_text().unwrap()).unwrap();
    assert_eq!(vis_env.msg_type, "telemetry.visualizer");
    assert_eq!(vis_env.session_id.as_deref(), Some("sess-vis-1"));
    let payload: TelemetryVisualizerPayload = serde_json::from_value(vis_env.payload).unwrap();
    assert_eq!(payload.renderer_mode, "truehd_vbap");
    assert_eq!(payload.room_profile_version, 7);
    assert_eq!(payload.objects.len(), 1);
    assert_eq!(payload.objects[0].id, 3);
    assert_eq!(payload.speakers.len(), 2);
    assert_eq!(payload.speakers[0].role, "FL");
    assert_eq!(payload.speakers[0].rms_dbfs, -96.0);
    assert!(!payload.speakers[0].clipped);
    assert_eq!(payload.speakers[1].role, "FR");
    assert!(payload.speakers[1].clipped);

    // 5. Fill remaining 7 visualizer slots (8 total) -> 9th visualizer returns 503,
    //    while a normal control WS still succeeds!
    let mut extra_vis = Vec::new();
    for _ in 1..MAX_VISUALIZER_OBSERVERS {
        let t = mint_ticket(client.clone(), token.clone()).await;
        let mut req = format!("ws://{}/ws/v1/control?visualizer=true", addr)
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_str(&format!("spatialfin-avr.v1, ticket.{}", t)).unwrap(),
        );
        let (ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .expect("slot within MAX_VISUALIZER_OBSERVERS must connect");
        extra_vis.push(ws);
    }

    let overflow_ticket = mint_ticket(client.clone(), token.clone()).await;
    let mut overflow_req = format!("ws://{}/ws/v1/control?visualizer=true", addr)
        .into_client_request()
        .unwrap();
    overflow_req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("spatialfin-avr.v1, ticket.{}", overflow_ticket)).unwrap(),
    );
    let overflow_err = tokio_tungstenite::connect_async(overflow_req)
        .await
        .expect_err("9th visualizer observer must be rejected with 503");
    assert!(
        overflow_err.to_string().contains("503"),
        "expected 503, got: {}",
        overflow_err
    );

    // Normal control WS must NOT be blocked by full visualizer quota
    let ctrl_ticket = mint_ticket(client.clone(), token.clone()).await;
    let mut ctrl_req = format!("ws://{}/ws/v1/control", addr)
        .into_client_request()
        .unwrap();
    ctrl_req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("spatialfin-avr.v1, ticket.{}", ctrl_ticket)).unwrap(),
    );
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(ctrl_req)
        .await
        .expect("control WS must succeed even when visualizer slots are full");
    let _ = ctrl_ws.close(None).await;
    let _ = ctrl_ws.next().await;

    // 6. Deleting vis_room_id must close vis_ws with CloseFrame(1001)
    let del_resp = client
        .delete(format!("http://{}/api/v1/rooms/{}", addr, vis_room_id))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);

    let mut saw_1001 = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), vis_ws.next()).await {
            Ok(Some(Ok(Message::Close(Some(cf))))) => {
                if u16::from(cf.code) == 1001 {
                    saw_1001 = true;
                    break;
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }
    assert!(saw_1001, "expected CloseFrame(1001) on room deletion");

    // 7. Close remaining visualizer sockets and verify counter returns to 0
    for mut ws in extra_vis {
        let _ = ws.close(None).await;
        let _ = ws.next().await;
    }
    let counter_deadline = Instant::now() + Duration::from_secs(2);
    while state
        .ws_visualizer_observer_count
        .load(std::sync::atomic::Ordering::SeqCst)
        != 0
        && Instant::now() < counter_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        state
            .ws_visualizer_observer_count
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "visualizer observer counter must drop back to 0 on disconnect"
    );

    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
