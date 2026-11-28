use base64::Engine;
use serde::{Deserialize, Serialize};
use snow::TransportState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const SENDSPIN_NOISE_PATTERN: &str = "Noise_KKpsk2_25519_ChaChaPoly_SHA256";
/// Maximum plaintext bytes encrypted inside one Noise transport frame (well below 65535 cap).
const MAX_NOISE_PLAINTEXT_CHUNK: usize = 56 * 1024;
const MAX_WIRE_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// Compact inner-plaintext packet prefix tags (backward-compatible with legacy `0x7B` JSON).
pub const WIRE_TAG_JSON: u8 = 0x01;
pub const WIRE_TAG_BINARY_AUDIO: u8 = 0x02;
pub const WIRE_TAG_FLAC_STREAMINFO: u8 = 0x03;

/// Binary audio payload codec tags inside `WIRE_TAG_BINARY_AUDIO` packets.
pub const BINARY_CODEC_PCM24LE: u8 = 0;
pub const BINARY_CODEC_FLAC_FRAME: u8 = 1;

/// Fixed binary audio packet header size:
/// `[tag: u8][pts_us: i64_le][play_at_avr_us: i64_le][channels: u8][codec_tag: u8]`.
pub const BINARY_AUDIO_HEADER_LEN: usize = 19;

fn default_codec_pcm24() -> String {
    "pcm24".to_string()
}

#[derive(Debug, Clone)]
pub struct SendspinNoiseKeys {
    pub local_priv: Vec<u8>,
    pub remote_pub: Vec<u8>,
    pub psk: [u8; 32],
}

impl SendspinNoiseKeys {
    pub fn from_base64(
        local_priv_b64: &str,
        remote_pub_b64: &str,
        psk_b64: &str,
    ) -> Result<Self, String> {
        let b64 = base64::engine::general_purpose::STANDARD;
        let local_priv = b64
            .decode(local_priv_b64.trim())
            .map_err(|e| format!("Invalid local_priv_b64: {e}"))?;
        let remote_pub = b64
            .decode(remote_pub_b64.trim())
            .map_err(|e| format!("Invalid remote_pub_b64: {e}"))?;
        let psk_vec = b64
            .decode(psk_b64.trim())
            .map_err(|e| format!("Invalid psk_b64: {e}"))?;
        if psk_vec.len() != 32 {
            return Err(format!("PSK must be 32 bytes, got {}", psk_vec.len()));
        }
        let mut psk = [0u8; 32];
        psk.copy_from_slice(&psk_vec);
        Ok(Self {
            local_priv,
            remote_pub,
            psk,
        })
    }
}

/// JSON-serialized disk config written for `spatialfin-sink --psk-file`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SinkPskFileConfig {
    pub client_id: String,
    pub server_noise_pub_b64: String,
    pub client_noise_priv_b64: String,
    pub client_noise_pub_b64: String,
    pub psk_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SendspinWireFrame {
    Hello {
        client_id: String,
        channels: u32,
        sample_rate_hz: u32,
        #[serde(default = "default_codec_pcm24")]
        codec: String,
    },
    ClockPing {
        client_local_us: i64,
    },
    ClockPong {
        client_local_us: i64,
        avr_rx_us: i64,
        avr_tx_us: i64,
    },
    AudioChunk {
        pts_us: i64,
        play_at_avr_us: i64,
        channels: u32,
        sample_rate_hz: u32,
        pcm_s24le: Vec<u8>,
    },
    StreamClear {
        seq: u64,
    },
    Heartbeat {
        client_id: String,
        clock_skew_us: i64,
        underruns: u32,
        buffered_frames: u32,
    },
}

/// Decoded inner-plaintext packet over the Noise `KKpsk2` `:8937` transport.
#[derive(Debug, Clone)]
pub enum NoiseWirePacket {
    /// Legacy `0x7B` or `0x01`-prefixed JSON [SendspinWireFrame].
    Json(SendspinWireFrame),
    /// Compact `0x02`-prefixed binary audio chunk (`pcm24le` or raw `flac_frame`).
    BinaryAudio {
        pts_us: i64,
        play_at_avr_us: i64,
        channels: u8,
        codec_tag: u8,
        payload: Vec<u8>,
    },
    /// Compact `0x03`-prefixed FLAC `fLaC` + `STREAMINFO` header emitted on init / `StreamClear`.
    FlacStreamInfo { header: Vec<u8> },
}

