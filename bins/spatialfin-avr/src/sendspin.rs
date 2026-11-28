use crate::dsp::ProcessedPhysicalBlock;
use avr_protocol::{ConnectedEndpointStatus, SpeakerTelemetry, BUS_SAMPLE_RATE_HZ};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// DSCP AF41 (`AC_VI` video/audio queue preserving AP A-MPDU aggregation): `0x88`.
pub const DSCP_AF41_TOS: u32 = 0x88;

/// Endpoint disconnect detection threshold (`300–500 ms` per Spec 2).
pub const ENDPOINT_DISCONNECT_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointEvent {
    Degraded {
        role: String,
        client_id: String,
        reason: String,
    },
    Restored {
        role: String,
        client_id: String,
    },
}

#[derive(Debug, Clone)]
pub struct DownstreamEndpoint {
    pub client_id: String,
    pub name: String,
    pub transport_tier: String,
    pub channel_count: u32,
    pub roles: Vec<(String, u32)>,
    pub online: bool,
    pub degraded_crossfade: bool,
    pub clock_skew_us: i64,
    pub underruns: u32,
    pub wifi_rssi_dbm: Option<i32>,
    pub last_heartbeat: Instant,
    pub stream_clear_count: u64,
    pub queued_frames: usize,
}

impl DownstreamEndpoint {
    pub fn new(
        client_id: impl Into<String>,
        name: impl Into<String>,
        transport_tier: impl Into<String>,
        roles: Vec<(String, u32)>,
    ) -> Self {
        let ch = roles.len().max(1) as u32;
        Self {
            client_id: client_id.into(),
            name: name.into(),
            transport_tier: transport_tier.into(),
            channel_count: ch,
            roles,
            online: true,
            degraded_crossfade: false,
            clock_skew_us: 0,
            underruns: 0,
            wifi_rssi_dbm: None,
            last_heartbeat: Instant::now(),
            stream_clear_count: 0,
            queued_frames: 0,
        }
    }

    pub fn is_wired_front(&self) -> bool {
        self.transport_tier == "wired_front_multich"
    }
}

/// Manages downstream Sendspin 1.0 endpoints (`:8937`), N-ch PCM interleaving for `spatialfin-sink`,
/// 24-bit/48 kHz wireless FLAC framing, `< 15 ms` `stream/clear` flushes, and `300–500 ms`
/// disconnect isolation.
pub struct SendspinDownstreamBridge {
    pub port: u16,
    endpoints: HashMap<String, DownstreamEndpoint>,
}

impl SendspinDownstreamBridge {
    pub fn new(port: u16) -> Self {
        Self {
            port,
            endpoints: HashMap::new(),
        }
    }

    pub fn register_endpoint(&mut self, endpoint: DownstreamEndpoint) {
        self.endpoints.insert(endpoint.client_id.clone(), endpoint);
    }

    pub fn remove_endpoint(&mut self, client_id: &str) -> bool {
        self.endpoints.remove(client_id).is_some()
    }

