use avr_protocol::clock_boottime_us;
use avr_protocol::sendspin_wire::{
    write_client_id_intro, NoiseTcpTransport, SendspinNoiseKeys, SendspinWireFrame,
    SinkPskFileConfig,
};
use avr_protocol::BUS_SAMPLE_RATE_HZ;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::{info, warn};

pub const MIN_SINK_CHANNELS: usize = 2;
pub const MAX_SINK_CHANNELS: usize = 8;

/// 2D Kalman-style clock skew estimator tracking AVR -> sink monotonic offset and drift ppm.
#[derive(Debug, Clone)]
pub struct SinkClockFilter {
    pub offset_us: f64,
    pub drift_ppm: f64,
    initialized: bool,
    last_local_us: i64,
}

impl Default for SinkClockFilter {
    fn default() -> Self {
        Self {
            offset_us: 0.0,
            drift_ppm: 0.0,
            initialized: false,
            last_local_us: 0,
        }
    }
}

impl SinkClockFilter {
    pub fn update(&mut self, local_us: i64, measured_offset_us: f64) {
        if !self.initialized {
            self.offset_us = measured_offset_us;
            self.drift_ppm = 0.0;
            self.last_local_us = local_us;
            self.initialized = true;
            return;
        }
        let dt_s = ((local_us - self.last_local_us).max(1) as f64) * 1e-6;
        let predicted = self.offset_us + self.drift_ppm * dt_s;
        let innovation = measured_offset_us - predicted;
        self.offset_us = predicted + 0.15 * innovation;
        self.drift_ppm = (self.drift_ppm + (0.02 * innovation / dt_s)).clamp(-250.0, 250.0);
        self.last_local_us = local_us;
    }

    pub fn local_to_avr_us(&self, local_us: i64) -> i64 {
        let dt_s = ((local_us - self.last_local_us) as f64) * 1e-6;
        local_us + (self.offset_us + self.drift_ppm * dt_s).round() as i64
    }
}

/// Unpacks interleaved 24-bit little-endian (`S24_3LE`) PCM frames received from `spatialfin-avr`
/// into normalized `f32` interleaved samples, validating N-channel (`2..=8`) framing.
pub fn unpack_interleaved_s24le(raw: &[u8], channels: usize) -> Result<Vec<f32>, String> {
    if !(MIN_SINK_CHANNELS..=MAX_SINK_CHANNELS).contains(&channels) {
        return Err(format!(
            "channels ({}) must be in {}..={}",
            channels, MIN_SINK_CHANNELS, MAX_SINK_CHANNELS
        ));
    }
    let frame_bytes = channels * 3;
    if !raw.len().is_multiple_of(frame_bytes) {
        return Err(format!(
            "Buffer length {} is not a multiple of frame size {} bytes ({} ch × 3)",
            raw.len(),
            frame_bytes,
            channels
        ));
    }
    let sample_count = raw.len() / 3;
    let mut out = Vec::with_capacity(sample_count);
    for chunk in raw.chunks_exact(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk[1] as u32;
        let b2 = chunk[2] as u32;
        let mut v = b0 | (b1 << 8) | (b2 << 16);
        if (v & 0x0080_0000) != 0 {
            v |= 0xFF00_0000;
        }
        out.push((v as i32) as f32 / 8_388_608.0);
    }
    Ok(out)
}

/// Converts normalized `f32` interleaved frames into `S32_LE` (24-in-32 MSB-aligned) for ALSA `hw:`.
pub fn pack_interleaved_s32le(samples: &[f32]) -> Vec<i32> {
    samples
        .iter()
        .map(|&s| (s.clamp(-1.0, 1.0) * 2_147_483_647.0).round() as i32)
        .collect()
}

/// Lock-free-style ring buffer for timed Sendspin chunks with `< 15 ms` instant `stream/clear`.
pub struct SinkJitterBuffer {
    channels: usize,
    max_frames: usize,
    frames: VecDeque<f32>,
    head_play_at_avr_us: Option<i64>,
}

impl SinkJitterBuffer {
    pub fn new(channels: usize, capacity_ms: usize) -> Self {
        let max_frames = (BUS_SAMPLE_RATE_HZ as usize * capacity_ms) / 1000;
        Self {
            channels,
            max_frames,
            frames: VecDeque::with_capacity(max_frames * channels),
            head_play_at_avr_us: None,
        }
    }

    pub fn push_interleaved(&mut self, samples: &[f32]) {
        let max_samples = self.max_frames * self.channels;
        let sample_step_us = 1_000_000.0 / BUS_SAMPLE_RATE_HZ as f64;
        for &s in samples {
            if self.frames.len() >= max_samples {
                for _ in 0..self.channels {
                    self.frames.pop_front();
                }
                if let Some(ref mut ts) = self.head_play_at_avr_us {
                    *ts += sample_step_us.round() as i64;
                }
            }
            self.frames.push_back(s);
        }
    }

    pub fn push_timed_interleaved(&mut self, play_at_avr_us: i64, samples: &[f32]) {
        if self.frames.is_empty() || self.head_play_at_avr_us.is_none() {
            self.head_play_at_avr_us = Some(play_at_avr_us);
        }
        self.push_interleaved(samples);
    }

    pub fn pop_frames(&mut self, requested_frames: usize) -> Vec<f32> {
        let needed = requested_frames * self.channels;
        let mut out = Vec::with_capacity(needed);
        for _ in 0..needed {
            out.push(self.frames.pop_front().unwrap_or(0.0));
        }
        if self.frames.is_empty() {
            self.head_play_at_avr_us = None;
        } else if let Some(ref mut ts) = self.head_play_at_avr_us {
            *ts += (requested_frames as i64) * 1_000_000 / BUS_SAMPLE_RATE_HZ as i64;
        }
        out
    }

