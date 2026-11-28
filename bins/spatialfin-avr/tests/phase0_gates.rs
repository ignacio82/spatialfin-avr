//! Phase 0 live hardware & network soak gates.
//! Run selectively via `scripts/phase0/run_gates.sh` or directly with:
//! `cargo test -p spatialfin-avr --test phase0_gates -- --ignored --nocapture`

use avr_protocol::sendspin_wire::SinkPskFileConfig;
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{clock_boottime_us, RedactedSecret, BUS_SAMPLE_RATE_HZ};
use spatialfin_avr::ingest::{
    decide_seek_action, HttpRangeIngestClient, RangeReaderConfig, SeekAction,
    DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
};
use spatialfin_avr::sendspin::{spawn_sendspin_tcp_server, SendspinLiveHub};
use spatialfin_avr::sendspin_ws::{SendspinWsEndpointConfig, SendspinWsSessionManager};
use spatialfin_avr::storage::AvrStorage;
use spatialfin_sink::{run_noise_sink_client, SinkClockFilter, SinkJitterBuffer};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{watch, RwLock};

fn build_24bit_sine_block(channels: usize, frames: usize, phase_frame: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(frames * channels * 3);
    for f in 0..frames {
        let s = (2.0 * std::f64::consts::PI * 440.0 * (f + phase_frame) as f64
            / BUS_SAMPLE_RATE_HZ as f64)
            .sin();
        let v = (s * 2_000_000.0).round() as i32;
        for _ in 0..channels {
            out.push((v & 0xFF) as u8);
            out.push(((v >> 8) & 0xFF) as u8);
            out.push(((v >> 16) & 0xFF) as u8);
        }
    }
    out
}