    /// Rebuilds the downstream endpoint registry from `room_profile` + provisioned endpoint IDs
    /// without losing live heartbeat/online state for endpoints that remain configured.
    pub fn sync_from_room_profile(
        &mut self,
        speakers: &[avr_protocol::RoomSpeakerConfig],
        provisioned_names: &HashMap<String, String>,
    ) {
        use std::collections::BTreeMap;
        let mut grouped: BTreeMap<String, (String, Vec<(String, u32)>)> = BTreeMap::new();
        for sp in speakers {
            if !provisioned_names.contains_key(&sp.client_id) {
                continue;
            }
            let entry = grouped
                .entry(sp.client_id.clone())
                .or_insert_with(|| (sp.transport_tier.clone(), Vec::new()));
            entry.1.push((sp.role.clone(), sp.channel_index));
        }

        self.endpoints.retain(|cid, _| grouped.contains_key(cid));

        for (client_id, (tier, roles)) in grouped {
            let friendly = provisioned_names
                .get(&client_id)
                .cloned()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| client_id.clone());
            if let Some(existing) = self.endpoints.get_mut(&client_id) {
                existing.name = friendly;
                existing.transport_tier = tier;
                existing.channel_count = roles.len().max(1) as u32;
                existing.roles = roles;
            } else {
                let mut ep = DownstreamEndpoint::new(client_id, friendly, tier, roles);
                ep.online = false;
                self.endpoints.insert(ep.client_id.clone(), ep);
            }
        }
    }

    pub fn mark_online(&mut self, client_id: &str, online: bool) {
        if let Some(ep) = self.endpoints.get_mut(client_id) {
            ep.online = online;
            if online {
                ep.last_heartbeat = Instant::now();
                ep.degraded_crossfade = false;
            }
        }
    }

    pub fn record_heartbeat(&mut self, client_id: &str, clock_skew_us: i64, now: Instant) -> Vec<EndpointEvent> {
        let mut events = Vec::new();
        if let Some(ep) = self.endpoints.get_mut(client_id) {
            ep.last_heartbeat = now;
            ep.clock_skew_us = clock_skew_us;
            if !ep.online {
                ep.online = true;
                ep.degraded_crossfade = false;
                for (role, _) in &ep.roles {
                    events.push(EndpointEvent::Restored {
                        role: role.clone(),
                        client_id: ep.client_id.clone(),
                    });
                }
            }
        }
        events
    }

    /// Scans all endpoints against `ENDPOINT_DISCONNECT_TIMEOUT` (`400 ms`), isolating stalled
    /// endpoints without blocking healthy speakers.
    pub fn check_disconnects(&mut self, now: Instant) -> Vec<EndpointEvent> {
        let mut events = Vec::new();
        for ep in self.endpoints.values_mut() {
            if ep.online && now.saturating_duration_since(ep.last_heartbeat) > ENDPOINT_DISCONNECT_TIMEOUT {
                ep.online = false;
                ep.degraded_crossfade = true;
                ep.queued_frames = 0;
                for (role, _) in &ep.roles {
                    events.push(EndpointEvent::Degraded {
                        role: role.clone(),
                        client_id: ep.client_id.clone(),
                        reason: "sendspin_timeout".to_string(),
                    });
                }
            }
        }
        events
    }

    /// Issues Sendspin `stream/clear` to every online endpoint (`< 15 ms` stop flush).
    pub fn stream_clear_all(&mut self) -> usize {
        let mut cleared = 0;
        for ep in self.endpoints.values_mut() {
            if ep.online {
                ep.stream_clear_count += 1;
                ep.queued_frames = 0;
                cleared += 1;
            }
        }
        cleared
    }

    /// Checks whether critical front-stage roles (`FL`, `FC`, `FR`, `MONO`, `STEREO_L`, `STEREO_R`) are online before `session.start`.
    pub fn critical_front_roles_online(&self) -> bool {
        let required = ["FL", "FC", "FR", "MONO", "STEREO_L", "STEREO_R"];
        if self.endpoints.is_empty() {
            return true;
        }
        for req_role in required {
            let role_defined = self
                .endpoints
                .values()
                .any(|ep| ep.roles.iter().any(|(r, _)| r.eq_ignore_ascii_case(req_role)));
            if role_defined {
                let is_up = self.endpoints.values().any(|ep| {
                    ep.online && ep.roles.iter().any(|(r, _)| r.eq_ignore_ascii_case(req_role))
                });
                if !is_up {
                    return false;
                }
            }
        }
        true
    }

    /// Packs a processed DSP block into per-endpoint interleaved 24-bit little-endian PCM buffers.
    pub fn fan_out_interleaved_s24le(
        &mut self,
        block: &ProcessedPhysicalBlock,
    ) -> HashMap<String, Vec<u8>> {
        let mut by_client: HashMap<String, Vec<(u32, &[f32])>> = HashMap::new();
        for (_role, client_id, ch_idx, samples) in &block.speaker_samples {
            if let Some(ep) = self.endpoints.get(client_id) {
                if !ep.online {
                    continue;
                }
            }
            by_client
                .entry(client_id.clone())
                .or_default()
                .push((*ch_idx, samples.as_slice()));
        }

        let mut packets = HashMap::new();
        for (client_id, mut chs) in by_client {
            chs.sort_by_key(|(idx, _)| *idx);
            let max_ch = chs.iter().map(|(idx, _)| *idx as usize + 1).max().unwrap_or(1);
            let mut buf = vec![0u8; block.frames * max_ch * 3];
            for (ch_idx, samples) in chs {
                let c = ch_idx as usize;
                for (f, &s) in samples.iter().enumerate() {
                    let scaled = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                    let off = (f * max_ch + c) * 3;
                    buf[off] = (scaled & 0xFF) as u8;
                    buf[off + 1] = ((scaled >> 8) & 0xFF) as u8;
                    buf[off + 2] = ((scaled >> 16) & 0xFF) as u8;
                }
            }
            if let Some(ep) = self.endpoints.get_mut(&client_id) {
                ep.queued_frames += block.frames;
            }
            packets.insert(client_id, buf);
        }
        packets
    }

    pub fn speaker_telemetry(&self) -> Vec<SpeakerTelemetry> {
        let mut out = Vec::new();
        for ep in self.endpoints.values() {
            for (role, ch_idx) in &ep.roles {
                out.push(SpeakerTelemetry {
                    role: role.clone(),
                    client_id: ep.client_id.clone(),
                    channel_index: *ch_idx,
                    online: ep.online,
                    degraded_crossfade: ep.degraded_crossfade,
                    clock_skew_us: ep.clock_skew_us,
                    underruns: ep.underruns,
                    wifi_rssi_dbm: ep.wifi_rssi_dbm,
                    codec: if ep.is_wired_front() { "pcm" } else { "flac" }.to_string(),
                    bits_per_sample: 24,
                    sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                });
            }
        }
        out.sort_by(|a, b| a.role.cmp(&b.role));
        out
    }

    pub fn connected_endpoints(&self) -> Vec<ConnectedEndpointStatus> {
        let mut out: Vec<_> = self
            .endpoints
            .values()
            .map(|ep| ConnectedEndpointStatus {
                client_id: ep.client_id.clone(),
                name: ep.name.clone(),
                channel_count: ep.channel_count,
                transport_tier: ep.transport_tier.clone(),
                online: ep.online,
            })
            .collect();
        out.sort_by(|a, b| a.client_id.cmp(&b.client_id));
        out
    }

    pub fn endpoint(&self, client_id: &str) -> Option<&DownstreamEndpoint> {
        self.endpoints.get(client_id)
    }
}