pub fn encode_binary_audio_packet(
    pts_us: i64,
    play_at_avr_us: i64,
    channels: u8,
    codec_tag: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(BINARY_AUDIO_HEADER_LEN + payload.len());
    out.push(WIRE_TAG_BINARY_AUDIO);
    out.extend_from_slice(&pts_us.to_le_bytes());
    out.extend_from_slice(&play_at_avr_us.to_le_bytes());
    out.push(channels);
    out.push(codec_tag);
    out.extend_from_slice(payload);
    out
}

pub fn encode_flac_streaminfo_packet(header: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + header.len());
    out.push(WIRE_TAG_FLAC_STREAMINFO);
    out.extend_from_slice(header);
    out
}

pub fn decode_wire_packet(raw: &[u8]) -> Result<NoiseWirePacket, String> {
    let Some(&tag) = raw.first() else {
        return Err("Empty Noise wire packet".to_string());
    };
    match tag {
        WIRE_TAG_BINARY_AUDIO => {
            if raw.len() < BINARY_AUDIO_HEADER_LEN {
                return Err(format!(
                    "Truncated binary audio packet ({} < {})",
                    raw.len(),
                    BINARY_AUDIO_HEADER_LEN
                ));
            }
            let pts_us = i64::from_le_bytes(raw[1..9].try_into().unwrap());
            let play_at_avr_us = i64::from_le_bytes(raw[9..17].try_into().unwrap());
            let channels = raw[17];
            let codec_tag = raw[18];
            Ok(NoiseWirePacket::BinaryAudio {
                pts_us,
                play_at_avr_us,
                channels,
                codec_tag,
                payload: raw[BINARY_AUDIO_HEADER_LEN..].to_vec(),
            })
        }
        WIRE_TAG_FLAC_STREAMINFO => Ok(NoiseWirePacket::FlacStreamInfo {
            header: raw[1..].to_vec(),
        }),
        WIRE_TAG_JSON => {
            let frame = serde_json::from_slice(&raw[1..])
                .map_err(|e| format!("Tagged JSON frame decode failed: {e}"))?;
            Ok(NoiseWirePacket::Json(frame))
        }
        b'{' => {
            let frame = serde_json::from_slice(raw)
                .map_err(|e| format!("Frame decode failed: {e}"))?;
            Ok(NoiseWirePacket::Json(frame))
        }
        other => Err(format!("Unknown Noise wire packet tag 0x{other:02x}")),
    }
}

/// Authenticated Noise `KKpsk2` encrypted TCP stream framing for Sendspin 1.0 audio & clock sync.
pub struct NoiseTcpTransport {
    stream: TcpStream,
    noise: TransportState,
}

impl NoiseTcpTransport {
    /// Initiator handshake (`spatialfin-sink` connecting to `spatialfin-avr`).
    pub async fn handshake_initiator(
        mut stream: TcpStream,
        keys: &SendspinNoiseKeys,
    ) -> Result<Self, String> {
        let params = SENDSPIN_NOISE_PATTERN
            .parse()
            .map_err(|e| format!("Noise params error: {e}"))?;
        let mut hs = snow::Builder::new(params)
            .local_private_key(&keys.local_priv)
            .remote_public_key(&keys.remote_pub)
            .psk(2, &keys.psk)
            .build_initiator()
            .map_err(|e| format!("Noise initiator init failed: {e}"))?;

        let mut out_buf = vec![0u8; 4096];
        let mut in_buf = vec![0u8; 4096];

        // -> e, es, ss
        let n = hs
            .write_message(&[], &mut out_buf)
            .map_err(|e| format!("Noise msg1 write failed: {e}"))?;
        write_len_prefixed_u16(&mut stream, &out_buf[..n]).await?;

        // <- e, ee, se, psk
        let msg2 = read_len_prefixed_u16(&mut stream).await?;
        hs.read_message(&msg2, &mut in_buf)
            .map_err(|e| format!("Noise msg2 read failed: {e}"))?;

        let noise = hs
            .into_transport_mode()
            .map_err(|e| format!("Noise transport switch failed: {e}"))?;
        Ok(Self { stream, noise })
    }

