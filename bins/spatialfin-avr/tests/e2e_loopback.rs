use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{clock_boottime_us, RedactedSecret, BUS_SAMPLE_RATE_HZ};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use hound::{SampleFormat, WavSpec, WavWriter};
use spatialfin_avr::dsp::RoomEqProfile;
use spatialfin_avr::runtime::{spawn_session_pipeline, PipelineLaunchParams};
use spatialfin_avr::sendspin::{spawn_sendspin_tcp_server, SendspinLiveHub};
use spatialfin_avr::storage::{default_room_profile, AvrStorage};
use spatialfin_sink::{run_noise_sink_client, SinkClockFilter, SinkJitterBuffer};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{watch, RwLock};

fn build_test_6ch_wav_48k(frames: usize) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    let spec = WavSpec {
        channels: 6,
        sample_rate: BUS_SAMPLE_RATE_HZ,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    {
        let mut writer = WavWriter::new(&mut cursor, spec).unwrap();
        for f in 0..frames {
            let s = (2.0 * std::f32::consts::PI * 440.0 * f as f32 / BUS_SAMPLE_RATE_HZ as f32).sin();
            let sample_i16 = (s * 16_000.0) as i16;
            // 5.1 SMPTE: FL, FR, FC, LFE, SL, SR
            for _ in 0..6 {
                writer.write_sample(sample_i16).unwrap();
            }
        }
        writer.finalize().unwrap();
    }
    cursor.into_inner()
}