/// Configures unprivileged `IP_TOS = 0x88` (`DSCP AF41` / `AC_VI`) on a wireless Sendspin socket.
pub fn create_af41_tcp_socket(addr: SocketAddr) -> std::io::Result<Socket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv4() {
        let _ = sock.set_tos(DSCP_AF41_TOS);
    }
    let _ = sock.set_nodelay(true);
    Ok(sock)
}

/// Live fan-out hub holding bounded non-blocking outbound channels to connected Noise `KKpsk2`
/// `spatialfin-sink` / ESPHome endpoints. Dropping a slow endpoint's queue never blocks healthy speakers.
#[derive(Default, Clone)]
pub struct SendspinLiveHub {
    peers: std::sync::Arc<std::sync::Mutex<HashMap<String, tokio::sync::mpsc::Sender<avr_protocol::sendspin_wire::SendspinWireFrame>>>>,
    clear_seq: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl SendspinLiveHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_peer(
        &self,
        client_id: String,
        tx: tokio::sync::mpsc::Sender<avr_protocol::sendspin_wire::SendspinWireFrame>,
    ) {
        if let Ok(mut g) = self.peers.lock() {
            g.insert(client_id, tx);
        }
    }

    pub fn unregister_peer(&self, client_id: &str) {
        if let Ok(mut g) = self.peers.lock() {
            g.remove(client_id);
        }
    }

