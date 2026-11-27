#![cfg(feature = "ffmpeg-native")]

use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{RedactedSecret, BUS_SAMPLE_RATE_HZ};
use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use hound::{SampleFormat, WavSpec, WavWriter};
use spatialfin_avr::ingest::{
    open_audio_source_stream_blocking, RangeReaderConfig, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
};
use std::io::Cursor;

fn build_wav_bytes(sample_rate: u32, channels: u16, frames: usize) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    let spec = WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer = WavWriter::new(&mut cursor, spec).unwrap();
    for f in 0..frames {
        let s = (2.0 * std::f32::consts::PI * 440.0 * f as f32 / sample_rate as f32).sin();
        let val = (s * 16_000.0) as i16;
        for _ in 0..channels {
            writer.write_sample(val).unwrap();
        }
    }
    writer.finalize().unwrap();
    cursor.into_inner()
}

#[test]
fn ffmpeg_native_custom_avio_decodes_resamples_and_seeks_without_redirects() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // Serve 44.1 kHz 5.1 stream over HTTP Range + test redirect rejection
    let media_bytes = build_wav_bytes(44_100, 6, 44_100);
    let media_ref = media_bytes.clone();

    let (addr, server_handle) = rt.block_on(async move {
        let app = Router::new()
            .route(
                "/Audio/test/stream",
                get(move |req: Request| {
                    let data = media_ref.clone();
                    async move {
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
                                if start <= end && start < data.len() {
                                    return (
                                        StatusCode::PARTIAL_CONTENT,
                                        [(header::CONTENT_LENGTH, (end - start + 1).to_string())],
                                        data[start..=end].to_vec(),
                                    )
                                        .into_response();
                                }
                            }
                        }
                        (
                            StatusCode::OK,
                            [(header::CONTENT_LENGTH, data.len().to_string())],
                            data,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/redirect",
                get(|| async { (StatusCode::FOUND, [(header::LOCATION, "http://127.0.0.1:80/")]) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let h = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, h)
    });

    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    // Redirect rejected
    assert!(open_audio_source_stream_blocking(
        RangeReaderConfig {
            url: format!("http://{}/redirect", addr),
            jellyfin_token: None,
            skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
            ssrf_policy: ssrf.clone(),
        },
        "pcm".to_string(),
        0,
        0,
        rt.handle().clone(),
    )
    .is_err());

    // Seek to 250 ms and stream continuously to EOF
    let mut dec = open_audio_source_stream_blocking(
        RangeReaderConfig {
            url: format!("http://{}/Audio/test/stream", addr),
            jellyfin_token: Some(RedactedSecret::new("tok".to_string())),
            skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
            ssrf_policy: ssrf,
        },
        "pcm".to_string(),
        0,
        250_000,
        rt.handle().clone(),
    )
    .unwrap();

    let mut total_frames = 0usize;
    let mut peak = 0.0_f32;
    while let Some(chunk) = dec.next_chunk_48k().unwrap() {
        assert_eq!(chunk.sample_rate_hz, BUS_SAMPLE_RATE_HZ);
        assert_eq!(chunk.channels, 6);
        total_frames += chunk.interleaved_48k.len() / 6;
        for &s in &chunk.interleaved_48k {
            peak = peak.max(s.abs());
        }
    }
    // Remainder of 1.0 s audio after 0.25 s seek -> ~0.75 s = ~36,000 frames at 48 kHz
    assert!(
        (28_000..=40_000).contains(&total_frames),
        "Expected ~36000 frames after 250 ms seek, got {}",
        total_frames
    );
    assert!(peak > 0.2, "Expected non-silent decoded signal, peak={}", peak);

    rt.block_on(async {
        server_handle.abort();
    });
}