#[tokio::test]
async fn end_to_end_jellyfin_http_through_dsp_and_noise_kkpsk2_to_sink_and_stream_clear() {
    // 1. Provision server + endpoint Noise KKpsk2 keys in a temp data dir
    let tmp_dir = std::env::temp_dir().join(format!("spatialfin_e2e_{}", uuid::Uuid::new_v4().simple()));
    let storage = AvrStorage::open(tmp_dir.clone()).unwrap();
    let psk_cfg = storage
        .generate_endpoint_psk(
            "pi-front-dac",
            vec!["FL".into(), "FR".into(), "FC".into(), "LFE1".into()],
            "wired_front_multich",
            12_000,
        )
        .unwrap();
    let persisted_keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys().unwrap()));

    // 2. Start mock Jellyfin HTTP server serving a 6-ch 48 kHz WAV stream (300 ms = 14400 frames)
    let wav_bytes = build_test_6ch_wav_48k(14_400);
    let wav_for_get = wav_bytes.clone();
    let jf_app = Router::new().route(
        "/Audio/e2e/stream",
        get(move |req: axum::extract::Request| {
            let data = wav_for_get.clone();
            async move {
                let tok = req
                    .headers()
                    .get("X-Emby-Token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if tok != "e2e-jf-token" {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                if let Some(range) = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()) {
                    if let Some(spec) = range.strip_prefix("bytes=") {
                        let mut parts = spec.split('-');
                        let start: usize = parts.next().unwrap_or("0").parse().unwrap_or(0);
                        let end: usize = parts
                            .next()
                            .unwrap_or("0")
                            .parse()
                            .unwrap_or(data.len() - 1)
                            .min(data.len() - 1);
                        return (StatusCode::PARTIAL_CONTENT, data[start..=end].to_vec())
                            .into_response();
                    }
                }
                (StatusCode::OK, data).into_response()
            }
        }),
    );
    let jf_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jf_addr = jf_listener.local_addr().unwrap();
    let jf_task = tokio::spawn(async move {
        let _ = axum::serve(jf_listener, jf_app).await;
    });

    // 3. Start live Sendspin Noise KKpsk2 TCP server
    let sendspin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sendspin_addr = sendspin_listener.local_addr().unwrap();
    let live_hub = SendspinLiveHub::new();
    let heartbeats_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hb_counter = heartbeats_seen.clone();
    let server_task = spawn_sendspin_tcp_server(
        sendspin_listener,
        persisted_keys,
        live_hub.clone(),
        Arc::new(move |_cid, _skew, _underruns| {
            hb_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }),
    );

    // 4. Connect real spatialfin-sink Noise KKpsk2 client
    let jitter = Arc::new(Mutex::new(SinkJitterBuffer::new(4, 1_000)));
    let clock = Arc::new(Mutex::new(SinkClockFilter::default()));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let sink_jitter = jitter.clone();
    let sink_clock = clock.clone();
    let sink_psk = psk_cfg.clone();
    let sink_task = tokio::spawn(async move {
        let _ = run_noise_sink_client(
            sendspin_addr,
            &sink_psk,
            4,
            sink_jitter,
            sink_clock,
            shutdown_rx,
        )
        .await;
    });

    // Wait for Noise KKpsk2 handshake & registration
    let deadline = Instant::now() + Duration::from_secs(3);
    while live_hub.connected_peer_count() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(live_hub.connected_peer_count(), 1, "spatialfin-sink failed to complete Noise KKpsk2 handshake");

    // 5. Launch real session pipeline: Mock Jellyfin -> IdentityBedRenderer -> TheaterDspEngine -> Noise TCP -> sink
    let now_avr = clock_boottime_us();
    let pipeline = spawn_session_pipeline(PipelineLaunchParams {
        room_id: "e2e-room".to_string(),
        session_id: "e2e-session".to_string(),
        barrier_seq: 1,
        pipeline_epoch: 1,
        stream_url: format!("http://{}/Audio/e2e/stream", jf_addr),
        jellyfin_token: Some(RedactedSecret::new("e2e-jf-token".to_string())),
        audio_stream_index: 0,
        source_codec: "pcm_s16le".to_string(),
        start_pts_us: 0,
        t_dac_0_avr_us: now_avr + 100_000,
        t_play_avr_us: now_avr + 200_000,
        sendspin_buffer_us: 600_000,
        room_profile: default_room_profile("E2E Room"),
        eq_profile: RoomEqProfile::default(),
        max_safe_volume: 0.9,
        master_volume: 0.8,
        muted: false,
        eq_bypass: false,
        ssrf_policy: SsrfPolicy {
            self_listen_port: 1984,
            allow_loopback_jellyfin: true,
            allowed_origins: vec![],
        },
        live_hub: live_hub.clone(),
        live_control: None,
        live_renderer: None,
        shared_drift: None,
        visualizer_frame: None,
        disable_eac3_joc: false,
        preopened_source: None,
        hdmi_route: spatialfin_avr::hdmi_routing::HdmiRouteMode::LpcmDsp,
        effective_bitstream_hw_delay_us: 0,
        actual_preroll_us: 0,
        max_air_flight_us: 9_000,
        allow_discrete_edits: false,
        force_fallback_flag: None,
        local_alsa_handle: None,
        rt_handle: Some(tokio::runtime::Handle::current()),
        health_tracker: Some(Arc::new(spatialfin_avr::runtime::PipelineHealthTracker::new(1, 1))),
        auto_sync_tap: None,
    });

    // Wait for decrypted 4-ch PCM frames to populate SinkJitterBuffer
    let recv_deadline = Instant::now() + Duration::from_secs(3);
    while jitter.lock().unwrap().buffered_frames() < 1920 && Instant::now() < recv_deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let received_frames = jitter.lock().unwrap().buffered_frames();
    assert!(
        received_frames >= 1920,
        "Expected >= 1920 decrypted 4-ch frames at spatialfin-sink, got {}",
        received_frames
    );

    // Confirm audio is non-silent (real DSP signal flowed end-to-end past limiter + HW alignment + fade-in)
    let sample_window = jitter.lock().unwrap().pop_frames(1920);
    let peak = sample_window.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    assert!(peak > 0.01, "Expected non-silent decrypted PCM peak, got {}", peak);

    // 6. Stop pipeline and broadcast StreamClear -> sink buffer must flush to 0 within < 50 ms
    pipeline.stop();
    let clear_start = Instant::now();
    live_hub.broadcast_stream_clear();
    let clear_deadline = Instant::now() + Duration::from_millis(500);
    while jitter.lock().unwrap().buffered_frames() > 0 && Instant::now() < clear_deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(jitter.lock().unwrap().buffered_frames(), 0, "StreamClear did not flush sink jitter buffer");
    assert!(
        clear_start.elapsed() < Duration::from_millis(150),
        "StreamClear took too long: {:?}",
        clear_start.elapsed()
    );
    assert!(heartbeats_seen.load(std::sync::atomic::Ordering::SeqCst) >= 1);

    let _ = shutdown_tx.send(true);
    let _ = sink_task.await;
    server_task.abort();
    jf_task.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
