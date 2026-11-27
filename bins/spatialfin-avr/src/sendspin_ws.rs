use crate::sendspin::SendspinLiveHub;
use avr_protocol::clock_boottime_us;
use avr_protocol::sendspin_wire::SendspinWireFrame;
use avr_protocol::ssrf::{validate_resolved_ip, SsrfPolicy};
use avr_protocol::BUS_SAMPLE_RATE_HZ;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use url::Url;

pub const DEFAULT_WS_FIXED_HW_DELAY_US: i64 = 15_000;

fn default_ws_hw_delay_us() -> i64 {
    DEFAULT_WS_FIXED_HW_DELAY_US
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SendspinWsEndpointConfig {
    pub client_id: String,
    pub name: String,
    pub ws_url: String,
    pub roles: Vec<String>,
    #[serde(default = "default_ws_hw_delay_us")]
    pub fixed_hw_delay_us: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedAudioFormat {
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub bit_depth: u32,
    pub player_role: String,
}

#[derive(Debug, Clone)]
struct CandidateFormat {
    codec: String,
    sample_rate: u32,
    channels: u32,
    bit_depth: u32,
}

/// Validates a downstream Sendspin WS URL against the LAN-only SSRF policy before dialing.
pub async fn validate_ws_target_url(
    raw_url: &str,
    ssrf_policy: &SsrfPolicy,
) -> Result<Url, String> {
    if raw_url.contains('\r') || raw_url.contains('\n') || raw_url.contains('\0') {
        return Err("url_rejected: WS URL contains control characters".to_string());
    }
    let parsed = Url::parse(raw_url).map_err(|e| format!("url_rejected: invalid WS URL: {e}"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "ws" && scheme != "wss" {
        return Err(format!("url_rejected: expected ws:// or wss:// scheme, got '{scheme}'"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("url_rejected: WS URL must not contain credentials".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "url_rejected: WS URL missing host".to_string())?;
    let port = parsed
        .port()
        .unwrap_or_else(|| if scheme == "wss" { 443 } else { 8928 });
    let host_clean = host.trim_start_matches('[').trim_end_matches(']');

    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        validate_resolved_ip(ip, port, ssrf_policy, false)
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        return Ok(parsed);
    }

    let resolved: Vec<_> = tokio::net::lookup_host((host_clean, port))
        .await
        .map_err(|e| format!("url_rejected: DNS lookup failed for {host_clean}: {e}"))?
        .collect();
    if resolved.is_empty() {
        return Err(format!("url_rejected: DNS returned no addresses for {host_clean}"));
    }
    for addr in resolved {
        validate_resolved_ip(addr.ip(), port, ssrf_policy, false)
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
    }
    Ok(parsed)
}

/// Optional `_sendspin._tcp.local.` mDNS resolver for dynamic LAN IPs (`mdns://<client_id>` or fallback).
pub async fn resolve_sendspin_mdns_url(client_id_or_name: &str) -> Option<String> {
    let target = client_id_or_name.to_ascii_lowercase();
    tokio::task::spawn_blocking(move || {
        let daemon = ServiceDaemon::new().ok()?;
        let rx = daemon.browse("_sendspin._tcp.local.").ok()?;
        let deadline = Instant::now() + Duration::from_millis(1_500);
        let mut found: Option<String> = None;
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(rem) {
                Ok(ServiceEvent::ServiceResolved(info)) => {
                    let fullname_lc = info.get_fullname().to_ascii_lowercase();
                    let friendly_lc = info
                        .get_properties()
                        .get_property_val_str("name")
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if fullname_lc.contains(&target) || (!friendly_lc.is_empty() && friendly_lc == target) {
                        if let Some(v4) = info.get_addresses_v4().into_iter().next() {
                            let path = info
                                .get_properties()
                                .get_property_val_str("path")
                                .unwrap_or("/sendspin");
                            let norm_path = if path.starts_with('/') {
                                path.to_string()
                            } else {
                                format!("/{path}")
                            };
                            found = Some(format!("ws://{}:{}{}", v4, info.get_port(), norm_path));
                            break;
                        }
                    }
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        let _ = daemon.shutdown();
        found
    })
    .await
    .ok()
    .flatten()
}

/// Parses a `client/hello` payload and negotiates the optimal 48 kHz format (`pcm` or `flac`)
/// for `desired_channels`.
pub fn negotiate_sendspin_format(
    payload: &Value,
    desired_channels: u32,
) -> NegotiatedAudioFormat {
    let desired = desired_channels.clamp(1, 2);
    let supported_roles: Vec<String> = payload
        .get("supported_roles")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let player_role = if supported_roles.iter().any(|r| r == "player@v1") {
        "player@v1".to_string()
    } else if supported_roles.iter().any(|r| r == "player") {
        "player".to_string()
    } else {
        "player@v1".to_string()
    };

    let player_support = payload
        .get("player@v1_support")
        .or_else(|| payload.get("player_support"));
    let mut candidates = Vec::new();
    if let Some(arr) = player_support
        .and_then(|ps| ps.get("supported_formats"))
        .and_then(|v| v.as_array())
    {
        for entry in arr {
            let Some(codec) = entry.get("codec").and_then(|v| v.as_str()) else {
                continue;
            };
            let sample_rate = entry
                .get("sample_rate")
                .and_then(|v| v.as_u64())
                .unwrap_or(BUS_SAMPLE_RATE_HZ as u64) as u32;
            let channels = entry.get("channels").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
            let bit_depth = entry.get("bit_depth").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
            if sample_rate == BUS_SAMPLE_RATE_HZ {
                candidates.push(CandidateFormat {
                    codec: codec.to_ascii_lowercase(),
                    sample_rate,
                    channels,
                    bit_depth,
                });
            }
        }
    }

    let find_best = |codec: &str, ch: u32, depth: u32| -> Option<NegotiatedAudioFormat> {
        candidates
            .iter()
            .find(|c| c.codec == codec && c.channels == ch && c.bit_depth == depth)
            .map(|c| NegotiatedAudioFormat {
                codec: c.codec.clone(),
                sample_rate: c.sample_rate,
                channels: c.channels,
                bit_depth: c.bit_depth,
                player_role: player_role.clone(),
            })
    };

    // Priority: exact-channel PCM -> stereo PCM (mono duplicates cleanly) -> FLAC -> PCM16 fallback
    for depth in [24, 16] {
        if let Some(fmt) = find_best("pcm", desired, depth) {
            return fmt;
        }
    }
    if desired == 1 {
        for depth in [24, 16] {
            if let Some(fmt) = find_best("pcm", 2, depth) {
                return fmt;
            }
        }
    }
    for ch in [desired, 2] {
        for depth in [24, 16] {
            if let Some(fmt) = find_best("flac", ch, depth) {
                return fmt;
            }
        }
    }

    NegotiatedAudioFormat {
        codec: "pcm".to_string(),
        sample_rate: BUS_SAMPLE_RATE_HZ,
        channels: desired,
        bit_depth: 16,
        player_role,
    }
}

/// Converts interleaved 24-bit `s24le` audio to the speaker's negotiated `s16le`/`s24le` PCM or FLAC
/// payload, automatically duplicating mono onto 2-channel speakers when negotiated `channels == 2`.
pub fn encode_audio_payload_for_format(
    pcm_s24le: &[u8],
    src_channels: u32,
    fmt: &NegotiatedAudioFormat,
) -> Result<Vec<u8>, String> {
    let src_ch = src_channels.max(1) as usize;
    let dst_ch = fmt.channels.max(1) as usize;
    let frame_bytes_src = src_ch * 3;
    let frames = pcm_s24le.len() / frame_bytes_src;

    let read_sample_i32 = |f: usize, dst_c: usize| -> i32 {
        let src_c = if dst_c < src_ch { dst_c } else { 0 };
        let off = (f * src_ch + src_c) * 3;
        let b0 = pcm_s24le[off] as u32;
        let b1 = pcm_s24le[off + 1] as u32;
        let b2 = pcm_s24le[off + 2] as u32;
        let mut v = b0 | (b1 << 8) | (b2 << 16);
        if (v & 0x0080_0000) != 0 {
            v |= 0xFF00_0000;
        }
        v as i32 // signed 24-bit value in [-8388608, 8388607]
    };

    if fmt.codec == "flac" {
        let mut samples_i32 = Vec::with_capacity(frames * dst_ch);
        let shift = if fmt.bit_depth <= 16 { 8 } else { 0 };
        for f in 0..frames {
            for c in 0..dst_ch {
                samples_i32.push(read_sample_i32(f, c) >> shift);
            }
        }
        let bits = if fmt.bit_depth <= 16 { 16 } else { 24 };
        use flacenc::error::Verify;
        let cfg = flacenc::config::Encoder::default()
            .into_verified()
            .map_err(|(_, e)| format!("flacenc config verify error: {e:?}"))?;
        let source = flacenc::source::MemSource::from_samples(
            &samples_i32,
            dst_ch,
            bits,
            fmt.sample_rate as usize,
        );
        let stream = flacenc::encode_with_fixed_block_size(&cfg, source, frames.max(16))
            .map_err(|e| format!("flacenc encode error: {e:?}"))?;
        let mut sink = flacenc::bitsink::ByteSink::new();
        flacenc::component::BitRepr::write(&stream, &mut sink)
            .map_err(|e| format!("flacenc bitstream write error: {e:?}"))?;
        let full = sink.into_inner();
        // Strip 4-byte 'fLaC' + 38-byte STREAMINFO metadata block if present so raw frames stream cleanly
        let header_skip = if full.len() > 42 && &full[0..4] == b"fLaC" {
            42
        } else {
            0
        };
        return Ok(full[header_skip..].to_vec());
    }

    // Default / Priority 1: Raw interleaved PCM (`s16le` or `s24le`)
    if fmt.bit_depth <= 16 {
        let mut out = Vec::with_capacity(frames * dst_ch * 2);
        for f in 0..frames {
            for c in 0..dst_ch {
                let s24 = read_sample_i32(f, c);
                let s16 = (s24 >> 8).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                out.extend_from_slice(&s16.to_le_bytes());
            }
        }
        Ok(out)
    } else {
        let mut out = Vec::with_capacity(frames * dst_ch * 3);
        for f in 0..frames {
            for c in 0..dst_ch {
                let s24 = read_sample_i32(f, c);
                out.push((s24 & 0xFF) as u8);
                out.push(((s24 >> 8) & 0xFF) as u8);
                out.push(((s24 >> 16) & 0xFF) as u8);
            }
        }
        Ok(out)
    }
}

/// Builds a minimal 42-byte base64 `fLaC` + `STREAMINFO` `codec_header` for Sendspin `stream/start`.
fn build_flac_streaminfo_header_b64(sample_rate: u32, channels: u32, bit_depth: u32) -> String {
    let mut hdr = Vec::with_capacity(42);
    hdr.extend_from_slice(b"fLaC");
    // Metadata block header: last-metadata-block=1, type=0 (STREAMINFO), length=34
    hdr.extend_from_slice(&[0x80, 0x00, 0x00, 34]);
    let min_block: u16 = 480;
    let max_block: u16 = 4096;
    hdr.extend_from_slice(&min_block.to_be_bytes());
    hdr.extend_from_slice(&max_block.to_be_bytes());
    hdr.extend_from_slice(&[0, 0, 0]); // min frame size unknown
    hdr.extend_from_slice(&[0, 0, 0]); // max frame size unknown
    // 20 bits sample_rate | 3 bits (channels - 1) | 5 bits (bps - 1) | 36 bits total_samples=0
    let sr_20 = (sample_rate & 0xF_FFFF) as u64;
    let ch_3 = ((channels.saturating_sub(1)) & 0x7) as u64;
    let bps_5 = ((bit_depth.saturating_sub(1)) & 0x1F) as u64;
    let packed: u64 = (sr_20 << 44) | (ch_3 << 41) | (bps_5 << 36);
    hdr.extend_from_slice(&packed.to_be_bytes());
    hdr.extend_from_slice(&[0u8; 16]); // MD5
    base64::engine::general_purpose::STANDARD.encode(hdr)
}

struct ActiveWsPeerHandle {
    client_id: String,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

/// Manages on-demand Sendspin 1.0 WebSocket speaker connections across active Theater sessions so
/// speakers return cleanly to Music Assistant / Home Assistant idle ownership between movies.
#[derive(Default)]
pub struct SendspinWsSessionManager {
    active_peers: Mutex<Vec<ActiveWsPeerHandle>>,
}

impl SendspinWsSessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn connect_all(
        &self,
        endpoints: &[SendspinWsEndpointConfig],
        server_id: &str,
        room_name: &str,
        ssrf_policy: &SsrfPolicy,
        hub: &SendspinLiveHub,
        on_heartbeat: Arc<dyn Fn(String, i64, u32) + Send + Sync>,
    ) -> Vec<String> {
        self.disconnect_all().await;
        if endpoints.is_empty() {
            return Vec::new();
        }

        let mut connected_ids = Vec::new();
        let mut handles = Vec::new();
        let mut pending_ready = Vec::new();

        for ep in endpoints {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<bool>();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let ep_clone = ep.clone();
            let sid = server_id.to_string();
            let rname = room_name.to_string();
            let policy = ssrf_policy.clone();
            let hub_ref = hub.clone();
            let hb_cb = on_heartbeat.clone();

            let task = tokio::spawn(async move {
                run_ws_speaker_session(
                    ep_clone,
                    sid,
                    rname,
                    policy,
                    hub_ref,
                    hb_cb,
                    ready_tx,
                    shutdown_rx,
                )
                .await;
            });

            pending_ready.push((ep.client_id.clone(), ready_rx));
            handles.push(ActiveWsPeerHandle {
                client_id: ep.client_id.clone(),
                shutdown_tx,
                task,
            });
        }

        let deadline = tokio::time::Instant::now() + Duration::from_millis(2_850);
        for (client_id, ready_rx) in pending_ready {
            if let Ok(Ok(true)) = tokio::time::timeout_at(deadline, ready_rx).await {
                connected_ids.push(client_id);
            }
        }

        let mut g = self.active_peers.lock().await;
        *g = handles;
        connected_ids
    }

    pub async fn disconnect_all(&self) {
        let handles = {
            let mut g = self.active_peers.lock().await;
            std::mem::take(&mut *g)
        };
        if handles.is_empty() {
            return;
        }
        for h in &handles {
            let _ = h.shutdown_tx.send(true);
        }
        for h in handles {
            let cid = h.client_id.clone();
            if tokio::time::timeout(Duration::from_millis(400), h.task)
                .await
                .is_err()
            {
                warn!("Timed out waiting for Sendspin WS peer {} clean close", cid);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_speaker_session(
    ep: SendspinWsEndpointConfig,
    server_id: String,
    room_name: String,
    ssrf_policy: SsrfPolicy,
    hub: SendspinLiveHub,
    on_heartbeat: Arc<dyn Fn(String, i64, u32) + Send + Sync>,
    ready_tx: tokio::sync::oneshot::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut ready_opt = Some(ready_tx);
    let fail_ready = |opt: &mut Option<tokio::sync::oneshot::Sender<bool>>| {
        if let Some(tx) = opt.take() {
            let _ = tx.send(false);
        }
    };

    let target_url = if ep.ws_url.starts_with("mdns://") {
        let lookup_key = ep.ws_url.trim_start_matches("mdns://");
        let Some(resolved) = resolve_sendspin_mdns_url(lookup_key).await else {
            warn!("Sendspin WS mDNS resolution failed for {}", ep.client_id);
            fail_ready(&mut ready_opt);
            return;
        };
        resolved
    } else {
        ep.ws_url.clone()
    };

    let validated_url = match validate_ws_target_url(&target_url, &ssrf_policy).await {
        Ok(u) => u,
        Err(e) => {
            warn!("Sendspin WS rejected target {} ({}): {}", ep.client_id, target_url, e);
            fail_ready(&mut ready_opt);
            return;
        }
    };

    let connect_started = Instant::now();
    let connect_res = match tokio::time::timeout(
        Duration::from_millis(2_500),
        tokio_tungstenite::connect_async_with_config(validated_url.as_str(), None, true),
    )
    .await
    {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            // Optional mDNS fallback if static IP changed via DHCP
            if let Some(mdns_url) = resolve_sendspin_mdns_url(&ep.client_id).await {
                if let Ok(fallback_url) = validate_ws_target_url(&mdns_url, &ssrf_policy).await {
                    match tokio::time::timeout(
                        Duration::from_millis(1_500),
                        tokio_tungstenite::connect_async_with_config(fallback_url.as_str(), None, true),
                    )
                    .await
                    {
                        Ok(Ok(conn)) => conn,
                        _ => {
                            warn!(
                                "Sendspin WS connect failed for {} ({}) after {}ms: {}",
                                ep.client_id,
                                validated_url,
                                connect_started.elapsed().as_millis(),
                                e
                            );
                            fail_ready(&mut ready_opt);
                            return;
                        }
                    }
                } else {
                    fail_ready(&mut ready_opt);
                    return;
                }
            } else {
                warn!(
                    "Sendspin WS connect failed for {} ({}) after {}ms: {}",
                    ep.client_id,
                    validated_url,
                    connect_started.elapsed().as_millis(),
                    e
                );
                fail_ready(&mut ready_opt);
                return;
            }
        }
        Err(_) => {
            warn!(
                "Sendspin WS connect timeout for {} ({}) after {}ms",
                ep.client_id,
                validated_url,
                connect_started.elapsed().as_millis()
            );
            fail_ready(&mut ready_opt);
            return;
        }
    };

    let (mut ws_stream, _) = connect_res;

    // Step 1: Wait for `client/hello` from speaker
    let desired_ch = ep.roles.len().clamp(1, 2) as u32;
    let negotiated = loop {
        let msg = tokio::time::timeout(Duration::from_millis(1_500), ws_stream.next()).await;
        match msg {
            Ok(Some(Ok(Message::Text(txt)))) => {
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    if val.get("type").and_then(|v| v.as_str()) == Some("client/hello") {
                        let payload = val.get("payload").cloned().unwrap_or(json!({}));
                        info!(
                            "Sendspin WS client/hello from {} ({}): {}",
                            ep.client_id, validated_url, payload
                        );
                        break negotiate_sendspin_format(&payload, desired_ch);
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(p)))) => {
                let _ = ws_stream.send(Message::Pong(p)).await;
            }
            _ => {
                warn!("Sendspin WS {} did not send client/hello in time", ep.client_id);
                fail_ready(&mut ready_opt);
                return;
            }
        }
    };

    // Step 2: Reply with `server/hello` (`connection_reason: "playback"`)
    let server_hello = json!({
        "type": "server/hello",
        "payload": {
            "server_id": server_id,
            "name": room_name,
            "version": 1,
            "active_roles": [negotiated.player_role],
            "connection_reason": "playback"
        }
    });
    if ws_stream
        .send(Message::Text(server_hello.to_string().into()))
        .await
        .is_err()
    {
        fail_ready(&mut ready_opt);
        return;
    }

    info!(
        "Sendspin WS connected: client_id={} url={} elapsed_ms={} format={} {}Hz {}ch {}bit",
        ep.client_id,
        validated_url,
        connect_started.elapsed().as_millis(),
        negotiated.codec,
        negotiated.sample_rate,
        negotiated.channels,
        negotiated.bit_depth
    );

    let (tx, mut rx) = mpsc::channel::<SendspinWireFrame>(128);
    hub.register_peer(ep.client_id.clone(), tx);
    on_heartbeat(ep.client_id.clone(), 0, 0);
    if let Some(tx_ready) = ready_opt.take() {
        let _ = tx_ready.send(true);
    }

    let mut stream_started = false;
    let mut ever_started_stream = false;
    let mut keepalive_tick = tokio::time::interval(Duration::from_millis(200));

    loop {
        tokio::select! {
            _ = keepalive_tick.tick() => {
                // Keep downstream heartbeat fresh while WS session is connected & healthy
                on_heartbeat(ep.client_id.clone(), 0, 0);
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    if ever_started_stream {
                        let end_msg = json!({"type": "stream/end", "payload": {"roles": ["player"]}});
                        let _ = ws_stream.send(Message::Text(end_msg.to_string().into())).await;
                    }
                    let _ = ws_stream.close(None).await;
                    break;
                }
            }
            outbound = rx.recv() => {
                let Some(frame) = outbound else { break };
                match frame {
                    SendspinWireFrame::AudioChunk { play_at_avr_us, channels, pcm_s24le, .. } => {
                        if !stream_started {
                            let mut player_obj = json!({
                                "codec": negotiated.codec,
                                "sample_rate": negotiated.sample_rate,
                                "channels": negotiated.channels,
                                "bit_depth": negotiated.bit_depth,
                            });
                            if negotiated.codec == "flac" {
                                if let Some(map) = player_obj.as_object_mut() {
                                    map.insert(
                                        "codec_header".to_string(),
                                        Value::String(build_flac_streaminfo_header_b64(
                                            negotiated.sample_rate,
                                            negotiated.channels,
                                            negotiated.bit_depth,
                                        )),
                                    );
                                }
                            }
                            let start_msg = json!({
                                "type": "stream/start",
                                "payload": { "player": player_obj }
                            });
                            if ws_stream.send(Message::Text(start_msg.to_string().into())).await.is_err() {
                                break;
                            }
                            stream_started = true;
                            ever_started_stream = true;
                        }
                        if let Ok(encoded) = encode_audio_payload_for_format(&pcm_s24le, channels, &negotiated) {
                            let mut pkt = Vec::with_capacity(9 + encoded.len());
                            pkt.push(0x04_u8);
                            pkt.extend_from_slice(&play_at_avr_us.to_be_bytes());
                            pkt.extend_from_slice(&encoded);
                            if ws_stream.send(Message::Binary(pkt.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    SendspinWireFrame::StreamClear { .. } => {
                        if stream_started {
                            let clr = json!({"type": "stream/clear", "payload": {"roles": ["player"]}});
                            if ws_stream.send(Message::Text(clr.to_string().into())).await.is_err() {
                                break;
                            }
                            stream_started = false;
                        }
                    }
                    _ => {}
                }
            }
            inbound = ws_stream.next() => {
                match inbound {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            match val.get("type").and_then(|v| v.as_str()) {
                                Some("client/time") => {
                                    let rx_us = clock_boottime_us();
                                    let t1 = val
                                        .get("payload")
                                        .and_then(|p| p.get("client_transmitted"))
                                        .and_then(|v| v.as_i64())
                                        .unwrap_or(0);
                                    let tx_us = clock_boottime_us();
                                    let reply = json!({
                                        "type": "server/time",
                                        "payload": {
                                            "client_transmitted": t1,
                                            "server_received": rx_us,
                                            "server_transmitted": tx_us,
                                        }
                                    });
                                    if ws_stream.send(Message::Text(reply.to_string().into())).await.is_err() {
                                        break;
                                    }
                                    on_heartbeat(ep.client_id.clone(), 0, 0);
                                }
                                Some("client/state") => {
                                    on_heartbeat(ep.client_id.clone(), 0, 0);
                                }
                                Some("client/goodbye") => {
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if ws_stream.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                        on_heartbeat(ep.client_id.clone(), 0, 0);
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }

    hub.unregister_peer(&ep.client_id);
    info!("Sendspin WS disconnected: client_id={}", ep.client_id);
}