    pub fn connected_peer_count(&self) -> usize {
        self.peers.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn current_clear_seq(&self) -> u64 {
        self.clear_seq.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Non-blocking fan-out of encrypted 24-bit interleaved PCM chunks to live endpoints,
    /// dropping stale blocks if a `stream/clear` epoch transition occurred concurrently.
    pub fn send_audio_chunks_for_epoch(
        &self,
        expected_clear_seq: u64,
        pts_us: i64,
        play_at_avr_us: i64,
        packets: HashMap<String, (u32, Vec<u8>)>,
    ) {
        let Ok(g) = self.peers.lock() else { return };
        if self.clear_seq.load(std::sync::atomic::Ordering::SeqCst) != expected_clear_seq {
            return;
        }
        for (client_id, (channels, pcm_s24le)) in packets {
            if let Some(tx) = g.get(&client_id) {
                let _ = tx.try_send(avr_protocol::sendspin_wire::SendspinWireFrame::AudioChunk {
                    pts_us,
                    play_at_avr_us,
                    channels,
                    sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                    pcm_s24le,
                });
            }
        }
    }

    /// Non-blocking fan-out of encrypted 24-bit interleaved PCM chunks to live TCP endpoints.
    pub fn send_audio_chunks(
        &self,
        pts_us: i64,
        play_at_avr_us: i64,
        packets: HashMap<String, (u32, Vec<u8>)>,
    ) {
        self.send_audio_chunks_for_epoch(self.current_clear_seq(), pts_us, play_at_avr_us, packets);
    }

    /// Broadcasts `StreamClear` to every live endpoint immediately (`< 15 ms` stop flush).
    pub fn broadcast_stream_clear(&self) -> u64 {
        let Ok(g) = self.peers.lock() else {
            return self
                .clear_seq
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
        };
        let seq = self
            .clear_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        for tx in g.values() {
            let _ = tx.try_send(avr_protocol::sendspin_wire::SendspinWireFrame::StreamClear {
                seq,
            });
        }
        seq
    }
}

/// Negotiated audio wire encoding per connected Noise `KKpsk2` `:8937` peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerWireCodec {
    /// Legacy JSON `SendspinWireFrame::AudioChunk` (default for wired `spatialfin-sink`).
    JsonPcm24,
    /// Compact `0x02` binary header + raw interleaved `S24_3LE` PCM bytes.
    BinaryPcm24,
    /// Compact `0x03` `fLaC`+`STREAMINFO` + `0x02` stateful 480-frame 24-bit FLAC frames.
    BinaryFlac,
}

impl PeerWireCodec {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bin_pcm24" => Self::BinaryPcm24,
            "bin_flac" | "flac" => Self::BinaryFlac,
            _ => Self::JsonPcm24,
        }
    }
}

/// Stateful per-peer 24-bit/48 kHz lossless FLAC encoder offloaded to each peer's async writer
/// task (never invoked on `spatialfin-dsp-rt`).
///
/// Emits `fLaC` + `STREAMINFO` once on stream init and after any `stream_clear` or channel-count
/// change, encoding 480-frame (10 ms) blocks with `max_lpc_order = 4` so 8-channel 24-bit/48 kHz
/// audio stays well inside the 5–7 Mbps Wi-Fi budget.
pub struct StatefulPeerFlacEncoder {
    config: flacenc::error::Verified<flacenc::config::Encoder>,
    channels: usize,
    block_size: usize,
    stream_info: Option<flacenc::component::StreamInfo>,
    frame_number: usize,
    header_sent: bool,
}

