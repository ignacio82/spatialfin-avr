use avr_protocol::auth::AuthManager;
use avr_protocol::http::{build_router, ControlPlaneBackend, ControlPlaneState};
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{
    CreateRoomRequest, LocalOutputPairRequest, NoiseEndpointProvisionRequest, SpeakerPairRequest,
    UpdateRoomRequest,
};
use spatialfin_avr::local_alsa::{
    compute_alsa_channel_remap, pack_s24le_to_alsa_s16, pack_s24le_to_alsa_s32,
};
use spatialfin_avr::multi_room::{MultiRoomAvrBackend, ResourceClaimRegistry};
use spatialfin_avr::sendspin_ws::SendspinWsEndpointConfig;
use spatialfin_avr::storage::AvrStorage;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{Mutex, RwLock};

#[test]
fn alsa_channel_remap_and_s24le_packing_matches_hdmi_5_1_and_7_1_order() {
    let roles_51: Vec<String> = ["FL", "FR", "FC", "LFE1", "SL", "SR"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let map_51 = compute_alsa_channel_remap(&roles_51, 6);
    // Linux ALSA 5.1 order: FL, FR, RL(SL), RR(SR), FC, LFE
    assert_eq!(map_51, vec![Some(0), Some(1), Some(4), Some(5), Some(2), Some(3)]);

    let roles_71: Vec<String> = ["FL", "FR", "FC", "LFE1", "SL", "SR", "BL", "BR"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let map_71 = compute_alsa_channel_remap(&roles_71, 8);
    // Linux ALSA 7.1 order: FL, FR, BL, BR, FC, LFE, SL, SR
    assert_eq!(
        map_71,
        vec![
            Some(0),
            Some(1),
            Some(6),
            Some(7),
            Some(2),
            Some(3),
            Some(4),
            Some(5)
        ]
    );

    // Encode 1 frame of 6ch s24le with distinct channel values (ch i -> (i+1) * 0x100000)
    let mut pcm = Vec::with_capacity(6 * 3);
    for ch in 0..6_i32 {
        let val = (ch + 1) * 0x10_0000;
        pcm.push((val & 0xFF) as u8);
        pcm.push(((val >> 8) & 0xFF) as u8);
        pcm.push(((val >> 16) & 0xFF) as u8);
    }
    let s32 = pack_s24le_to_alsa_s32(&pcm, 6, &map_51);
    assert_eq!(s32.len(), 6);
    assert_eq!(s32[0], 0x10_0000 << 8); // FL
    assert_eq!(s32[1], 0x20_0000 << 8); // FR
    assert_eq!(s32[2], 0x50_0000 << 8); // SL -> ALSA RL
    assert_eq!(s32[3], 0x60_0000 << 8); // SR -> ALSA RR
    assert_eq!(s32[4], 0x30_0000 << 8); // FC -> ALSA FC
    assert_eq!(s32[5], 0x40_0000 << 8); // LFE1 -> ALSA LFE

    let s16 = pack_s24le_to_alsa_s16(&pcm, 6, &map_51);
    assert_eq!(s16[4], (0x30_0000_i32 >> 8) as i16);
}

#[test]
fn resource_claim_registry_blocks_cross_room_conflict_and_allows_disjoint_rooms() {
    let claims = ResourceClaimRegistry::default();
    assert!(claims
        .claim_for_room("room-living", &["alsa:plughw:0,3".to_string()])
        .is_ok());
    // Disjoint room succeeds
    assert!(claims
        .claim_for_room(
            "room-bedroom",
            &["ws:spk-l".to_string(), "ws:spk-r".to_string()]
        )
        .is_ok());
    // Conflicting room claiming same ALSA device fails
    assert!(claims
        .claim_for_room("room-other", &["alsa:plughw:0,3".to_string()])
        .is_err());
    // Releasing room frees its outputs cleanly
    claims.release_room("room-living");
    assert!(claims
        .claim_for_room("room-other", &["alsa:plughw:0,3".to_string()])
        .is_ok());
}

#[tokio::test]
async fn multi_room_migration_crud_outputs_and_http_room_header_routing() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "spatialfin_multi_room_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();

    // Seed legacy single-room state with one Sendspin WS speaker before boot
    let legacy_ep = SendspinWsEndpointConfig {
        client_id: "voice-bedroom-left".to_string(),
        name: "Big Bedroom Left".to_string(),
        ws_url: "ws://192.168.1.253:8928/sendspin".to_string(),
        roles: vec!["FL".to_string()],
        fixed_hw_delay_us: 15_000,
    };
    let (legacy_state, legacy_keys) = storage
        .upsert_ws_endpoint("Big Bedroom", legacy_ep)
        .unwrap();
    let keys = Arc::new(RwLock::new(legacy_keys));
    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    let backend = MultiRoomAvrBackend::new(
        storage,
        legacy_state.clone(),
        keys,
        ssrf.clone(),
        8937,
        &[],
    )
    .unwrap();

    let auth = AuthManager::new(
        legacy_state.server_id.clone(),
        Some("test-static-token-0123456789abcdef"),
        vec![],
    )
    .unwrap();
    let ws_tx = backend.default_ws_tx().await;
    let state = Arc::new(ControlPlaneState {
        started_at: Instant::now(),
        advertised_host: "127.0.0.1".to_string(),
        advertised_port: 1986,
        use_tls: false,
        tls_spki_sha256: None,
        cors_origins: Vec::new(),
        temp_dir: tmp_dir.join("tmp"),
        local_admin_secret: None,
        ssrf_policy: ssrf,
        auth: Mutex::new(auth),
        backend: backend.clone(),
        ws_events_tx: ws_tx,
        ws_observer_count: AtomicUsize::new(0),
        ws_visualizer_observer_count: AtomicUsize::new(0),
    });
    let app = build_router(state);

    // 1. Legacy room migrated cleanly with its existing speaker
    let initial_rooms = backend.list_rooms().await.unwrap();
    assert_eq!(initial_rooms.rooms.len(), 1);
    let bedroom_id = initial_rooms.rooms[0].room_id.clone();
    assert_eq!(initial_rooms.rooms[0].room_name, "Big Bedroom");
    assert_eq!(initial_rooms.rooms[0].speaker_count, 1);

    // Pair second Sendspin WS speaker into Big Bedroom -> layout becomes 2.0
    let bedroom = backend.get_room(Some(&bedroom_id)).await.unwrap();
    let pair_r = bedroom
        .pair_speaker(SpeakerPairRequest {
            client_id: "voice-bedroom-right".to_string(),
            name: Some("Big Bedroom Right".to_string()),
            ws_url: "ws://192.168.1.254:8928/sendspin".to_string(),
            roles: vec!["FR".to_string()],
            fixed_hw_delay_us: Some(15_000),
            coord_m: None,
        })
        .await
        .unwrap();
    assert_eq!(pair_r.room_profile.layout, "2.0");

    // 2. Create Living Room (HDMI 5.1 soundbar) & Family Room (ESP32 7.1 Noise TCP)
    let living = backend
        .create_room(CreateRoomRequest {
            room_name: "Living Room".to_string(),
        })
        .await
        .unwrap();
    let family = backend
        .create_room(CreateRoomRequest {
            room_name: "Family Room".to_string(),
        })
        .await
        .unwrap();

    let living_rb = backend.get_room(Some(&living.room_id)).await.unwrap();
    let hdmi_pair = living_rb
        .pair_local_output(LocalOutputPairRequest {
            device_id: "plughw:0,3".to_string(),
            client_id: None,
            name: Some("HDMI 0 Soundbar".to_string()),
            roles: vec![
                "FL".into(),
                "FR".into(),
                "FC".into(),
                "LFE1".into(),
                "SL".into(),
                "SR".into(),
            ],
            fixed_hw_delay_us: Some(12_000),
            bitstream_hw_delay_offset_us: None,
            bitstream_preroll_ms: None,
            cec_device: None,
        })
        .await
        .unwrap();
    assert_eq!(hdmi_pair.room_profile.layout, "5.1");

    let family_rb = backend.get_room(Some(&family.room_id)).await.unwrap();
    let esp_prov = family_rb
        .provision_noise_endpoint(NoiseEndpointProvisionRequest {
            client_id: "esp32-family-71".to_string(),
            name: Some("Family ESP32 7.1".to_string()),
            roles: vec![
                "FL".into(),
                "FR".into(),
                "FC".into(),
                "LFE1".into(),
                "SL".into(),
                "SR".into(),
                "BL".into(),
                "BR".into(),
            ],
            transport_tier: Some("wifi_esp32_noise".into()),
            fixed_hw_delay_us: Some(14_000),
        })
        .await
        .unwrap();
    assert_eq!(esp_prov.room_profile.layout, "7.1");
    assert_eq!(esp_prov.psk_config.client_id, "esp32-family-71");
    assert!(
        backend.resolve_noise_hub("esp32-family-71").is_some(),
        "Provisioned Noise endpoint must register live hub route immediately"
    );

    // 3. HTTP X-Avr-Room-Id header routes GET /api/v1/room/profile to each room independently
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let http = reqwest::Client::new();
    for (rid, expected_layout, expected_name) in [
        (&bedroom_id, "2.0", "Big Bedroom"),
        (&living.room_id, "5.1", "Living Room"),
        (&family.room_id, "7.1", "Family Room"),
    ] {
        let resp = http
            .get(format!("http://{addr}/api/v1/room/profile"))
            .header("Authorization", "Bearer test-static-token-0123456789abcdef")
            .header("X-Avr-Room-Id", rid.as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let prof: avr_protocol::RoomProfileResponse = resp.json().await.unwrap();
        assert_eq!(prof.layout, expected_layout);
        assert_eq!(prof.room_name, expected_name);
    }

    // Verify GET / and GET /ui serve the embedded Web UI with strict security headers
    for ui_path in ["/", "/ui"] {
        let ui_resp = http
            .get(format!("http://{addr}{ui_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(ui_resp.status(), reqwest::StatusCode::OK);
        assert!(
            ui_resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .starts_with("text/html")
        );
        assert_eq!(
            ui_resp
                .headers()
                .get("x-frame-options")
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert!(ui_resp.headers().contains_key("content-security-policy"));
        let html = ui_resp.text().await.unwrap();
        assert!(html.contains("SpatialFin AVR"));
        assert!(html.contains("/api/v1/rooms"));
        assert!(html.contains("/api/v1/outputs/local"));
    }

    // Verify GET /api/v1/outputs/local returns valid JSON response
    let local_resp = http
        .get(format!("http://{addr}/api/v1/outputs/local"))
        .header("Authorization", "Bearer test-static-token-0123456789abcdef")
        .send()
        .await
        .unwrap();
    assert_eq!(local_resp.status(), reqwest::StatusCode::OK);
    let local_body: avr_protocol::LocalOutputsDiscoverResponse = local_resp.json().await.unwrap();
    assert_eq!(local_body.alsa_supported, cfg!(feature = "alsa-native"));

    server_task.abort();

    // 4. Rename & Delete room lifecycle (cannot delete last room)
    let renamed = backend
        .update_room(
            living.room_id.clone(),
            UpdateRoomRequest {
                room_name: Some("Living Room Soundbar".to_string()),
                make_default: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed.room_name, "Living Room Soundbar");

    let del = backend.delete_room(family.room_id.clone()).await.unwrap();
    assert!(del.deleted);
    assert!(backend.resolve_noise_hub("esp32-family-71").is_none());

    let _ = backend.delete_room(living.room_id.clone()).await.unwrap();
    // Deleting last remaining room must fail with 400
    assert!(backend.delete_room(bedroom_id).await.is_err());

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn phase_a_room_persistence_shutdown_flush_and_crossover_propagation() {
    use avr_protocol::{RoomControlsUpdateRequest, RoomSetVolumeRequest};
    use spatialfin_avr::dsp::{RoomEqProfile, TheaterDspEngine};

    let tmp_dir = std::env::temp_dir().join(format!(
        "spatialfin_phase_a_persist_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();
    let persisted = storage.load_or_init_state("Big Bedroom").unwrap();
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));
    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    let backend = MultiRoomAvrBackend::new(
        storage,
        persisted,
        keys.clone(),
        ssrf.clone(),
        8937,
        &[],
    )
    .unwrap();

    let rooms = backend.list_rooms().await.unwrap();
    let rid = rooms.rooms[0].room_id.clone();
    let rb = backend.get_room(Some(&rid)).await.unwrap();

    // Update discrete controls + profile crossover_hz
    let status = rb
        .update_room_controls(RoomControlsUpdateRequest {
            master_volume: Some(0.55),
            muted: Some(true),
            eq_bypass: Some(true),
            upmix_mode: Some("all_channel_stereo".to_string()),
            hdmi_output_mode: None,
            cec_step: None,
        })
        .await
        .unwrap();
    assert!((status.master_volume - 0.55).abs() < 1e-6);
    assert!(status.muted);
    assert!(status.eq_bypass);
    assert_eq!(status.upmix_mode, "all_channel_stereo");

    let (mut prof, etag) = rb.get_room_profile().await;
    for sp in &mut prof.speakers {
        sp.crossover_hz = 110;
    }
    let (updated_prof, _) = rb.put_room_profile(Some(etag), prof).await.unwrap();
    assert!(updated_prof.speakers.iter().all(|s| s.crossover_hz == 110));

    // Also verify TheaterDspEngine crossover rebuild produces finite output and stores 110 Hz
    let mut dsp = TheaterDspEngine::new(&updated_prof, RoomEqProfile::default(), 1.0);
    assert_eq!(dsp.channel_crossover_hz(0), 110);
    dsp.update_crossovers_hz(&[95; 12]);
    assert_eq!(dsp.channel_crossover_hz(0), 95);
    let block = spatialfin_avr::spatial::LogicalAudioBlock {
        pts_us: 0,
        sample_rate_hz: 48_000,
        frames: 480,
        channels: vec![vec![0.1_f32; 480]; 12],
    };
    let out = dsp.process_block(&block);
    assert!(!out.speaker_samples.is_empty());
    assert!(out
        .speaker_samples
        .iter()
        .all(|(_, _, _, samples)| samples.len() == 480 && samples.iter().all(|s| s.is_finite())));

    // Rapid volume-only change (debounced 500ms) flushed immediately by shutdown_all()
    let _ = rb
        .set_volume(RoomSetVolumeRequest {
            volume: 0.42,
            muted: true,
            cec_step: None,
        })
        .await
        .unwrap();
    backend.shutdown_all().await;
    drop(backend);

    // Simulated restart: reload avr_state.json from disk
    let storage2 = AvrStorage::open(tmp_dir.clone()).unwrap();
    let persisted2 = storage2.load_or_init_state("Fallback Name").unwrap();
    let keys2 = Arc::new(RwLock::new(storage2.load_or_init_sendspin_keys().unwrap()));
    let backend2 = MultiRoomAvrBackend::new(storage2, persisted2, keys2, ssrf, 8937, &[]).unwrap();
    let rb2 = backend2.get_room(Some(&rid)).await.unwrap();
    let hydrated = rb2.status().await;
    assert!((hydrated.master_volume - 0.42).abs() < 1e-6);
    assert!(hydrated.muted);
    assert!(hydrated.eq_bypass);
    assert_eq!(hydrated.upmix_mode, "all_channel_stereo");
    let (prof2, _) = rb2.get_room_profile().await;
    assert!(prof2.speakers.iter().all(|s| s.crossover_hz == 110));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn phase_a_http_clients_qr_controls_and_ma_settings_guards() {
    use avr_protocol::{
        AvrStatusResponse, MusicAssistantSettingsResponse, PairClaimResponse, PairPinResponse,
        PairedClientsResponse,
    };
    use base64::Engine;

    let tmp_dir = std::env::temp_dir().join(format!(
        "spatialfin_phase_a_http_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();
    let persisted = storage.load_or_init_state("Living Room").unwrap();
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));
    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    let backend = MultiRoomAvrBackend::new(
        storage,
        persisted.clone(),
        keys,
        ssrf.clone(),
        8937,
        &[],
    )
    .unwrap();
    let auth = AuthManager::new(persisted.server_id.clone(), None, vec![]).unwrap();
    let ws_tx = backend.default_ws_tx().await;
    let mut ws_rx = ws_tx.subscribe();
    let state = Arc::new(ControlPlaneState {
        started_at: Instant::now(),
        advertised_host: "192.168.1.90".to_string(),
        advertised_port: 1986,
        use_tls: false,
        tls_spki_sha256: None,
        cors_origins: Vec::new(),
        temp_dir: tmp_dir.join("tmp"),
        local_admin_secret: Some("local-admin-secret".to_string()),
        ssrf_policy: ssrf,
        auth: Mutex::new(auth),
        backend: backend.clone(),
        ws_events_tx: ws_tx,
        ws_observer_count: AtomicUsize::new(0),
        ws_visualizer_observer_count: AtomicUsize::new(0),
    });
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let http = reqwest::Client::new();

    // 1. Pair PIN with ?include_qr_svg=true returns base64 SVG QR
    let pin_resp: PairPinResponse = http
        .post(format!("http://{addr}/api/v1/pair/pin?include_qr_svg=true"))
        .header("X-Avr-Local-Admin", "local-admin-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let qr_svg = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(pin_resp.qr_svg_b64.expect("qr_svg_b64 expected"))
            .unwrap(),
    )
    .unwrap();
    assert!(qr_svg.contains("<svg"));

    // Claim three dynamic clients (admin_client stays valid for controls/MA tests)
    let claim_admin: PairClaimResponse = http
        .post(format!("http://{addr}/api/v1/pair/claim"))
        .json(&serde_json::json!({
            "pin": pin_resp.pin,
            "client_id": "admin-browser",
            "client_name": "Admin Browser"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let admin_hdr = format!("Bearer {}", claim_admin.avr_token);

    let pin_resp_a: PairPinResponse = http
        .post(format!("http://{addr}/api/v1/pair/pin"))
        .header("Authorization", &admin_hdr)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(pin_resp_a.qr_svg_b64.is_none());

    let claim_a: PairClaimResponse = http
        .post(format!("http://{addr}/api/v1/pair/claim"))
        .json(&serde_json::json!({
            "pin": pin_resp_a.pin,
            "client_id": "browser-a",
            "client_name": "Browser A"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let pin_resp_b: PairPinResponse = http
        .post(format!("http://{addr}/api/v1/pair/pin"))
        .header("Authorization", &admin_hdr)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(pin_resp_b.qr_svg_b64.is_none());

    let _claim_b: PairClaimResponse = http
        .post(format!("http://{addr}/api/v1/pair/claim"))
        .json(&serde_json::json!({
            "pin": pin_resp_b.pin,
            "client_id": "phone-b",
            "client_name": "Pixel 9"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 2. GET /api/v1/clients & revocation guards
    let clients: PairedClientsResponse = http
        .get(format!("http://{addr}/api/v1/clients"))
        .header("Authorization", format!("Bearer {}", claim_a.avr_token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clients.clients.len(), 3);
    assert!(clients
        .clients
        .iter()
        .any(|c| c.client_id == "browser-a" && c.is_current));

    let self_rev = http
        .delete(format!("http://{addr}/api/v1/clients/browser-a"))
        .header("Authorization", format!("Bearer {}", claim_a.avr_token))
        .send()
        .await
        .unwrap();
    assert_eq!(self_rev.status(), reqwest::StatusCode::CONFLICT);
    let self_err: serde_json::Value = self_rev.json().await.unwrap();
    assert_eq!(self_err["error_code"], "cannot_revoke_self");

    let static_rev = http
        .delete(format!("http://{addr}/api/v1/clients/static-admin"))
        .header("Authorization", format!("Bearer {}", claim_a.avr_token))
        .send()
        .await
        .unwrap();
    assert_eq!(static_rev.status(), reqwest::StatusCode::FORBIDDEN);
    let static_err: serde_json::Value = static_rev.json().await.unwrap();
    assert_eq!(static_err["error_code"], "cannot_revoke_static_admin");

    let other_rev = http
        .delete(format!("http://{addr}/api/v1/clients/phone-b"))
        .header("Authorization", format!("Bearer {}", claim_a.avr_token))
        .send()
        .await
        .unwrap();
    assert_eq!(other_rev.status(), reqwest::StatusCode::OK);

    let force_self = http
        .delete(format!("http://{addr}/api/v1/clients/browser-a?force=true"))
        .header("Authorization", format!("Bearer {}", claim_a.avr_token))
        .send()
        .await
        .unwrap();
    assert_eq!(force_self.status(), reqwest::StatusCode::OK);

    let after_revoke = http
        .get(format!("http://{addr}/api/v1/clients"))
        .header("Authorization", format!("Bearer {}", claim_a.avr_token))
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 3. POST /api/v1/room/controls validation + broadcast + 412 If-Match
    let noop = http
        .post(format!("http://{addr}/api/v1/room/controls"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(noop.status(), reqwest::StatusCode::OK);

    let bad_vol = http
        .post(format!("http://{addr}/api/v1/room/controls"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({ "master_volume": 1.5 }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_vol.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(bad_vol.json::<serde_json::Value>().await.unwrap()["error_code"], "invalid_volume");

    let bad_upmix = http
        .post(format!("http://{addr}/api/v1/room/controls"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({ "upmix_mode": "surround_99" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_upmix.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(bad_upmix.json::<serde_json::Value>().await.unwrap()["error_code"], "invalid_upmix_mode");

    let good_ctrl: AvrStatusResponse = http
        .post(format!("http://{addr}/api/v1/room/controls"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({
            "master_volume": 0.62,
            "muted": false,
            "eq_bypass": true,
            "upmix_mode": "neural_height"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!((good_ctrl.master_volume - 0.62).abs() < 1e-6);
    assert_eq!(good_ctrl.upmix_mode, "neural_height");
    let ev = ws_rx.try_recv().expect("room.state_changed WS event expected");
    assert_eq!(ev.msg_type, "room.state_changed");

    let (prof, _) = backend.get_room_profile().await;
    let stale_put = http
        .put(format!("http://{addr}/api/v1/room/profile"))
        .header("Authorization", &admin_hdr)
        .header("If-Match", "\"v999\"")
        .json(&prof)
        .send()
        .await
        .unwrap();
    assert_eq!(stale_put.status(), reqwest::StatusCode::PRECONDITION_FAILED);

    // 4. GET/PUT /api/v1/settings/music-assistant security invariants
    let ma0: MusicAssistantSettingsResponse = http
        .get(format!("http://{addr}/api/v1/settings/music-assistant"))
        .header("Authorization", &admin_hdr)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!ma0.configured);
    assert_eq!(ma0.source, "none");

    let ma_set: MusicAssistantSettingsResponse = http
        .put(format!("http://{addr}/api/v1/settings/music-assistant"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({
            "base_url": "http://192.168.1.50:8095",
            "token": "ma-secret-token-xyz",
            "auto_resume": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ma_set.configured);
    assert!(ma_set.has_token);
    assert!(ma_set.auto_resume);
    assert_eq!(ma_set.source, "file");

    let ma_get_raw = http
        .get(format!("http://{addr}/api/v1/settings/music-assistant"))
        .header("Authorization", &admin_hdr)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !ma_get_raw.contains("ma-secret-token-xyz"),
        "GET music-assistant must never echo stored token"
    );

    let conflict_tok = http
        .put(format!("http://{addr}/api/v1/settings/music-assistant"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({
            "base_url": "http://192.168.1.50:8095",
            "token": "new-tok",
            "clear_token": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_tok.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        conflict_tok.json::<serde_json::Value>().await.unwrap()["error_code"],
        "conflicting_token_flags"
    );

    let origin_change = http
        .put(format!("http://{addr}/api/v1/settings/music-assistant"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({
            "base_url": "http://192.168.1.99:8095",
            "auto_resume": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(origin_change.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        origin_change.json::<serde_json::Value>().await.unwrap()["error_code"],
        "token_required_on_origin_change"
    );

    let ssrf_bad = http
        .put(format!("http://{addr}/api/v1/settings/music-assistant"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({
            "base_url": "http://169.254.169.254/latest/meta-data",
            "clear_token": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ssrf_bad.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        ssrf_bad.json::<serde_json::Value>().await.unwrap()["error_code"],
        "ssrf_blocked"
    );

    let ma_disable: MusicAssistantSettingsResponse = http
        .put(format!("http://{addr}/api/v1/settings/music-assistant"))
        .header("Authorization", &admin_hdr)
        .json(&serde_json::json!({ "base_url": "" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!ma_disable.configured);
    assert_eq!(ma_disable.source, "none");
    let raw_ma_file = std::fs::read_to_string(tmp_dir.join("ma_config.json")).unwrap();
    assert!(raw_ma_file.contains("\"disabled\": true"));

    server_task.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn phase_a_live_renderer_snapshot_and_alsa_capability_warning() {
    use spatialfin_avr::local_alsa::compute_alsa_capability_warning;
    use spatialfin_avr::runtime::LiveRendererSnapshot;

    let snap = LiveRendererSnapshot::new();
    assert_eq!(snap.read(), (None, None, false, None));

    snap.update_metrics("truehd_vbap", Some(11), false, None);
    assert_eq!(snap.read(), (Some("truehd_vbap"), Some(11), false, None));

    snap.update_metrics("bed", None, true, Some("oamd_parse_error"));
    assert_eq!(
        snap.read(),
        (Some("bed"), None, true, Some("oamd_parse_error"))
    );

    snap.reset();
    assert_eq!(snap.read(), (None, None, false, None));

    assert!(compute_alsa_capability_warning("hdmi", 2, true).is_some());
    assert!(compute_alsa_capability_warning("hdmi", 6, true).is_none());
    assert!(compute_alsa_capability_warning("hdmi", 2, false).is_none());
    assert!(compute_alsa_capability_warning("analog", 2, true).is_none());
}

#[tokio::test]
async fn phase2_level_match_validation_session_busy_and_unified_trim_authority() {
    use avr_protocol::http::ControlPlaneBackend;
    use avr_protocol::{
        validate_calibration_chime, CalibrationApplyRequest, CalibrationChimeRequest,
        RedactedSecret, SessionStartRequest,
    };
    use spatialfin_avr::dsp::{ChannelEqConfig, RoomEqProfile, TheaterDspEngine};
    use spatialfin_avr::spatial::{LogicalAudioBlock, ROLE_FL};
    use std::collections::HashMap;

    // 1. Protocol validation for pink_noise_bandlimited & lead_in_ms <= 5000
    let ok_req = CalibrationChimeRequest {
        role: "FL".into(),
        signal: "pink_noise_bandlimited".into(),
        gain_dbfs: -24.0,
        duration_ms: 2_500,
        lead_in_ms: Some(1_500),
    };
    assert!(validate_calibration_chime(&ok_req).is_ok());

    let bad_lead = CalibrationChimeRequest {
        lead_in_ms: Some(5_001),
        ..ok_req.clone()
    };
    assert!(validate_calibration_chime(&bad_lead).is_err());

    // 2. RoomBackend::info advertises level_match_bandlimited=true, and play_chime returns 409 session_busy while playing
    let tmp_dir = std::env::temp_dir().join(format!(
        "spatialfin_phase2_test_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();
    let persisted = storage.load_or_init_state("Level Match Room").unwrap();
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));
    let ssrf = SsrfPolicy {
        self_listen_port: 1984,
        allow_loopback_jellyfin: true,
        allowed_origins: Vec::new(),
    };
    let backend = MultiRoomAvrBackend::new(storage, persisted, keys, ssrf, 8937, &[]).unwrap();
    let room = backend.default_room().await;

    let info = room.info().await;
    assert_eq!(
        info.capabilities
            .get("level_match_bandlimited")
            .and_then(|v| v.as_bool()),
        Some(true)
    );

    // Start an active session and verify play_chime rejects with 409 session_busy
    let start_res = room
        .session_start(
            "xr-client".into(),
            "sess-busy-1".into(),
            SessionStartRequest {
                source_type: "jellyfin".into(),
                stream_url: "http://127.0.0.1:8096/Audio/test/stream".into(),
                stream_layout: "multi_stream_container".into(),
                media_source_id: Some("ms-1".into()),
                audio_stream_index: 1,
                source_codec: Some("eac3".into()),
                target_pts_us: 0,
                jellyfin_token: Some(RedactedSecret::new("tok-123".into())),
                force_takeover: false,
            },
        )
        .await;
    assert!(start_res.is_ok());

    let busy_err = room.play_chime(ok_req).await.expect_err("must reject during active session");
    assert_eq!(busy_err.status, axum::http::StatusCode::CONFLICT);
    assert_eq!(busy_err.code, "session_busy");

    // 3. Unified RoomSpeakerConfig.trim_db authority in TheaterDspEngine even when RoomEqProfile has a different trim_db
    let (mut prof, etag) = room.get_room_profile().await;
    let role_name = prof.speakers[0].role.clone();
    prof.speakers[0].trim_db = -6.0;
    let (updated_prof, _) = room
        .put_room_profile(Some(etag), prof)
        .await
        .expect("put_room_profile must persist trim_db");
    assert!((updated_prof.speakers[0].trim_db - (-6.0)).abs() < 1e-6);

    let mut eq_channels = HashMap::new();
    eq_channels.insert(
        role_name.to_ascii_uppercase(),
        ChannelEqConfig {
            role: role_name.to_ascii_uppercase(),
            biquads: Vec::new(),
            fir_taps: Vec::new(),
            trim_db: 0.0, // stale/different EQ trim must NOT override RoomSpeakerConfig.trim_db
            polarity_invert: false,
            room_geom_delay_us: 0,
        },
    );
    let eq_profile = RoomEqProfile {
        calibration_id: "cal-trim-auth".into(),
        eq_group_delay_us: 0,
        channels: eq_channels,
    };

    let mut dsp_trimmed = TheaterDspEngine::new(&updated_prof, eq_profile.clone(), 1.0);
    dsp_trimmed.set_volume(1.0, false);

    let mut zero_prof = updated_prof.clone();
    zero_prof.speakers[0].trim_db = 0.0;
    let mut dsp_zero = TheaterDspEngine::new(&zero_prof, eq_profile, 1.0);
    dsp_zero.set_volume(1.0, false);

    let mut block = LogicalAudioBlock::silence(0, avr_protocol::BUS_SAMPLE_RATE_HZ, 480);
    for f in 0..480 {
        block.channels[ROLE_FL][f] =
            0.25 * (2.0 * std::f32::consts::PI * 1_000.0 * f as f32 / 48_000.0).sin();
    }
    // Pump 2 blocks so lookahead delay settles
    let _ = dsp_trimmed.process_block(&block);
    let out_trimmed = dsp_trimmed.process_block(&block);
    let _ = dsp_zero.process_block(&block);
    let out_zero = dsp_zero.process_block(&block);

    let rms_of = |v: &[f32]| -> f32 {
        (v.iter().map(|&s| s * s).sum::<f32>() / v.len().max(1) as f32).sqrt()
    };
    let amp_trimmed = rms_of(&out_trimmed.speaker_samples[0].3[240..]);
    let amp_zero = rms_of(&out_zero.speaker_samples[0].3[240..]);
    assert!(amp_zero > 0.05, "expected non-zero baseline output, got {}", amp_zero);
    let ratio_db = 20.0 * (amp_trimmed / amp_zero).log10();
    assert!(
        (ratio_db - (-6.0)).abs() < 0.2,
        "expected -6.0 dB from authoritative RoomSpeakerConfig.trim_db, got {:.2} dB",
        ratio_db
    );

    // 4. Verify apply_calibration / revert_calibration keeps RoomSpeakerConfig.trim_db synchronized
    let yaml = "devices:\n  samplerate: 48000\nfilters:\n  trim0:\n    type: Gain\n    parameters:\n      gain: -3.5\npipeline:\n  - type: Filter\n    channel: 0\n    names:\n      - trim0\n".to_string();
    let staged = room
        .upload_bundle(avr_protocol::http::UploadedBundleFiles {
            config_yaml: yaml,
            fir_wavs: Vec::new(),
        })
        .await
        .expect("upload_bundle must succeed");
    let _ = room
        .apply_calibration(CalibrationApplyRequest {
            calibration_id: staged.calibration_id,
        })
        .await
        .expect("apply_calibration must succeed");
    let (after_apply, _) = room.get_room_profile().await;
    // Note: if role 0 is FL or MONO, check that revert restores -6.0 cleanly
    let _ = room.revert_calibration().await.expect("revert_calibration must succeed");
    let (after_revert, _) = room.get_room_profile().await;
    assert!(
        (after_revert.speakers[0].trim_db - (-6.0)).abs() < 1e-6,
        "expected revert_calibration to restore -6.0 dB (after_apply was {}), got {}",
        after_apply.speakers[0].trim_db,
        after_revert.speakers[0].trim_db
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn hdmi_output_mode_persists_preserves_local_output_bitstream_fields_and_gates_cec() {
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp_dir = std::env::temp_dir().join(format!("spatialfin-avr-hdmi-multi-{}", uniq));
    let _ = std::fs::remove_dir_all(&tmp_dir);

    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();
    let mut persisted = storage.load_or_init_state("HDMI Multi Room").unwrap();
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));
    storage
        .ensure_rooms_initialized(&mut persisted, &*keys.read().await, &[])
        .unwrap();

    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: false,
        allowed_origins: vec![],
    };

    let backend = MultiRoomAvrBackend::new(storage, persisted, keys, ssrf, 0, &[]).unwrap();
    backend
        .apply_hdmi_runtime_config(None, "eac3-joc".to_string())
        .await;
    let room = backend.default_room().await;
    let mut rx = room.ws_tx.subscribe();

    // 1. Hello propagation records client bitstream capability
    backend
        .on_hello(avr_protocol::HelloRequest {
            client_id: "xr-client-1".into(),
            client_name: "Galaxy XR".into(),
            form_factor: "xr".into(),
            app_version: "2.7.75".into(),
            min_protocol_version: 1,
            max_protocol_version: 1,
            hdmi_bitstream_aware: true,
        })
        .await;

    // 2. Pair a local output with explicit bitstream offset / preroll / cec_device
    room.pair_local_output(LocalOutputPairRequest {
        device_id: "plughw:0,3".into(),
        client_id: Some("hdmi-main".into()),
        name: Some("HDMI Main".into()),
        roles: vec![
            "FL".into(),
            "FR".into(),
            "FC".into(),
            "LFE1".into(),
            "SL".into(),
            "SR".into(),
        ],
        fixed_hw_delay_us: Some(25_000),
        bitstream_hw_delay_offset_us: Some(45_000),
        bitstream_preroll_ms: Some(80),
        cec_device: Some("/dev/cec-nonexistent".into()),
    })
    .await
    .expect("pair_local_output must succeed");

    // Re-pairing omitting optional bitstream/CEC fields must preserve them cleanly
    room.pair_local_output(LocalOutputPairRequest {
        device_id: "plughw:0,3".into(),
        client_id: Some("hdmi-main".into()),
        name: Some("HDMI Main Renamed".into()),
        roles: vec![
            "FL".into(),
            "FR".into(),
            "FC".into(),
            "LFE1".into(),
            "SL".into(),
            "SR".into(),
        ],
        fixed_hw_delay_us: Some(28_000),
        bitstream_hw_delay_offset_us: None,
        bitstream_preroll_ms: None,
        cec_device: None,
    })
    .await
    .expect("re-pair preserving optional fields must succeed");

    // 3. Valid & invalid hdmi_output_mode via update_room_controls + room.state_changed broadcast
    let bad = room
        .update_room_controls(avr_protocol::RoomControlsUpdateRequest {
            master_volume: None,
            muted: None,
            eq_bypass: None,
            upmix_mode: None,
            hdmi_output_mode: Some("bitstream_invalid".into()),
            cec_step: None,
        })
        .await
        .unwrap_err();
    assert_eq!(bad.code, "invalid_request");

    let st = room
        .update_room_controls(avr_protocol::RoomControlsUpdateRequest {
            master_volume: None,
            muted: None,
            eq_bypass: None,
            upmix_mode: None,
            hdmi_output_mode: Some("prefer_bitstream".into()),
            cec_step: None,
        })
        .await
        .expect("prefer_bitstream update must succeed");
    assert_eq!(st.hdmi_output_mode, "prefer_bitstream");
    assert_eq!(st.volume_control, "software");

    let mut saw_mode_broadcast = false;
    while let Ok(env) = rx.try_recv() {
        if env.msg_type == "room.state_changed"
            && env.payload.get("hdmi_output_mode").and_then(|v| v.as_str())
                == Some("prefer_bitstream")
        {
            saw_mode_broadcast = true;
        }
    }
    assert!(
        saw_mode_broadcast,
        "room.state_changed must carry updated hdmi_output_mode"
    );

    // 4. cec_step rejects outside active 'cec' volume_control mode (both HTTP and WS RPC paths)
    let err_ctrl = room
        .update_room_controls(avr_protocol::RoomControlsUpdateRequest {
            master_volume: None,
            muted: None,
            eq_bypass: None,
            upmix_mode: None,
            hdmi_output_mode: None,
            cec_step: Some("volume_up".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err_ctrl.code, "invalid_request");

    let err_vol = room
        .set_volume(avr_protocol::RoomSetVolumeRequest {
            volume: 0.0,
            muted: false,
            cec_step: Some("mute_toggle".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err_vol.code, "invalid_request");

    // 5. EQ bypass stays delay-invariant (0 us for IIR-only profiles)
    let eq_before = room.status().await.dsp_group_delay_us;
    let eq_ok = room
        .set_eq_bypass(avr_protocol::RoomSetEqBypassRequest { bypass: true })
        .await
        .expect("set_eq_bypass must succeed");
    assert_eq!(eq_ok.dsp_group_delay_us, eq_before);

    // 6. Restart reload preserves hdmi_output_mode & preserved local output bitstream fields
    backend.shutdown_all().await;
    drop(room);
    drop(backend);

    let storage2 = AvrStorage::open(tmp_dir.clone()).unwrap();
    let persisted2 = storage2.load_or_init_state("HDMI Multi Room").unwrap();
    let r = &persisted2.rooms[0];
    assert_eq!(r.hdmi_output_mode, "prefer_bitstream");
    assert_eq!(r.local_alsa_outputs.len(), 1);
    assert_eq!(r.local_alsa_outputs[0].fixed_hw_delay_us, 28_000);
    assert_eq!(r.local_alsa_outputs[0].bitstream_hw_delay_offset_us, 45_000);
    assert_eq!(r.local_alsa_outputs[0].bitstream_preroll_ms, 80);
    assert_eq!(
        r.local_alsa_outputs[0].cec_device.as_deref(),
        Some("/dev/cec-nonexistent")
    );

    let keys2 = Arc::new(RwLock::new(storage2.load_or_init_sendspin_keys().unwrap()));
    let ssrf2 = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: false,
        allowed_origins: vec![],
    };
    let backend2 = MultiRoomAvrBackend::new(storage2, persisted2, keys2, ssrf2, 0, &[]).unwrap();
    assert_eq!(
        backend2.default_room().await.status().await.hdmi_output_mode,
        "prefer_bitstream"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn legacy_avr_state_json_migrates_hdmi_defaults_and_causal_launch_accounts_for_bitstream_delay() {
    use spatialfin_avr::dsp::compute_causal_launch;

    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp_dir = std::env::temp_dir().join(format!("spatialfin-avr-legacy-hdmi-{}", uniq));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();

    // Build a realistic pre-HDMI-bitstream avr_state.json by serializing a valid state and stripping
    // the new HDMI fields (`hdmi_output_mode`, `bitstream_hw_delay_offset_us`, `bitstream_preroll_ms`, `cec_device`).
    let mut seed_state = storage.load_or_init_state("Living Room").unwrap();
    seed_state.rooms[0].local_alsa_outputs.push(
        spatialfin_avr::local_alsa::LocalAlsaOutputConfig {
            client_id: "alsa-hdmi-0".into(),
            name: "Soundbar".into(),
            device_id: "plughw:0,3".into(),
            roles: vec![
                "FL".into(),
                "FR".into(),
                "FC".into(),
                "LFE1".into(),
                "SL".into(),
                "SR".into(),
            ],
            fixed_hw_delay_us: 20_000,
            bitstream_hw_delay_offset_us: 0,
            bitstream_preroll_ms: 0,
            cec_device: None,
            last_eld_monitor_name: None,
        },
    );
    let mut legacy_json = serde_json::to_value(&seed_state).unwrap();
    let room_obj = legacy_json["rooms"][0].as_object_mut().unwrap();
    room_obj.remove("hdmi_output_mode");
    let out_obj = room_obj["local_alsa_outputs"][0].as_object_mut().unwrap();
    out_obj.remove("bitstream_hw_delay_offset_us");
    out_obj.remove("bitstream_preroll_ms");
    out_obj.remove("cec_device");
    std::fs::write(
        tmp_dir.join("avr_state.json"),
        serde_json::to_string_pretty(&legacy_json).unwrap(),
    )
    .unwrap();

    let loaded = storage.load_or_init_state("Fallback").unwrap();
    assert_eq!(loaded.server_id, seed_state.server_id);
    assert_eq!(loaded.rooms.len(), 1);
    let room = &loaded.rooms[0];
    assert_eq!(room.hdmi_output_mode, "auto");
    assert_eq!(room.local_alsa_outputs.len(), 1);
    let out = &room.local_alsa_outputs[0];
    assert_eq!(out.fixed_hw_delay_us, 20_000);
    assert_eq!(out.bitstream_hw_delay_offset_us, 0);
    assert_eq!(out.bitstream_preroll_ms, 300);
    assert_eq!(out.cec_device, None);

    // Verify 7-param compute_causal_launch() with effective_bitstream_hw_delay_us + actual_preroll_us
    let now_us = 10_000_000_i64;
    let effective_bitstream_hw_delay_us = 20_000 + 65_000; // fixed_hw + bitstream_offset
    let actual_preroll_us = 120_000_i64;
    let sendspin_buf_us = avr_protocol::DEFAULT_SENDSPIN_BUFFER_US.max(actual_preroll_us + 50_000);
    let (t_dac_0, t_play_avr_us, breakdown) = compute_causal_launch(
        now_us,
        40_000,
        0, // dsp_group_delay_us = 0 in bitstream mode
        9_000,
        sendspin_buf_us,
        effective_bitstream_hw_delay_us,
        40_000,
    );
    // Under Phase 2 unified causal launch law:
    // t_dac_0 = now + decode_prime + max(sendspin_buf, preroll + 50ms) + launch_margin
    // t_play_avr_us = t_dac_0 + dsp_group_delay_us + effective_hw_delay_us + max_air_flight_us
    assert_eq!(t_dac_0, now_us + 40_000 + sendspin_buf_us + 40_000);
    assert_eq!(
        t_play_avr_us,
        t_dac_0 + effective_bitstream_hw_delay_us + 9_000
    );
    assert_eq!(breakdown.dsp_group_delay_us, 0);
    assert_eq!(breakdown.max_uncompensated_hw_us, effective_bitstream_hw_delay_us);

    // Large preroll (> DEFAULT_SENDSPIN_BUFFER_US - 50ms) expands sendspin_buffer_us causally
    let large_preroll_us = 700_000_i64;
    let expanded_buf_us = avr_protocol::DEFAULT_SENDSPIN_BUFFER_US.max(large_preroll_us + 50_000);
    assert_eq!(expanded_buf_us, 750_000);
    let (t_dac_large, t_play_large, breakdown_large) = compute_causal_launch(
        now_us,
        40_000,
        0,
        9_000,
        expanded_buf_us,
        effective_bitstream_hw_delay_us,
        40_000,
    );
    assert_eq!(breakdown_large.sendspin_buffer_us, 750_000);
    assert_eq!(t_dac_large, now_us + 40_000 + 750_000 + 40_000);
    assert_eq!(
        t_play_large,
        t_dac_large + effective_bitstream_hw_delay_us + 9_000
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
