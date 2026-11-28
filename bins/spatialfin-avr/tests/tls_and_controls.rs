use avr_protocol::auth::AuthManager;
use avr_protocol::http::{build_router, validate_cors_origins, ControlPlaneState};
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{PairClaimResponse, PairPinResponse, WsTicketResponse};
use futures_util::StreamExt;
use spatialfin_avr::config::AvrConfig;
use spatialfin_avr::multi_room::MultiRoomAvrBackend;
use spatialfin_avr::storage::AvrStorage;
use spatialfin_avr::tls::{install_crypto_provider, prepare_self_signed, prepare_tls, TlsMode};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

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