impl StatefulPeerFlacEncoder {
    pub fn new() -> Result<Self, String> {
        use flacenc::error::Verify;
        let mut cfg = flacenc::config::Encoder::default();
        cfg.block_size = 480;
        cfg.multithread = false;
        cfg.subframe_coding.qlpc.lpc_order = 4;
        let verified = cfg
            .into_verified()
            .map_err(|(_, e)| format!("Invalid FLAC encoder config: {e}"))?;
        Ok(Self {
            config: verified,
            channels: 0,
            block_size: 480,
            stream_info: None,
            frame_number: 0,
            header_sent: false,
        })
    }

    pub fn reset(&mut self) {
        self.frame_number = 0;
        self.header_sent = false;
    }

    /// Encodes one interleaved `S24_3LE` PCM block into `(optional_streaminfo_header, flac_frame)`.
    pub fn encode_s24le_block(
        &mut self,
        channels: usize,
        pcm_s24le: &[u8],
    ) -> Result<(Option<Vec<u8>>, Vec<u8>), String> {
        use flacenc::bitsink::ByteSink;
        use flacenc::component::{BitRepr, Stream, StreamInfo};
        use flacenc::source::{Fill, FrameBuf};

        if !(1..=8).contains(&channels) {
            return Err(format!("Unsupported FLAC channel count {channels}"));
        }
        let frame_bytes = channels * 3;
        if pcm_s24le.is_empty() || !pcm_s24le.len().is_multiple_of(frame_bytes) {
            return Err(format!(
                "Invalid S24_3LE block length {} for {} channels",
                pcm_s24le.len(),
                channels
            ));
        }
        let frames = pcm_s24le.len() / frame_bytes;
        if frames < 16 {
            return Err(format!("FLAC block too short ({frames} frames)"));
        }

        let need_reinit =
            self.stream_info.is_none() || self.channels != channels || self.block_size != frames;
        let mut header_out = None;
        if need_reinit || !self.header_sent {
            let mut si = StreamInfo::new(BUS_SAMPLE_RATE_HZ as usize, channels, 24)
                .map_err(|e| format!("StreamInfo init failed: {e}"))?;
            si.set_block_sizes(frames, frames)
                .map_err(|e| format!("StreamInfo block size failed: {e}"))?;
            let stream = Stream::with_stream_info(si.clone());
            let mut hdr_sink = ByteSink::new();
            stream
                .write(&mut hdr_sink)
                .map_err(|e| format!("FLAC STREAMINFO serialize failed: {e}"))?;
            header_out = Some(hdr_sink.into_inner());
            self.channels = channels;
            self.block_size = frames;
            self.stream_info = Some(si);
            self.frame_number = 0;
            self.header_sent = true;
        }

        let mut interleaved = Vec::with_capacity(frames * channels);
        for chunk in pcm_s24le.chunks_exact(3) {
            let mut v =
                (chunk[0] as u32) | ((chunk[1] as u32) << 8) | ((chunk[2] as u32) << 16);
            if (v & 0x0080_0000) != 0 {
                v |= 0xFF00_0000;
            }
            interleaved.push(v as i32);
        }

        let mut framebuf = FrameBuf::with_size(channels, frames)
            .map_err(|e| format!("FLAC FrameBuf init failed: {e}"))?;
        framebuf
            .fill_interleaved(&interleaved)
            .map_err(|e| format!("FLAC FrameBuf fill failed: {e}"))?;

        let si = self
            .stream_info
            .as_ref()
            .ok_or_else(|| "FLAC StreamInfo missing".to_string())?;
        let flac_frame = flacenc::encode_fixed_size_frame(
            &self.config,
            &framebuf,
            self.frame_number,
            si,
        )
        .map_err(|e| format!("FLAC frame encode failed: {e}"))?;
        self.frame_number = (self.frame_number + 1) & 0x7FFF_FFFF;

        let mut frame_sink = ByteSink::new();
        flac_frame
            .write(&mut frame_sink)
            .map_err(|e| format!("FLAC frame serialize failed: {e}"))?;
        Ok((header_out, frame_sink.into_inner()))
    }
}