    /// Pops `requested_frames` honoring `play_at_avr_us` against `clock`: holds silence while
    /// future-dated (`> +2 ms`) and discards stale frames (`> 20 ms` late).
    pub fn pop_frames_at(
        &mut self,
        requested_frames: usize,
        now_local_us: i64,
        clock: &SinkClockFilter,
    ) -> Vec<f32> {
        let ch = self.channels.max(1);
        let now_avr_us = clock.local_to_avr_us(now_local_us);
        let Some(mut head_ts) = self.head_play_at_avr_us else {
            return self.pop_frames(requested_frames);
        };

        let frame_dur_us = 1_000_000 / BUS_SAMPLE_RATE_HZ as i64;
        // Drop stale frames if late by > 20 ms
        while now_avr_us - head_ts > 20_000 && self.frames.len() >= ch {
            for _ in 0..ch {
                self.frames.pop_front();
            }
            head_ts += frame_dur_us;
        }
        if self.frames.is_empty() {
            self.head_play_at_avr_us = None;
            return vec![0.0; requested_frames * ch];
        }
        self.head_play_at_avr_us = Some(head_ts);

        // Hold silence if due more than 2 ms in the future
        let wait_us = head_ts - now_avr_us;
        if wait_us > 2_000 {
            let block_us = (requested_frames as i64) * 1_000_000 / BUS_SAMPLE_RATE_HZ as i64;
            if wait_us >= block_us {
                return vec![0.0; requested_frames * ch];
            }
            let silent_frames = (((wait_us as f64) * BUS_SAMPLE_RATE_HZ as f64 / 1_000_000.0).round()
                as usize)
                .min(requested_frames);
            let active_frames = requested_frames - silent_frames;
            let mut out = vec![0.0; silent_frames * ch];
            out.extend(self.pop_frames(active_frames));
            return out;
        }

        self.pop_frames(requested_frames)
    }

    pub fn stream_clear(&mut self) {
        self.frames.clear();
        self.head_play_at_avr_us = None;
    }

    pub fn buffered_frames(&self) -> usize {
        self.frames.len() / self.channels.max(1)
    }
}

/// Connects to `spatialfin-avr` over TCP, performs the Noise `KKpsk2` initiator handshake,
/// maintains `1 Hz` clock sync (`SinkClockFilter`) and heartbeats, unpacks encrypted 24-bit
/// N-channel `AudioChunk`s into `jitter`, and flushes immediately on `StreamClear`.
pub async fn run_noise_sink_client(
    server_addr: SocketAddr,
    psk_cfg: &SinkPskFileConfig,
    channels: usize,
    jitter: Arc<Mutex<SinkJitterBuffer>>,
    clock: Arc<Mutex<SinkClockFilter>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut stream = TcpStream::connect(server_addr)
        .await
        .map_err(|e| format!("Failed connecting to {}: {}", server_addr, e))?;
    let _ = stream.set_nodelay(true);
    write_client_id_intro(&mut stream, &psk_cfg.client_id).await?;

    let keys = SendspinNoiseKeys::from_base64(
        &psk_cfg.client_noise_priv_b64,
        &psk_cfg.server_noise_pub_b64,
        &psk_cfg.psk_b64,
    )?;
    let mut transport = NoiseTcpTransport::handshake_initiator(stream, &keys).await?;
    transport
        .send_frame(&SendspinWireFrame::Hello {
            client_id: psk_cfg.client_id.clone(),
            channels: channels as u32,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            codec: "pcm24".to_string(),
        })
        .await?;
    info!(
        "spatialfin-sink connected via Noise KKpsk2 to {} (client_id={})",
        server_addr, psk_cfg.client_id
    );

    let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = ping_interval.tick() => {
                let now_us = clock_boottime_us();
                if transport.send_frame(&SendspinWireFrame::ClockPing { client_local_us: now_us }).await.is_err() {
                    break;
                }
                let buffered = jitter.lock().map(|j| j.buffered_frames() as u32).unwrap_or(0);
                let skew = clock.lock().map(|c| c.drift_ppm.round() as i64).unwrap_or(0);
                if transport.send_frame(&SendspinWireFrame::Heartbeat {
                    client_id: psk_cfg.client_id.clone(),
                    clock_skew_us: skew,
                    underruns: 0,
                    buffered_frames: buffered,
                }).await.is_err() {
                    break;
                }
            }
            frame = transport.recv_frame() => {
                match frame {
                    Ok(SendspinWireFrame::ClockPong { client_local_us, avr_rx_us, avr_tx_us }) => {
                        let t4_us = clock_boottime_us();
                        let offset = (((avr_rx_us - client_local_us) + (avr_tx_us - t4_us)) as f64) * 0.5;
                        if let Ok(mut c) = clock.lock() {
                            c.update(t4_us, offset);
                        }
                    }
                    Ok(SendspinWireFrame::AudioChunk { play_at_avr_us, channels: pkt_ch, pcm_s24le, .. }) => {
                        let ch_use = (pkt_ch as usize).clamp(MIN_SINK_CHANNELS, MAX_SINK_CHANNELS);
                        match unpack_interleaved_s24le(&pcm_s24le, ch_use) {
                            Ok(samples) => {
                                if let Ok(mut j) = jitter.lock() {
                                    j.push_timed_interleaved(play_at_avr_us, &samples);
                                }
                            }
                            Err(e) => warn!("spatialfin-sink bad audio chunk: {}", e),
                        }
                    }
                    Ok(SendspinWireFrame::StreamClear { .. }) => {
                        if let Ok(mut j) = jitter.lock() {
                            j.stream_clear();
                        }
                    }
                    Ok(_) => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok(())
}
