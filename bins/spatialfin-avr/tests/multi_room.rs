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
        temp_dir: tmp_dir.join("tmp"),
        local_admin_secret: None,
        ssrf_policy: ssrf,
        auth: Mutex::new(auth),
        backend: backend.clone(),
        ws_events_tx: ws_tx,
        ws_observer_count: AtomicUsize::new(0),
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