/// Spawns the live Sendspin 1.0 Noise `KKpsk2` TCP listener on `listener` routing every
/// authenticated peer into `hub`.
pub fn spawn_sendspin_tcp_server(
    listener: tokio::net::TcpListener,
    keys: std::sync::Arc<tokio::sync::RwLock<crate::storage::PersistedSendspinKeys>>,
    hub: SendspinLiveHub,
    on_heartbeat: std::sync::Arc<dyn Fn(String, i64, u32) + Send + Sync>,
) -> tokio::task::JoinHandle<()> {
    spawn_sendspin_tcp_server_routed(
        listener,
        keys,
        std::sync::Arc::new(move |_| Some(hub.clone())),
        on_heartbeat,
    )
}

/// Callback resolving the owning room's [SendspinLiveHub] for an authenticated `client_id`.
pub type ResolveHubFn = std::sync::Arc<dyn Fn(&str) -> Option<SendspinLiveHub> + Send + Sync>;

/// Multi-room variant of [spawn_sendspin_tcp_server]: resolves the owning room's [SendspinLiveHub]
/// dynamically per authenticated `client_id`.
pub fn spawn_sendspin_tcp_server_routed(
    listener: tokio::net::TcpListener,
    keys: std::sync::Arc<tokio::sync::RwLock<crate::storage::PersistedSendspinKeys>>,
    resolve_hub: ResolveHubFn,
    on_heartbeat: std::sync::Arc<dyn Fn(String, i64, u32) + Send + Sync>,
) -> tokio::task::JoinHandle<()> {
    use avr_protocol::clock_boottime_us;
    use avr_protocol::sendspin_wire::{
        read_client_id_intro, NoiseTcpTransport, SendspinNoiseKeys, SendspinWireFrame,
        BINARY_CODEC_FLAC_FRAME, BINARY_CODEC_PCM24LE,
    };

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, peer_addr)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let keys_ref = keys.clone();
            let resolve_hub_ref = resolve_hub.clone();
            let hb_cb = on_heartbeat.clone();

            tokio::spawn(async move {
                let client_id = match read_client_id_intro(&mut stream).await {
                    Ok(id) => id,
                    Err(e) => {
                        tracing::warn!("Sendspin intro failed from {}: {}", peer_addr, e);
                        return;
                    }
                };
                let noise_keys = {
                    let g = keys_ref.read().await;
                    let Some(ep) = g.endpoints.iter().find(|e| e.client_id == client_id) else {
                        tracing::warn!("Unknown Sendspin client_id '{}' from {}", client_id, peer_addr);
                        return;
                    };
                    match SendspinNoiseKeys::from_base64(
                        &g.server_noise_priv_b64,
                        &ep.noise_pub_b64,
                        &ep.psk_b64,
                    ) {
                        Ok(k) => k,
                        Err(e) => {
                            tracing::warn!("Bad Noise keys for '{}': {}", client_id, e);
                            return;
                        }
                    }
                };

                let Some(hub_ref) = resolve_hub_ref(&client_id) else {
                    tracing::warn!("No room currently owns Sendspin TCP peer '{}'", client_id);
                    return;
                };

                let mut transport = match NoiseTcpTransport::handshake_responder(stream, &noise_keys).await {
                    Ok(t) => t,
                    Err(e) => {
                        tracing::warn!("Sendspin Noise KKpsk2 handshake failed for '{}': {}", client_id, e);
                        return;
                    }
                };
                tracing::info!("Sendspin Noise KKpsk2 peer connected: client_id={} addr={}", client_id, peer_addr);

                let (tx, mut rx) = tokio::sync::mpsc::channel::<SendspinWireFrame>(64);
                hub_ref.register_peer(client_id.clone(), tx);

                let mut peer_codec = PeerWireCodec::JsonPcm24;
                let mut flac_encoder: Option<StatefulPeerFlacEncoder> = None;

                loop {
                    tokio::select! {
                        outbound = rx.recv() => {
                            let Some(frame) = outbound else { break };
                            let send_res = match &frame {
                                SendspinWireFrame::AudioChunk {
                                    pts_us,
                                    play_at_avr_us,
                                    channels,
                                    pcm_s24le,
                                    ..
                                } => match peer_codec {
                                    PeerWireCodec::JsonPcm24 => transport.send_frame(&frame).await,
                                    PeerWireCodec::BinaryPcm24 => {
                                        transport
                                            .send_binary_audio(
                                                *pts_us,
                                                *play_at_avr_us,
                                                (*channels).min(255) as u8,
                                                BINARY_CODEC_PCM24LE,
                                                pcm_s24le,
                                            )
                                            .await
                                    }
                                    PeerWireCodec::BinaryFlac => {
                                        if flac_encoder.is_none() {
                                            match StatefulPeerFlacEncoder::new() {
                                                Ok(enc) => flac_encoder = Some(enc),
                                                Err(e) => {
                                                    tracing::warn!("FLAC encoder init failed for '{}': {}", client_id, e);
                                                }
                                            }
                                        }
                                        if let Some(enc) = flac_encoder.as_mut() {
                                            match enc.encode_s24le_block(*channels as usize, pcm_s24le) {
                                                Ok((maybe_hdr, flac_bytes)) => {
                                                    let mut r = Ok(());
                                                    if let Some(hdr) = maybe_hdr {
                                                        r = transport.send_flac_streaminfo(&hdr).await;
                                                    }
                                                    if r.is_ok() {
                                                        r = transport
                                                            .send_binary_audio(
                                                                *pts_us,
                                                                *play_at_avr_us,
                                                                (*channels).min(255) as u8,
                                                                BINARY_CODEC_FLAC_FRAME,
                                                                &flac_bytes,
                                                            )
                                                            .await;
                                                    }
                                                    r
                                                }
                                                Err(e) => {
                                                    tracing::warn!("FLAC encode failed for '{}': {}", client_id, e);
                                                    Ok(())
                                                }
                                            }
                                        } else {
                                            Err("FLAC encoder unavailable".to_string())
                                        }
                                    }
                                },
                                SendspinWireFrame::StreamClear { .. } => {
                                    if let Some(enc) = flac_encoder.as_mut() {
                                        enc.reset();
                                    }
                                    transport.send_frame(&frame).await
                                }
                                _ => transport.send_frame(&frame).await,
                            };
                            if send_res.is_err() {
                                break;
                            }
                        }
                        inbound = transport.recv_frame() => {
                            match inbound {
                                Ok(SendspinWireFrame::ClockPing { client_local_us }) => {
                                    let rx_us = clock_boottime_us();
                                    let tx_us = clock_boottime_us();
                                    if transport.send_frame(&SendspinWireFrame::ClockPong {
                                        client_local_us,
                                        avr_rx_us: rx_us,
                                        avr_tx_us: tx_us,
                                    }).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(SendspinWireFrame::Heartbeat { client_id: cid, clock_skew_us, underruns, .. }) => {
                                    hb_cb(cid, clock_skew_us, underruns);
                                }
                                Ok(SendspinWireFrame::Hello { client_id: cid, codec, .. }) => {
                                    peer_codec = PeerWireCodec::parse(&codec);
                                    if let Some(enc) = flac_encoder.as_mut() {
                                        enc.reset();
                                    }
                                    tracing::info!("Sendspin peer '{}' negotiated wire codec {:?} (raw='{}')", cid, peer_codec, codec);
                                    hb_cb(cid, 0, 0);
                                }
                                Ok(_) => {}
                                Err(_) => break,
                            }
                        }
                    }
                }

                hub_ref.unregister_peer(&client_id);
                tracing::info!("Sendspin peer disconnected: client_id={}", client_id);
            });
        }
    })
}