    /// Responder handshake (`spatialfin-avr` accepting `spatialfin-sink`).
    pub async fn handshake_responder(
        mut stream: TcpStream,
        keys: &SendspinNoiseKeys,
    ) -> Result<Self, String> {
        let params = SENDSPIN_NOISE_PATTERN
            .parse()
            .map_err(|e| format!("Noise params error: {e}"))?;
        let mut hs = snow::Builder::new(params)
            .local_private_key(&keys.local_priv)
            .remote_public_key(&keys.remote_pub)
            .psk(2, &keys.psk)
            .build_responder()
            .map_err(|e| format!("Noise responder init failed: {e}"))?;

        let mut out_buf = vec![0u8; 4096];
        let mut in_buf = vec![0u8; 4096];

        // <- e, es, ss
        let msg1 = read_len_prefixed_u16(&mut stream).await?;
        hs.read_message(&msg1, &mut in_buf)
            .map_err(|e| format!("Noise msg1 read failed: {e}"))?;

        // -> e, ee, se, psk
        let n = hs
            .write_message(&[], &mut out_buf)
            .map_err(|e| format!("Noise msg2 write failed: {e}"))?;
        write_len_prefixed_u16(&mut stream, &out_buf[..n]).await?;

        let noise = hs
            .into_transport_mode()
            .map_err(|e| format!("Noise transport switch failed: {e}"))?;
        Ok(Self { stream, noise })
    }

    /// Encrypts and sends one plaintext payload (automatically chunking payloads > 56 KiB).
    pub async fn send_plaintext(&mut self, encoded: &[u8]) -> Result<(), String> {
        if encoded.len() > MAX_WIRE_FRAME_BYTES {
            return Err("Encoded frame exceeds MAX_WIRE_FRAME_BYTES".to_string());
        }
        let chunk_count = encoded.len().div_ceil(MAX_NOISE_PLAINTEXT_CHUNK).max(1) as u32;
        self.stream
            .write_all(&chunk_count.to_be_bytes())
            .await
            .map_err(|e| format!("TCP write chunk count failed: {e}"))?;

        let mut cipher = vec![0u8; MAX_NOISE_PLAINTEXT_CHUNK + 64];
        for chunk in encoded.chunks(MAX_NOISE_PLAINTEXT_CHUNK) {
            let ct_len = self
                .noise
                .write_message(chunk, &mut cipher)
                .map_err(|e| format!("Noise encrypt failed: {e}"))?;
            write_len_prefixed_u16(&mut self.stream, &cipher[..ct_len]).await?;
        }
        Ok(())
    }

    /// Receives and decrypts one raw plaintext payload.
    pub async fn recv_plaintext(&mut self) -> Result<Vec<u8>, String> {
        let mut hdr = [0u8; 4];
        self.stream
            .read_exact(&mut hdr)
            .await
            .map_err(|e| format!("TCP read chunk count failed: {e}"))?;
        let chunk_count = u32::from_be_bytes(hdr) as usize;
        if chunk_count == 0 || chunk_count > 64 {
            return Err(format!("Invalid chunk count {}", chunk_count));
        }

        let mut assembled = Vec::new();
        let mut plain = vec![0u8; MAX_NOISE_PLAINTEXT_CHUNK + 64];
        for _ in 0..chunk_count {
            let ct = read_len_prefixed_u16(&mut self.stream).await?;
            let pt_len = self
                .noise
                .read_message(&ct, &mut plain)
                .map_err(|e| format!("Noise decrypt failed: {e}"))?;
            assembled.extend_from_slice(&plain[..pt_len]);
            if assembled.len() > MAX_WIRE_FRAME_BYTES {
                return Err("Decrypted frame exceeds MAX_WIRE_FRAME_BYTES".to_string());
            }
        }
        Ok(assembled)
    }

