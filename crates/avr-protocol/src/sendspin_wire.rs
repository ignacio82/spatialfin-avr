use base64::Engine;
use serde::{Deserialize, Serialize};
use snow::TransportState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const SENDSPIN_NOISE_PATTERN: &str = "Noise_KKpsk2_25519_ChaChaPoly_SHA256";
/// Maximum plaintext bytes encrypted inside one Noise transport frame (well below 65535 cap).
const MAX_NOISE_PLAINTEXT_CHUNK: usize = 56 * 1024;
const MAX_WIRE_FRAME_BYTES: usize = 2 * 1024 * 1024;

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

    /// Sends one encrypted [SendspinWireFrame] (automatically chunking payloads > 56 KiB).
    pub async fn send_frame(&mut self, frame: &SendspinWireFrame) -> Result<(), String> {
        let encoded = serde_json::to_vec(frame).map_err(|e| format!("Frame encode failed: {e}"))?;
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

    /// Receives and decrypts one [SendspinWireFrame].
    pub async fn recv_frame(&mut self) -> Result<SendspinWireFrame, String> {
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
        serde_json::from_slice(&assembled).map_err(|e| format!("Frame decode failed: {e}"))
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
