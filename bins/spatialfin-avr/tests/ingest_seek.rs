use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::RedactedSecret;
use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use spatialfin_avr::ingest::{
    decide_seek_action, resample_interleaved_to_48k, HttpRangeIngestClient, RangeReaderConfig,
    SeekAction, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
};

#[test]
fn seek_action_prefers_forward_drain_within_threshold_and_range_outside() {
    assert_eq!(
        decide_seek_action(1000, 1000, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES),
        SeekAction::NoOp
    );
    assert_eq!(
        decide_seek_action(1000, 1000 + 64 * 1024, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES),
        SeekAction::ForwardDrain(64 * 1024)
    );
    assert_eq!(
        decide_seek_action(1000, 1000 + 512 * 1024, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES),
        SeekAction::RangeRequest(1000 + 512 * 1024)
    );
    assert_eq!(
        decide_seek_action(10_000, 500, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES),
        SeekAction::RangeRequest(500)
    );
}

#[test]
fn inbound_asrc_resamples_44100_to_48000() {
    // 100 ms stereo 44.1 kHz sine wave
    let in_frames = 4410;
    let mut stereo = Vec::with_capacity(in_frames * 2);
    for i in 0..in_frames {
        let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44_100.0).sin() * 0.5;
        stereo.push(s);
        stereo.push(s);
    }
    let out = resample_interleaved_to_48k(&stereo, 2, 44_100).unwrap();
    let out_frames = out.len() / 2;
    assert!(
        (4500..=5200).contains(&out_frames),
        "Expected ~4800 frames at 48 kHz, got {}",
        out_frames
    );
}

#[tokio::test]
async fn http_range_ingest_sends_x_emby_token_reads_ranges_and_rejects_redirects() {
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let payload_for_get = payload.clone();

    let app = Router::new()
        .route(
            "/Audio/test/stream",
            get(move |req: Request| {
                let data = payload_for_get.clone();
                async move {
                    let tok = req
                        .headers()
                        .get("X-Emby-Token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if tok != "jf-secret-xyz" {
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
        )
        .route(
            "/redirect",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "http://169.254.169.254/")]) }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ssrf = SsrfPolicy {
        self_listen_port: 1984,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    // Valid range read with X-Emby-Token
    let mut reader = HttpRangeIngestClient::connect(RangeReaderConfig {
        url: format!("http://{}/Audio/test/stream", addr),
        jellyfin_token: Some(RedactedSecret::new("jf-secret-xyz".to_string())),
        skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
        ssrf_policy: ssrf.clone(),
    })
    .await
    .unwrap();

    let chunk = reader.read_range(100, 64).await.unwrap();
    assert_eq!(chunk, payload[100..164]);
    assert_eq!(reader.current_offset, 164);

    // 3xx redirect must be rejected outright
    let redir_err = HttpRangeIngestClient::connect(RangeReaderConfig {
        url: format!("http://{}/redirect", addr),
        jellyfin_token: None,
        skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
        ssrf_policy: ssrf,
    })
    .await;
    assert!(redir_err.is_err());

    server.abort();
}