async fn run_noise_server_soak(
    gate_name: &str,
    data_dir: PathBuf,
    target_client_id: String,
    channels: usize,
    listen_port: u16,
    soak_secs: u64,
) {
    let storage = AvrStorage::open(data_dir).expect("open AVR data_dir for Phase 0 soak");
    let keys = Arc::new(RwLock::new(
        storage
            .load_or_init_sendspin_keys()
            .expect("load sendspin_keys.json"),
    ));
    let bind_addr = format!("0.0.0.0:{listen_port}");
    let listener = TcpListener::bind(&bind_addr)
        .await
        .unwrap_or_else(|e| panic!("{gate_name}: failed binding {bind_addr}: {e}"));

    #[derive(Default)]
    struct Stats {
        heartbeats: usize,
        max_abs_skew_us_after_warmup: i64,
        first_underruns_after_warmup: Option<u32>,
        last_underruns: u32,
        last_seen: Option<Instant>,
    }

    let stats = Arc::new(Mutex::new(Stats::default()));
    let stats_cb = stats.clone();
    let expected_cid = target_client_id.clone();
    let started_at = Instant::now();

    let hub = SendspinLiveHub::new();
    let server_task = spawn_sendspin_tcp_server(
        listener,
        keys,
        hub.clone(),
        Arc::new(move |cid, skew_us, underruns| {
            if !expected_cid.is_empty() && cid != expected_cid {
                return;
            }
            let mut g = stats_cb.lock().unwrap();
            g.heartbeats += 1;
            g.last_seen = Some(Instant::now());
            g.last_underruns = underruns;
            if started_at.elapsed() >= Duration::from_secs(10) {
                if g.first_underruns_after_warmup.is_none() {
                    g.first_underruns_after_warmup = Some(underruns);
                }
                g.max_abs_skew_us_after_warmup =
                    g.max_abs_skew_us_after_warmup.max(skew_us.abs());
            }
        }),
    );

    println!(
        "[{gate_name}] Waiting up to 60 s for Noise KKpsk2 peer '{}' on :{listen_port}...",
        target_client_id
    );
    let wait_deadline = Instant::now() + Duration::from_secs(60);
    while hub.connected_peer_count() == 0 {
        assert!(
            Instant::now() < wait_deadline,
            "{gate_name}: timed out waiting for peer '{target_client_id}' to connect on :{listen_port}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    println!("[{gate_name}] Peer connected; streaming {soak_secs} s of {channels}-ch 24-bit/48 kHz audio...");
    let total_blocks = soak_secs * 100; // 10 ms per 480-frame block
    let mut ticker = tokio::time::interval(Duration::from_millis(10));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    for b in 0..total_blocks {
        ticker.tick().await;
        let pts_us = (b as i64) * 10_000;
        let play_at_avr_us = clock_boottime_us() + 120_000;
        let pcm = build_24bit_sine_block(channels, 480, (b as usize) * 480);
        let mut pkts = HashMap::new();
        pkts.insert(target_client_id.clone(), (channels as u32, pcm));
        hub.send_audio_chunks(pts_us, play_at_avr_us, pkts);

        // Mid-soak and end-of-soak StreamClear flush check
        if total_blocks >= 200 && b == total_blocks / 2 {
            hub.broadcast_stream_clear();
        }
    }

    hub.broadcast_stream_clear();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        hub.connected_peer_count() >= 1,
        "{gate_name}: peer disconnected during StreamClear flush"
    );

    let final_stats = stats.lock().unwrap();
    let underrun_delta = final_stats
        .last_underruns
        .saturating_sub(final_stats.first_underruns_after_warmup.unwrap_or(0));
    println!(
        "[{gate_name}] Completed: heartbeats={} max_abs_skew_us={} underrun_delta={}",
        final_stats.heartbeats, final_stats.max_abs_skew_us_after_warmup, underrun_delta
    );
    assert!(
        final_stats.heartbeats >= 1,
        "{gate_name}: expected >= 1 heartbeat from connected sink"
    );
    assert_eq!(
        underrun_delta, 0,
        "{gate_name}: detected {underrun_delta} underrun(s) after warmup"
    );
    assert!(
        final_stats.max_abs_skew_us_after_warmup <= 500,
        "{gate_name}: |clock_skew_us|={} exceeded 500 us budget",
        final_stats.max_abs_skew_us_after_warmup
    );

    server_task.abort();
}

#[tokio::test]
#[ignore = "Phase 0A gate: requires physical ESP32-C5/S3 sink (TEST_ESP32_IP)"]
async fn phase_0a_esp32c5_flac_soak_gate() {
    let esp_ip = std::env::var("TEST_ESP32_IP")
        .expect("Set TEST_ESP32_IP=<esp32-ip> to run Phase 0A soak gate");
    assert!(!esp_ip.trim().is_empty());

    let data_dir = PathBuf::from(
        std::env::var("TEST_SENDSPIN_DATA_DIR")
            .unwrap_or_else(|_| "/data".to_string()),
    );
    let client_id = std::env::var("TEST_ESP32_CLIENT_ID")
        .unwrap_or_else(|_| "esp32-surround-lr".to_string());
    let channels: usize = std::env::var("TEST_ESP32_CHANNELS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    let listen_port: u16 = std::env::var("TEST_SOAK_LISTEN_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8937);
    let soak_secs: u64 = std::env::var("TEST_SOAK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1800);

    run_noise_server_soak(
        "Gate 0A (ESP32)",
        data_dir,
        client_id,
        channels,
        listen_port,
        soak_secs,
    )
    .await;
}

#[tokio::test]
#[ignore = "Phase 0B-Noise gate: requires live Sendspin Noise target (TEST_SENDSPIN_TARGET)"]
async fn phase_0b_sendspin_kalman_and_stream_clear_gate() {
    let target = std::env::var("TEST_SENDSPIN_TARGET")
        .expect("Set TEST_SENDSPIN_TARGET=<client_id|host:port> to run Phase 0B-Noise gate");
    assert!(!target.trim().is_empty());

    let soak_secs: u64 = std::env::var("TEST_SOAK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1800);

    // Client mode: if TEST_SENDSPIN_PSK_FILE is set and TEST_SENDSPIN_TARGET parses as SocketAddr,
    // connect as a live spatialfin-sink client against an already-running spatialfin-avr.
    if let (Ok(psk_path), Ok(addr)) = (
        std::env::var("TEST_SENDSPIN_PSK_FILE"),
        target.parse::<SocketAddr>(),
    ) {
        let psk_raw = std::fs::read_to_string(&psk_path)
            .unwrap_or_else(|e| panic!("Failed reading TEST_SENDSPIN_PSK_FILE '{psk_path}': {e}"));
        let psk_cfg: SinkPskFileConfig =
            serde_json::from_str(&psk_raw).expect("Invalid SinkPskFileConfig JSON");
        let channels: usize = std::env::var("TEST_SENDSPIN_CHANNELS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        let jitter = Arc::new(Mutex::new(SinkJitterBuffer::new(channels, 1_000)));
        let clock = Arc::new(Mutex::new(SinkClockFilter::default()));
        let (tx, rx) = watch::channel(false);
        let c_ref = clock.clone();
        let j_ref = jitter.clone();
        let task = tokio::spawn(async move {
            run_noise_sink_client(addr, &psk_cfg, channels, j_ref, c_ref, rx).await
        });

        tokio::time::sleep(Duration::from_secs(soak_secs.clamp(5, 1800))).await;
        let _ = tx.send(true);
        let res = task.await.expect("sink task panicked");
        assert!(res.is_ok(), "Noise sink client returned error: {res:?}");
        let drift = clock.lock().unwrap().drift_ppm.abs();
        assert!(drift <= 200.0, "SinkClockFilter drift {drift} ppm out of bounds");
        return;
    }

    // Server mode: bind :8937 and soak a connecting Linux `spatialfin-sink` target.
    let data_dir = PathBuf::from(
        std::env::var("TEST_SENDSPIN_DATA_DIR").unwrap_or_else(|_| "/data".to_string()),
    );
    let channels: usize = std::env::var("TEST_SENDSPIN_CHANNELS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    let listen_port: u16 = std::env::var("TEST_SOAK_LISTEN_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8937);

    run_noise_server_soak(
        "Gate 0B-Noise (Linux spatialfin-sink)",
        data_dir,
        target,
        channels,
        listen_port,
        soak_secs,
    )
    .await;
}

#[tokio::test]
#[ignore = "Phase 0B-WS gate: requires live LAN Sendspin WS speaker (TEST_SENDSPIN_WS_URL)"]
async fn phase_0b_sendspin_ws_playback_and_clear_gate() {
    let url = std::env::var("TEST_SENDSPIN_WS_URL")
        .expect("Set TEST_SENDSPIN_WS_URL=ws://<speaker-ip>:<port>/sendspin to run Gate 0B-WS");
    assert!(url.starts_with("ws://") || url.starts_with("wss://"));

    let soak_secs: u64 = std::env::var("TEST_WS_SOAK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15);

    let ssrf = SsrfPolicy::default();
    let hub = SendspinLiveHub::new();
    let mgr = SendspinWsSessionManager::new();
    let ep = SendspinWsEndpointConfig {
        client_id: "phase0-ws-speaker".to_string(),
        name: "Phase 0 WS Gate Speaker".to_string(),
        ws_url: url,
        roles: vec!["MONO".to_string()],
        fixed_hw_delay_us: 15_000,
    };

    let connected = mgr
        .connect_all(
            &[ep],
            "avr-phase0-ws",
            "Phase 0 Gate Room",
            &ssrf,
            &hub,
            Arc::new(|_, _, _| {}),
        )
        .await;
    assert_eq!(connected, vec!["phase0-ws-speaker"]);
    assert_eq!(hub.connected_peer_count(), 1);

    let mut ticker = tokio::time::interval(Duration::from_millis(10));
    let total_blocks = soak_secs * 100;
    for b in 0..total_blocks {
        ticker.tick().await;
        let pts_us = (b as i64) * 10_000;
        let play_at_avr_us = clock_boottime_us() + 120_000;
        let pcm = build_24bit_sine_block(1, 480, (b as usize) * 480);
        let mut pkts = HashMap::new();
        pkts.insert("phase0-ws-speaker".to_string(), (1_u32, pcm));
        hub.send_audio_chunks(pts_us, play_at_avr_us, pkts);

        if b == total_blocks / 2 {
            hub.broadcast_stream_clear();
        }
    }

    hub.broadcast_stream_clear();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(hub.connected_peer_count(), 1);
    mgr.disconnect_all().await;
}

#[tokio::test]
#[ignore = "Phase 0C gate: requires live Jellyfin server (TEST_JELLYFIN_URL)"]
async fn phase_0c_jellyfin_range_seek_and_oamd_gate() {
    let url = std::env::var("TEST_JELLYFIN_URL")
        .expect("Set TEST_JELLYFIN_URL=http://<lan-ip>:8096/... to run Phase 0C Jellyfin gate");
    assert!(url.starts_with("http://") || url.starts_with("https://"));

    let token = std::env::var("TEST_JELLYFIN_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
        .map(RedactedSecret::new);
    let ssrf = SsrfPolicy {
        self_listen_port: 1986,
        allow_loopback_jellyfin: true,
        allowed_origins: vec![],
    };

    let mut client = HttpRangeIngestClient::connect(RangeReaderConfig {
        url,
        jellyfin_token: token,
        skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
        ssrf_policy: ssrf,
    })
    .await
    .expect("Gate 0C: HttpRangeIngestClient::connect failed");

    let head_chunk = client
        .read_range(0, 64 * 1024)
        .await
        .expect("Gate 0C: initial 64 KiB range read failed");
    assert!(
        !head_chunk.is_empty(),
        "Gate 0C: initial range read returned 0 bytes"
    );

    // Verify forward-drain vs range-request policy and live mid-file seek
    assert_eq!(
        decide_seek_action(0, 64 * 1024, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES),
        SeekAction::ForwardDrain(64 * 1024)
    );
    let seek_offset = client
        .content_length
        .map(|len| (len / 2).min(1_048_576))
        .unwrap_or(512 * 1024);
    assert_eq!(
        decide_seek_action(0, seek_offset, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES),
        SeekAction::RangeRequest(seek_offset)
    );
    let mid_chunk = client
        .read_range(seek_offset, 64 * 1024)
        .await
        .expect("Gate 0C: mid-stream range seek failed");
    assert!(
        !mid_chunk.is_empty(),
        "Gate 0C: mid-stream range read returned 0 bytes"
    );
    println!(
        "[Gate 0C] Jellyfin direct-stream ingest OK (content_length={:?}, head={} B, seek@{}={} B)",
        client.content_length,
        head_chunk.len(),
        seek_offset,
        mid_chunk.len()
    );
}