    /// Sends one encrypted JSON [SendspinWireFrame] (automatically chunking payloads > 56 KiB).
    pub async fn send_frame(&mut self, frame: &SendspinWireFrame) -> Result<(), String> {
        let encoded = serde_json::to_vec(frame).map_err(|e| format!("Frame encode failed: {e}"))?;
        self.send_plaintext(&encoded).await
    }

    /// Sends one compact `0x02`-prefixed binary audio chunk (raw `pcm24le` or `flac_frame`).
    pub async fn send_binary_audio(
        &mut self,
        pts_us: i64,
        play_at_avr_us: i64,
        channels: u8,
        codec_tag: u8,
        payload: &[u8],
    ) -> Result<(), String> {
        let pkt = encode_binary_audio_packet(pts_us, play_at_avr_us, channels, codec_tag, payload);
        self.send_plaintext(&pkt).await
    }

    /// Sends one compact `0x03`-prefixed FLAC `fLaC` + `STREAMINFO` header.
    pub async fn send_flac_streaminfo(&mut self, header: &[u8]) -> Result<(), String> {
        let pkt = encode_flac_streaminfo_packet(header);
        self.send_plaintext(&pkt).await
    }

    /// Receives and decodes one [NoiseWirePacket] (JSON control, binary audio, or FLAC header).
    pub async fn recv_packet(&mut self) -> Result<NoiseWirePacket, String> {
        let assembled = self.recv_plaintext().await?;
        decode_wire_packet(&assembled)
    }

    /// Receives and decrypts one [SendspinWireFrame]. Binary PCM24 packets are transparently
    /// mapped to [SendspinWireFrame::AudioChunk].
    pub async fn recv_frame(&mut self) -> Result<SendspinWireFrame, String> {
        match self.recv_packet().await? {
            NoiseWirePacket::Json(frame) => Ok(frame),
            NoiseWirePacket::BinaryAudio {
                pts_us,
                play_at_avr_us,
                channels,
                codec_tag: BINARY_CODEC_PCM24LE,
                payload,
            } => Ok(SendspinWireFrame::AudioChunk {
                pts_us,
                play_at_avr_us,
                channels: channels as u32,
                sample_rate_hz: crate::BUS_SAMPLE_RATE_HZ,
                pcm_s24le: payload,
            }),
            NoiseWirePacket::BinaryAudio { codec_tag, .. } => Err(format!(
                "Received non-PCM binary audio packet (codec_tag={codec_tag}) on JSON frame reader"
            )),
            NoiseWirePacket::FlacStreamInfo { .. } => {
                Err("Received FLAC STREAMINFO packet on JSON frame reader".to_string())
            }
        }
    }
}

/// First unencrypted 2-byte length-prefixed client_id intro so the server can select the right
/// `Noise_KKpsk2` endpoint static public key and PSK before starting the handshake.
pub async fn write_client_id_intro(stream: &mut TcpStream, client_id: &str) -> Result<(), String> {
    write_len_prefixed_u16(stream, client_id.as_bytes()).await
}

pub async fn read_client_id_intro(stream: &mut TcpStream) -> Result<String, String> {
    let bytes = read_len_prefixed_u16(stream).await?;
    String::from_utf8(bytes).map_err(|e| format!("Invalid client_id intro UTF-8: {e}"))
}

async fn write_len_prefixed_u16(stream: &mut TcpStream, data: &[u8]) -> Result<(), String> {
    let len = u16::try_from(data.len()).map_err(|_| "Noise chunk > u16::MAX".to_string())?;
    stream
        .write_all(&len.to_be_bytes())
        .await
        .map_err(|e| format!("TCP write len failed: {e}"))?;
    stream
        .write_all(data)
        .await
        .map_err(|e| format!("TCP write body failed: {e}"))?;
    Ok(())
}

async fn read_len_prefixed_u16(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut len_buf = [0u8; 2];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("TCP read len failed: {e}"))?;
    let len = u16::from_be_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .await
        .map_err(|e| format!("TCP read body failed: {e}"))?;
    Ok(buf)
}
