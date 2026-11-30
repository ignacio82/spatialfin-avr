use avr_protocol::ssrf::{resolve_and_pin_url, SsrfPolicy};
use avr_protocol::{RedactedSecret, BUS_SAMPLE_RATE_HZ};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use rubato::{FftFixedInOut, Resampler};
use std::net::SocketAddr;
use std::time::Duration;
use url::Url;

/// Forward-skip drain threshold (bytes): small forward seeks within this window drain the existing
/// keep-alive HTTP response rather than issuing a new `Range` round-trip.
pub const DEFAULT_RANGE_SKIP_THRESHOLD_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone)]
pub enum IngestPacket {
    Compressed {
        codec: String,
        pts_us: i64,
        data: Vec<u8>,
        is_major_sync: bool,
    },
    DecodedPcm {
        pts_us: i64,
        sample_rate_hz: u32,
        channels: u16,
        interleaved: Vec<f32>,
    },
    /// Coupled E-AC-3 JOC (DD+ Atmos) frame carrying FFmpeg's untrimmed 48 kHz core PCM alongside
    /// the raw E-AC-3 syncframe bytes containing `0x5838` EMDF Payload 11 (OAMD) and Payload 14 (JOC).
    Eac3JocFrame {
        pts_us: i64,
        raw_syncframes: Vec<Vec<u8>>,
        core_pcm: Vec<f32>,
        channels: u16,
        sample_rate_hz: u32,
        trim_leading_samples: usize,
    },
}

#[derive(Debug, Clone)]
pub struct RangeReaderConfig {
    pub url: String,
    pub jellyfin_token: Option<RedactedSecret>,
    pub skip_threshold_bytes: u64,
    pub ssrf_policy: SsrfPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeekAction {
    NoOp,
    ForwardDrain(u64),
    RangeRequest(u64),
}

/// Decides whether seeking from `current_pos` to `target_pos` should drain forward on the active
/// keep-alive socket or open a new HTTP `Range` request.
pub fn decide_seek_action(
    current_pos: u64,
    target_pos: u64,
    skip_threshold_bytes: u64,
) -> SeekAction {
    if target_pos == current_pos {
        SeekAction::NoOp
    } else if target_pos > current_pos && (target_pos - current_pos) <= skip_threshold_bytes {
        SeekAction::ForwardDrain(target_pos - current_pos)
    } else {
        SeekAction::RangeRequest(target_pos)
    }
}

/// Builds an SSRF-pinned `reqwest::Client` with redirects disabled outright and pinned DNS
/// resolution for the validated origin.
pub fn build_pinned_http_client(
    url: &Url,
    pinned_addrs: &[SocketAddr],
) -> Result<Client, String> {
    let host = url
        .host_str()
        .ok_or_else(|| "URL missing host".to_string())?;
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30));

    if !pinned_addrs.is_empty() {
        builder = builder.resolve_to_addrs(host, pinned_addrs);
    }

    builder
        .build()
        .map_err(|e| format!("Failed to construct SSRF-pinned HTTP client: {e}"))
}

/// Keep-alive HTTP Range reader enforcing Spec 0 §3 SSRF pinning, `X-Emby-Token` header auth,
/// and zero redirects (rejects 3xx outright).
pub struct HttpRangeIngestClient {
    url: Url,
    client: Client,
    jellyfin_token: Option<RedactedSecret>,
    pub content_length: Option<u64>,
    pub current_offset: u64,
    pub skip_threshold_bytes: u64,
}

impl HttpRangeIngestClient {
    pub async fn connect(cfg: RangeReaderConfig) -> Result<Self, String> {
        let (url, addrs) = resolve_and_pin_url(&cfg.url, &cfg.ssrf_policy)
            .await
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        let client = build_pinned_http_client(&url, &addrs)?;

        let mut req = client.head(url.clone());
        if let Some(ref tok) = cfg.jellyfin_token {
            if !tok.is_empty() {
                req = req.header("X-Emby-Token", tok.expose());
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("HTTP HEAD failed: {e}"))?;
        if resp.status().is_redirection() {
            return Err(format!(
                "url_rejected: HTTP redirect ({}) is forbidden on media ingest",
                resp.status()
            ));
        }
        if !resp.status().is_success() && resp.status() != StatusCode::METHOD_NOT_ALLOWED {
            return Err(format!("HTTP HEAD returned {}", resp.status()));
        }
        let content_length = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        Ok(Self {
            url,
            client,
            jellyfin_token: cfg.jellyfin_token,
            content_length,
            current_offset: 0,
            skip_threshold_bytes: cfg.skip_threshold_bytes,
        })
    }

    /// Reads `[offset, offset + len)` via HTTP `Range` request, rejecting any 3xx redirect.
    pub async fn read_range(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset.saturating_add(len as u64 - 1);
        let mut req = self
            .client
            .get(self.url.clone())
            .header(reqwest::header::RANGE, format!("bytes={}-{}", offset, end));
        if let Some(ref tok) = self.jellyfin_token {
            if !tok.is_empty() {
                req = req.header("X-Emby-Token", tok.expose());
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("HTTP Range GET failed: {e}"))?;
        if resp.status().is_redirection() {
            return Err(format!(
                "url_rejected: HTTP redirect ({}) is forbidden on media ingest",
                resp.status()
            ));
        }
        if resp.status() != StatusCode::PARTIAL_CONTENT && resp.status() != StatusCode::OK {
            return Err(format!("Unexpected HTTP status {} on Range read", resp.status()));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("HTTP body read failed: {e}"))?;
        self.current_offset = offset.saturating_add(bytes.len() as u64);
        Ok(bytes.to_vec())
    }
}

/// Resamples interleaved PCM from any source sample rate (`!= 48 kHz`, e.g., `44.1 kHz` or `96 kHz`)
/// onto the canonical `48 kHz` AVR DSP bus using `rubato`.
pub fn resample_interleaved_to_48k(
    interleaved: &[f32],
    channels: usize,
    source_rate_hz: u32,
) -> Result<Vec<f32>, String> {
    if source_rate_hz == BUS_SAMPLE_RATE_HZ || channels == 0 || interleaved.is_empty() {
        return Ok(interleaved.to_vec());
    }
    let frames = interleaved.len() / channels;
    if frames == 0 {
        return Ok(Vec::new());
    }
    let mut planar: Vec<Vec<f32>> = vec![Vec::with_capacity(frames); channels];
    for f in 0..frames {
        for ch in 0..channels {
            planar[ch].push(interleaved[f * channels + ch]);
        }
    }
    let chunk_size = frames.clamp(64, 1024);
    let mut resampler = FftFixedInOut::<f32>::new(
        source_rate_hz as usize,
        BUS_SAMPLE_RATE_HZ as usize,
        chunk_size,
        channels,
    )
    .map_err(|e| format!("rubato init failed: {e}"))?;

    let in_needed = resampler.input_frames_next();
    let mut out_planar: Vec<Vec<f32>> = vec![Vec::new(); channels];
    let mut pos = 0;
    while pos < frames {
        let mut slice_buf: Vec<Vec<f32>> = Vec::with_capacity(channels);
        for ch_samples in planar.iter().take(channels) {
            let mut v = Vec::with_capacity(in_needed);
            let avail = (frames - pos).min(in_needed);
            v.extend_from_slice(&ch_samples[pos..pos + avail]);
            if avail < in_needed {
                v.resize(in_needed, 0.0);
            }
            slice_buf.push(v);
        }
        let processed = resampler
            .process(&slice_buf, None)
            .map_err(|e| format!("rubato process failed: {e}"))?;
        for (dst, src) in out_planar.iter_mut().zip(processed.iter()).take(channels) {
            dst.extend_from_slice(src);
        }
        pos += in_needed;
    }

    let expected_out_frames =
        ((frames as f64) * (BUS_SAMPLE_RATE_HZ as f64) / (source_rate_hz as f64)).round() as usize;
    let out_frames = out_planar[0].len().min(expected_out_frames);
    let mut out_interleaved = Vec::with_capacity(out_frames * channels);
    for f in 0..out_frames {
        for ch_out in out_planar.iter().take(channels) {
            out_interleaved.push(ch_out[f]);
        }
    }
    Ok(out_interleaved)
}

/// Optional native FFmpeg `libav*` integration compiled in Docker (`--features ffmpeg-native`),
/// applying `protocol_whitelist`, `format_whitelist`, and `drc_scale=0`.
#[cfg(feature = "ffmpeg-native")]
pub mod ffmpeg_native {
    pub fn init_ffmpeg() -> Result<(), String> {
        ffmpeg_next::init().map_err(|e| format!("ffmpeg init failed: {e}"))
    }

    pub fn default_decoder_options() -> ffmpeg_next::Dictionary<'static> {
        let mut dict = ffmpeg_next::Dictionary::new();
        dict.set("drc_scale", "0");
        dict
    }
}

pub use crate::bitstream::BitstreamCodecParams;

/// Raw demuxed compressed packet buffered for stream probing, IEC 61937 packetization,
/// or fast mid-stream LPCM fallback without reopening the HTTP stream.
#[derive(Debug, Clone)]
pub struct RawCompressedPacket {
    pub pts_us: i64,
    pub duration_us: i64,
    pub data: Vec<u8>,
    pub is_major_sync: bool,
}

/// Decoded audio chunk at canonical `48 kHz` (`BUS_SAMPLE_RATE_HZ`) in interleaved `f32`,
/// optionally carrying raw compressed TrueHD packets `(pts_us, bytes, is_major_sync)` for
/// in-process TrueHD Atmos OAMD + 3D VBAP decoding with instant FFmpeg PCM bed fallback.
#[derive(Debug, Clone)]
pub struct DecodedAudioChunk {
    pub pts_us: i64,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub interleaved_48k: Vec<f32>,
    pub raw_truehd_packets: Vec<(i64, Vec<u8>, bool)>,
    pub raw_eac3_packets: Vec<Vec<u8>>,
    pub trim_leading_samples: usize,
}

/// Continuous streaming audio decoder interface consumed by `runtime.rs`.
pub trait AudioSourceStream: Send {
    fn next_chunk_48k(&mut self) -> Result<Option<DecodedAudioChunk>, String>;
    fn codec_name(&self) -> &str;
    fn codec_profile(&self) -> i32 {
        -1
    }
    fn sample_rate_hz(&self) -> u32 {
        BUS_SAMPLE_RATE_HZ
    }
    fn probe_initial_packets(
        &mut self,
        _max_packets: usize,
        _max_bytes: usize,
    ) -> Result<Vec<RawCompressedPacket>, String> {
        Ok(Vec::new())
    }
    fn push_front_raw_packets(&mut self, _pkts: Vec<RawCompressedPacket>) {}
    fn next_raw_packet(&mut self) -> Result<Option<RawCompressedPacket>, String> {
        Ok(None)
    }
    fn bitstream_codec_params(&self) -> Option<BitstreamCodecParams> {
        None
    }
}

/// Stateful streaming 48 kHz resampler handling arbitrary input frame counts without boundary clicks.
pub struct StreamingResampler48k {
    source_rate_hz: u32,
    channels: usize,
    resampler: Option<FftFixedInOut<f32>>,
    pending_planar: Vec<Vec<f32>>,
}

impl StreamingResampler48k {
    pub fn new(source_rate_hz: u32, channels: usize) -> Result<Self, String> {
        if channels == 0 {
            return Err("Audio stream has 0 channels".to_string());
        }
        let resampler = if source_rate_hz == BUS_SAMPLE_RATE_HZ {
            None
        } else {
            Some(
                FftFixedInOut::<f32>::new(
                    source_rate_hz as usize,
                    BUS_SAMPLE_RATE_HZ as usize,
                    1024,
                    channels,
                )
                .map_err(|e| format!("Streaming rubato init failed: {e}"))?,
            )
        };
        Ok(Self {
            source_rate_hz,
            channels,
            resampler,
            pending_planar: vec![Vec::new(); channels],
        })
    }

    pub fn push_interleaved(&mut self, interleaved: &[f32]) -> Result<Vec<f32>, String> {
        if self.resampler.is_none() {
            return Ok(interleaved.to_vec());
        }
        let res = self.resampler.as_mut().unwrap();
        let frames = interleaved.len() / self.channels;
        for f in 0..frames {
            for ch in 0..self.channels {
                self.pending_planar[ch].push(interleaved[f * self.channels + ch]);
            }
        }
        let mut out_interleaved = Vec::new();
        loop {
            let needed = res.input_frames_next();
            if self.pending_planar[0].len() < needed {
                break;
            }
            let slice_buf: Vec<Vec<f32>> = self
                .pending_planar
                .iter_mut()
                .map(|ch_vec| ch_vec.drain(..needed).collect())
                .collect();
            let processed = res
                .process(&slice_buf, None)
                .map_err(|e| format!("Streaming rubato process failed: {e}"))?;
            let out_frames = processed[0].len();
            out_interleaved.reserve(out_frames * self.channels);
            for f in 0..out_frames {
                for ch_out in processed.iter().take(self.channels) {
                    out_interleaved.push(ch_out[f]);
                }
            }
        }
        Ok(out_interleaved)
    }

    pub fn flush(&mut self) -> Result<Vec<f32>, String> {
        let Some(ref mut res) = self.resampler else {
            return Ok(Vec::new());
        };
        let rem = self.pending_planar[0].len();
        if rem == 0 {
            return Ok(Vec::new());
        }
        let needed = res.input_frames_next();
        for ch_vec in &mut self.pending_planar {
            ch_vec.resize(needed, 0.0);
        }
        let slice_buf = std::mem::replace(&mut self.pending_planar, vec![Vec::new(); self.channels]);
        let processed = res
            .process(&slice_buf, None)
            .map_err(|e| format!("Streaming rubato flush failed: {e}"))?;
        let expected_out = ((rem as f64) * (BUS_SAMPLE_RATE_HZ as f64)
            / (self.source_rate_hz as f64))
            .round() as usize;
        let out_frames = processed[0].len().min(expected_out);
        let mut out_interleaved = Vec::with_capacity(out_frames * self.channels);
        for f in 0..out_frames {
            for ch_out in processed.iter().take(self.channels) {
                out_interleaved.push(ch_out[f]);
            }
        }
        Ok(out_interleaved)
    }
}

/// Opens a continuous streaming decoder (`FfmpegAudioDecoder` when built with `--features ffmpeg-native`,
/// or `WavStreamDecoder` for host builds and WAV streams).
///
/// Must be called from a synchronous context (such as the dedicated `spatialfin-dsp-rt` OS thread)
/// because `rt_handle.block_on(...)` drives the SSRF-pinned `reqwest` range client.
pub fn open_audio_source_stream_blocking(
    cfg: RangeReaderConfig,
    codec_hint: String,
    audio_stream_index: i32,
    start_pts_us: i64,
    rt_handle: tokio::runtime::Handle,
) -> Result<Box<dyn AudioSourceStream>, String> {
    let reader = rt_handle.block_on(HttpRangeIngestClient::connect(cfg))?;
    #[cfg(feature = "ffmpeg-native")]
    {
        match ffmpeg_decoder::FfmpegAudioDecoder::open(
            reader,
            codec_hint,
            audio_stream_index,
            start_pts_us,
            rt_handle,
        ) {
            Ok(dec) => Ok(Box::new(dec)),
            Err(e) => Err(e),
        }
    }
    #[cfg(not(feature = "ffmpeg-native"))]
    {
        let _ = audio_stream_index;
        let dec = WavStreamDecoder::open(reader, codec_hint, start_pts_us, rt_handle)?;
        Ok(Box::new(dec))
    }
}

/// Chunked WAV HTTP Range streamer for host tests and uncompressed WAV sources.
pub struct WavStreamDecoder {
    reader: HttpRangeIngestClient,
    rt_handle: tokio::runtime::Handle,
    codec: String,
    channels: u16,
    sample_rate_hz: u32,
    bits_per_sample: u16,
    is_float: bool,
    data_offset: u64,
    data_end: u64,
    cursor: u64,
    next_pts_us: i64,
    resampler: StreamingResampler48k,
    flushed: bool,
}

impl WavStreamDecoder {
    pub fn open(
        mut reader: HttpRangeIngestClient,
        codec_hint: String,
        start_pts_us: i64,
        rt_handle: tokio::runtime::Handle,
    ) -> Result<Self, String> {
        let header_len = reader
            .content_length
            .unwrap_or(64 * 1024)
            .min(64 * 1024) as usize;
        let hdr = rt_handle.block_on(reader.read_range(0, header_len))?;
        if hdr.len() < 44 || &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
            return Err("Stream is not WAV and ffmpeg-native feature is disabled".to_string());
        }

        let mut pos = 12usize;
        let mut channels = 0u16;
        let mut sample_rate_hz = 0u32;
        let mut bits_per_sample = 0u16;
        let mut audio_format = 1u16;
        let mut data_offset = 0u64;
        let mut data_size = 0u64;

        while pos + 8 <= hdr.len() {
            let chunk_id = &hdr[pos..pos + 4];
            let chunk_size = u32::from_le_bytes(hdr[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let body_start = pos + 8;
            if chunk_id == b"fmt " && body_start + 16 <= hdr.len() {
                audio_format = u16::from_le_bytes(hdr[body_start..body_start + 2].try_into().unwrap());
                channels = u16::from_le_bytes(hdr[body_start + 2..body_start + 4].try_into().unwrap());
                sample_rate_hz =
                    u32::from_le_bytes(hdr[body_start + 4..body_start + 8].try_into().unwrap());
                bits_per_sample =
                    u16::from_le_bytes(hdr[body_start + 14..body_start + 16].try_into().unwrap());
                if audio_format == 0xFFFE && body_start + 26 <= hdr.len() {
                    audio_format =
                        u16::from_le_bytes(hdr[body_start + 24..body_start + 26].try_into().unwrap());
                }
            } else if chunk_id == b"data" {
                data_offset = body_start as u64;
                data_size = chunk_size as u64;
                break;
            }
            pos = body_start.saturating_add(chunk_size + (chunk_size % 2));
        }

        if data_offset == 0 || channels == 0 || sample_rate_hz == 0 {
            return Err("Incomplete RIFF/WAVE header".to_string());
        }
        let is_float = audio_format == 3;
        let frame_bytes = (channels as u64) * ((bits_per_sample as u64).max(8) / 8);
        let available_size = reader
            .content_length
            .map(|cl| cl.saturating_sub(data_offset))
            .unwrap_or(data_size)
            .min(if data_size > 0 { data_size } else { u64::MAX });
        let data_end = data_offset.saturating_add(available_size);

        let skip_frames =
            ((start_pts_us.max(0) as f64) * (sample_rate_hz as f64) / 1_000_000.0).round() as u64;
        let cursor = data_offset
            .saturating_add(skip_frames.saturating_mul(frame_bytes))
            .min(data_end);
        let resampler = StreamingResampler48k::new(sample_rate_hz, channels as usize)?;

        Ok(Self {
            reader,
            rt_handle,
            codec: codec_hint,
            channels,
            sample_rate_hz,
            bits_per_sample,
            is_float,
            data_offset,
            data_end,
            cursor,
            next_pts_us: start_pts_us.max(0),
            resampler,
            flushed: false,
        })
    }
}

impl AudioSourceStream for WavStreamDecoder {
    fn codec_name(&self) -> &str {
        &self.codec
    }

    fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    fn next_chunk_48k(&mut self) -> Result<Option<DecodedAudioChunk>, String> {
        let bytes_per_sample = (self.bits_per_sample as usize / 8).max(1);
        let frame_bytes = bytes_per_sample * self.channels as usize;
        if self.cursor >= self.data_end {
            if !self.flushed {
                self.flushed = true;
                let tail = self.resampler.flush()?;
                if !tail.is_empty() {
                    return Ok(Some(DecodedAudioChunk {
                        pts_us: self.next_pts_us,
                        sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                        channels: self.channels,
                        interleaved_48k: tail,
                        raw_truehd_packets: Vec::new(),
                        raw_eac3_packets: Vec::new(),
                        trim_leading_samples: 0,
                    }));
                }
            }
            return Ok(None);
        }

        let want_frames = 2048usize;
        let raw_want = (want_frames * frame_bytes).min((self.data_end - self.cursor) as usize);
        let aligned = (raw_want / frame_bytes) * frame_bytes;
        if aligned == 0 {
            self.cursor = self.data_end;
            return self.next_chunk_48k();
        }

        let raw = self.rt_handle.block_on(self.reader.read_range(self.cursor, aligned))?;
        if raw.is_empty() {
            self.cursor = self.data_end;
            return self.next_chunk_48k();
        }
        let usable = (raw.len() / frame_bytes) * frame_bytes;
        self.cursor += usable as u64;

        let mut samples = Vec::with_capacity(usable / bytes_per_sample);
        if self.is_float && self.bits_per_sample == 32 {
            for b in raw[..usable].chunks_exact(4) {
                samples.push(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            }
        } else if self.bits_per_sample == 16 {
            for b in raw[..usable].chunks_exact(2) {
                samples.push(i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0);
            }
        } else if self.bits_per_sample == 24 {
            for b in raw[..usable].chunks_exact(3) {
                let mut v = (b[0] as u32) | ((b[1] as u32) << 8) | ((b[2] as u32) << 16);
                if (v & 0x0080_0000) != 0 {
                    v |= 0xFF00_0000;
                }
                samples.push((v as i32) as f32 / 8_388_608.0);
            }
        } else if self.bits_per_sample == 32 {
            for b in raw[..usable].chunks_exact(4) {
                samples.push(i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0);
            }
        } else {
            return Err(format!("Unsupported WAV bit depth {}", self.bits_per_sample));
        }

        let _ = (self.data_offset, self.sample_rate_hz);
        let chunk_pts = self.next_pts_us;
        let out_48k = self.resampler.push_interleaved(&samples)?;
        let out_frames = out_48k.len() / self.channels as usize;
        self.next_pts_us += (out_frames as i64) * 1_000_000 / BUS_SAMPLE_RATE_HZ as i64;
        if out_48k.is_empty() {
            return self.next_chunk_48k();
        }
        Ok(Some(DecodedAudioChunk {
            pts_us: chunk_pts,
            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
            channels: self.channels,
            interleaved_48k: out_48k,
            raw_truehd_packets: Vec::new(),
            raw_eac3_packets: Vec::new(),
            trim_leading_samples: 0,
        }))
    }
}

#[cfg(feature = "ffmpeg-native")]
pub mod ffmpeg_decoder {
    use super::{
        decide_seek_action, AudioSourceStream, BitstreamCodecParams, DecodedAudioChunk,
        HttpRangeIngestClient, RawCompressedPacket, SeekAction, StreamingResampler48k,
        DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
    };
    use avr_protocol::BUS_SAMPLE_RATE_HZ;
    use ffmpeg_sys_next::*;
    use std::collections::VecDeque;
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::ptr;

    const AVIO_BUF_SIZE: usize = 64 * 1024;
    const HTTP_READAHEAD_SIZE: usize = 256 * 1024;
    const SEEK_SET: c_int = 0;
    const SEEK_CUR: c_int = 1;
    const SEEK_END: c_int = 2;

    struct AvioReaderState {
        client: HttpRangeIngestClient,
        rt_handle: tokio::runtime::Handle,
        cache: Vec<u8>,
        cache_start: u64,
        pos: u64,
        content_length: Option<u64>,
    }

    impl AvioReaderState {
        fn read_into(&mut self, dst: &mut [u8]) -> Result<usize, String> {
            if let Some(len) = self.content_length {
                if self.pos >= len {
                    return Ok(0);
                }
            }

            let cache_end = self.cache_start.saturating_add(self.cache.len() as u64);
            if self.pos < self.cache_start || self.pos >= cache_end {
                let want = match self.content_length {
                    Some(len) => HTTP_READAHEAD_SIZE.min((len - self.pos) as usize),
                    None => HTTP_READAHEAD_SIZE,
                };
                if want == 0 {
                    return Ok(0);
                }
                let data = self.rt_handle.block_on(self.client.read_range(self.pos, want))?;
                if data.is_empty() {
                    return Ok(0);
                }
                self.cache_start = self.pos;
                self.cache = data;
            }

            let off = (self.pos - self.cache_start) as usize;
            let avail = (self.cache.len() - off).min(dst.len());
            dst[..avail].copy_from_slice(&self.cache[off..off + avail]);
            self.pos += avail as u64;
            Ok(avail)
        }

        fn seek_to(&mut self, offset: i64, whence: c_int) -> i64 {
            if (whence & AVSEEK_SIZE) != 0 {
                return self.content_length.map(|l| l as i64).unwrap_or(-1);
            }
            let base = whence & !AVSEEK_SIZE;
            let target: i64 = match base {
                SEEK_SET => offset,
                SEEK_CUR => (self.pos as i64).saturating_add(offset),
                SEEK_END => {
                    let Some(len) = self.content_length else {
                        return -1;
                    };
                    (len as i64).saturating_add(offset)
                }
                _ => return -1,
            };
            if target < 0 {
                return -1;
            }
            let target_u64 = target as u64;
            if let Some(len) = self.content_length {
                if target_u64 > len {
                    return -1;
                }
            }
            let cache_end = self.cache_start.saturating_add(self.cache.len() as u64);
            if target_u64 >= self.cache_start && target_u64 < cache_end {
                self.pos = target_u64;
                return target;
            }
            match decide_seek_action(self.pos, target_u64, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES) {
                SeekAction::NoOp => target,
                SeekAction::ForwardDrain(_) | SeekAction::RangeRequest(_) => {
                    self.pos = target_u64;
                    self.cache.clear();
                    self.cache_start = target_u64;
                    target
                }
            }
        }
    }

    unsafe extern "C" fn avio_read_cb(opaque: *mut c_void, buf: *mut u8, buf_size: c_int) -> c_int {
        if opaque.is_null() || buf.is_null() || buf_size <= 0 {
            return AVERROR_EXTERNAL;
        }
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let state = &mut *(opaque as *mut AvioReaderState);
            let dst = std::slice::from_raw_parts_mut(buf, buf_size as usize);
            match state.read_into(dst) {
                Ok(0) => AVERROR_EOF,
                Ok(n) => n as c_int,
                Err(_) => AVERROR_EXTERNAL,
            }
        }))
        .unwrap_or(AVERROR_EXTERNAL)
    }

    unsafe extern "C" fn avio_seek_cb(opaque: *mut c_void, offset: i64, whence: c_int) -> i64 {
        if opaque.is_null() {
            return -1;
        }
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let state = &mut *(opaque as *mut AvioReaderState);
            state.seek_to(offset, whence)
        }))
        .unwrap_or(-1)
    }

    unsafe extern "C" fn reject_io_open(
        _s: *mut AVFormatContext,
        _pb: *mut *mut AVIOContext,
        _url: *const c_char,
        _flags: c_int,
        _options: *mut *mut AVDictionary,
    ) -> c_int {
        AVERROR_EXTERNAL
    }

    /// Continuous in-process FFmpeg audio decoder using a custom SSRF-pinned `AVIOContext`.
    pub struct FfmpegAudioDecoder {
        fmt_ctx: *mut AVFormatContext,
        avio_ctx: *mut AVIOContext,
        opaque_ptr: *mut AvioReaderState,
        codec_ctx: *mut AVCodecContext,
        pkt: *mut AVPacket,
        frame: *mut AVFrame,
        stream_index: c_int,
        time_base: AVRational,
        base_start_pts_us: i64,
        trim_until_pts_us: i64,
        next_pts_us: i64,
        channels: u16,
        codec_name: String,
        codec_profile: i32,
        source_sample_rate_hz: u32,
        codec_params: BitstreamCodecParams,
        replay_queue: VecDeque<RawCompressedPacket>,
        is_eac3: bool,
        resampler: Option<StreamingResampler48k>,
        pending_raw_truehd: Vec<(i64, Vec<u8>, bool)>,
        pending_raw_eac3: Vec<Vec<u8>>,
        demux_eof: bool,
        eof_fed: bool,
        flushed: bool,
    }

    // SAFETY: `FfmpegAudioDecoder` owns all libav contexts exclusively and is moved onto a single
    // dedicated `spatialfin-dsp-rt` thread (`AudioSourceStream: Send`).
    unsafe impl Send for FfmpegAudioDecoder {}

    impl FfmpegAudioDecoder {
        pub fn open(
            client: HttpRangeIngestClient,
            codec_hint: String,
            requested_stream_index: i32,
            start_pts_us: i64,
            rt_handle: tokio::runtime::Handle,
        ) -> Result<Self, String> {
            super::ffmpeg_native::init_ffmpeg()?;

            let content_length = client.content_length;
            let state = Box::new(AvioReaderState {
                client,
                rt_handle,
                cache: Vec::new(),
                cache_start: 0,
                pos: 0,
                content_length,
            });
            let opaque_ptr = Box::into_raw(state);

            unsafe {
                let io_buf = av_malloc(AVIO_BUF_SIZE) as *mut u8;
                if io_buf.is_null() {
                    drop(Box::from_raw(opaque_ptr));
                    return Err("av_malloc failed for AVIO buffer".to_string());
                }
                let mut avio_ctx = avio_alloc_context(
                    io_buf,
                    AVIO_BUF_SIZE as c_int,
                    0,
                    opaque_ptr as *mut c_void,
                    Some(avio_read_cb),
                    None,
                    Some(avio_seek_cb),
                );
                if avio_ctx.is_null() {
                    av_free(io_buf as *mut c_void);
                    drop(Box::from_raw(opaque_ptr));
                    return Err("avio_alloc_context failed".to_string());
                }
                (*avio_ctx).seekable = AVIO_SEEKABLE_NORMAL as c_int;

                let mut fmt_ctx = avformat_alloc_context();
                if fmt_ctx.is_null() {
                    av_freep(&mut (*avio_ctx).buffer as *mut _ as *mut c_void);
                    avio_context_free(&mut avio_ctx);
                    drop(Box::from_raw(opaque_ptr));
                    return Err("avformat_alloc_context failed".to_string());
                }
                (*fmt_ctx).pb = avio_ctx;
                (*fmt_ctx).flags |= AVFMT_FLAG_CUSTOM_IO as c_int;
                (*fmt_ctx).io_open = Some(reject_io_open);

                let mut fmt_opts: *mut AVDictionary = ptr::null_mut();
                let k_proto = CString::new("protocol_whitelist").unwrap();
                let v_proto = CString::new("file,pipe").unwrap();
                av_dict_set(&mut fmt_opts, k_proto.as_ptr(), v_proto.as_ptr(), 0);

                let open_ret = avformat_open_input(&mut fmt_ctx, ptr::null(), ptr::null(), &mut fmt_opts);
                if !fmt_opts.is_null() {
                    av_dict_free(&mut fmt_opts);
                }
                if open_ret < 0 {
                    av_freep(&mut (*avio_ctx).buffer as *mut _ as *mut c_void);
                    avio_context_free(&mut avio_ctx);
                    drop(Box::from_raw(opaque_ptr));
                    return Err(format!("avformat_open_input failed: {}", open_ret));
                }

                let cleanup_fail = |fmt_c: *mut *mut AVFormatContext,
                                    avio_c: *mut *mut AVIOContext,
                                    op: *mut AvioReaderState| {
                    avformat_close_input(fmt_c);
                    if !(*avio_c).is_null() {
                        av_freep(&mut (**avio_c).buffer as *mut _ as *mut c_void);
                        avio_context_free(avio_c);
                    }
                    drop(Box::from_raw(op));
                };

                if avformat_find_stream_info(fmt_ctx, ptr::null_mut()) < 0 {
                    cleanup_fail(&mut fmt_ctx, &mut avio_ctx, opaque_ptr);
                    return Err("avformat_find_stream_info failed".to_string());
                }

                let nb_streams = (*fmt_ctx).nb_streams as usize;
                let streams = std::slice::from_raw_parts((*fmt_ctx).streams, nb_streams);
                let chosen_idx: c_int = if requested_stream_index >= 0
                    && (requested_stream_index as usize) < nb_streams
                    && (*(*streams[requested_stream_index as usize]).codecpar).codec_type
                        == AVMediaType::AVMEDIA_TYPE_AUDIO
                {
                    requested_stream_index as c_int
                } else {
                    let best = av_find_best_stream(
                        fmt_ctx,
                        AVMediaType::AVMEDIA_TYPE_AUDIO,
                        -1,
                        -1,
                        ptr::null_mut(),
                        0,
                    );
                    if best < 0 {
                        cleanup_fail(&mut fmt_ctx, &mut avio_ctx, opaque_ptr);
                        return Err("No audio stream found in media container".to_string());
                    }
                    best
                };

                for (idx, &st) in streams.iter().enumerate() {
                    if idx as c_int != chosen_idx {
                        (*st).discard = AVDiscard::AVDISCARD_ALL;
                    }
                }

                let st = streams[chosen_idx as usize];
                let time_base = (*st).time_base;
                let codecpar = (*st).codecpar;
                let decoder = avcodec_find_decoder((*codecpar).codec_id);
                if decoder.is_null() {
                    cleanup_fail(&mut fmt_ctx, &mut avio_ctx, opaque_ptr);
                    return Err("No FFmpeg decoder available for audio codec".to_string());
                }

                let detected_codec = if !(*decoder).name.is_null() {
                    CStr::from_ptr((*decoder).name)
                        .to_string_lossy()
                        .into_owned()
                } else {
                    codec_hint
                };

                let mut codec_ctx = avcodec_alloc_context3(decoder);
                if codec_ctx.is_null() {
                    cleanup_fail(&mut fmt_ctx, &mut avio_ctx, opaque_ptr);
                    return Err("avcodec_alloc_context3 failed".to_string());
                }
                if avcodec_parameters_to_context(codec_ctx, codecpar) < 0 {
                    avcodec_free_context(&mut codec_ctx);
                    cleanup_fail(&mut fmt_ctx, &mut avio_ctx, opaque_ptr);
                    return Err("avcodec_parameters_to_context failed".to_string());
                }

                let mut dec_opts: *mut AVDictionary = ptr::null_mut();
                let k_drc = CString::new("drc_scale").unwrap();
                let v_zero = CString::new("0").unwrap();
                av_dict_set(&mut dec_opts, k_drc.as_ptr(), v_zero.as_ptr(), 0);
                let open_dec = avcodec_open2(codec_ctx, decoder, &mut dec_opts);
                if !dec_opts.is_null() {
                    av_dict_free(&mut dec_opts);
                }
                if open_dec < 0 {
                    avcodec_free_context(&mut codec_ctx);
                    cleanup_fail(&mut fmt_ctx, &mut avio_ctx, opaque_ptr);
                    return Err(format!("avcodec_open2 failed: {}", open_dec));
                }

                let pkt = av_packet_alloc();
                let frame = av_frame_alloc();
                if pkt.is_null() || frame.is_null() {
                    if !pkt.is_null() {
                        let mut p = pkt;
                        av_packet_free(&mut p);
                    }
                    if !frame.is_null() {
                        let mut f = frame;
                        av_frame_free(&mut f);
                    }
                    avcodec_free_context(&mut codec_ctx);
                    cleanup_fail(&mut fmt_ctx, &mut avio_ctx, opaque_ptr);
                    return Err("Failed to allocate AVPacket/AVFrame".to_string());
                }

                let base_start_pts_us = if (*fmt_ctx).start_time != AV_NOPTS_VALUE {
                    (*fmt_ctx).start_time
                } else {
                    0
                };

                let clamped_start = start_pts_us.max(0);
                if clamped_start > 0 {
                    let target_tb = av_rescale_q(
                        clamped_start.saturating_add(base_start_pts_us),
                        AVRational {
                            num: 1,
                            den: 1_000_000,
                        },
                        time_base,
                    );
                    if av_seek_frame(fmt_ctx, chosen_idx, target_tb, AVSEEK_FLAG_BACKWARD as c_int)
                        >= 0
                    {
                        avcodec_flush_buffers(codec_ctx);
                    }
                }

                let is_eac3 = (*codecpar).codec_id == AVCodecID::AV_CODEC_ID_EAC3
                    || detected_codec.eq_ignore_ascii_case("eac3");
                let init_channels = (*codecpar)
                    .ch_layout
                    .nb_channels
                    .max((*codecpar).channels)
                    .max(1) as u16;
                let source_sample_rate_hz = (*codecpar).sample_rate.max(0) as u32;
                let codec_profile = (*codecpar).profile;
                let extradata =
                    if !(*codecpar).extradata.is_null() && (*codecpar).extradata_size > 0 {
                        std::slice::from_raw_parts(
                            (*codecpar).extradata,
                            (*codecpar).extradata_size as usize,
                        )
                        .to_vec()
                    } else {
                        Vec::new()
                    };
                let codec_params = BitstreamCodecParams {
                    codec_id_raw: (*codecpar).codec_id as u32,
                    codec_name: detected_codec.clone(),
                    sample_rate_hz: source_sample_rate_hz,
                    channels: init_channels as u32,
                    profile: codec_profile,
                    channel_layout_u64: (*codecpar).channel_layout,
                    extradata,
                };
                Ok(Self {
                    fmt_ctx,
                    avio_ctx,
                    opaque_ptr,
                    codec_ctx,
                    pkt,
                    frame,
                    stream_index: chosen_idx,
                    time_base,
                    base_start_pts_us,
                    trim_until_pts_us: clamped_start,
                    next_pts_us: clamped_start,
                    channels: init_channels,
                    codec_name: detected_codec,
                    codec_profile,
                    source_sample_rate_hz,
                    codec_params,
                    replay_queue: VecDeque::new(),
                    is_eac3,
                    resampler: None,
                    pending_raw_truehd: Vec::new(),
                    pending_raw_eac3: Vec::new(),
                    demux_eof: false,
                    eof_fed: false,
                    flushed: false,
                })
            }
        }

        unsafe fn extract_frame_interleaved_f32(&self) -> Result<(Vec<f32>, u16, u32), String> {
            let nb_samples = (*self.frame).nb_samples.max(0) as usize;
            let ch_count = (*self.frame)
                .ch_layout
                .nb_channels
                .max((*self.codec_ctx).ch_layout.nb_channels)
                .max(1) as usize;
            let sample_rate = (*self.frame)
                .sample_rate
                .max((*self.codec_ctx).sample_rate)
                .max(1) as u32;
            let fmt = (*self.frame).format;
            let mut out = vec![0.0_f32; nb_samples * ch_count];
            if nb_samples == 0 {
                return Ok((out, ch_count as u16, sample_rate));
            }

            if fmt == AVSampleFormat::AV_SAMPLE_FMT_FLTP as c_int {
                for ch in 0..ch_count {
                    let ptr = (*self.frame).extended_data.add(ch).read() as *const f32;
                    if !ptr.is_null() {
                        let plane = std::slice::from_raw_parts(ptr, nb_samples);
                        for (s, &v) in plane.iter().enumerate() {
                            out[s * ch_count + ch] = v;
                        }
                    }
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_FLT as c_int {
                let ptr = (*self.frame).data[0] as *const f32;
                if !ptr.is_null() {
                    out.copy_from_slice(std::slice::from_raw_parts(ptr, nb_samples * ch_count));
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_S16P as c_int {
                for ch in 0..ch_count {
                    let ptr = (*self.frame).extended_data.add(ch).read() as *const i16;
                    if !ptr.is_null() {
                        let plane = std::slice::from_raw_parts(ptr, nb_samples);
                        for (s, &v) in plane.iter().enumerate() {
                            out[s * ch_count + ch] = v as f32 / 32768.0;
                        }
                    }
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_S16 as c_int {
                let ptr = (*self.frame).data[0] as *const i16;
                if !ptr.is_null() {
                    let src = std::slice::from_raw_parts(ptr, nb_samples * ch_count);
                    for (dst, &v) in out.iter_mut().zip(src.iter()) {
                        *dst = v as f32 / 32768.0;
                    }
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_S32P as c_int {
                for ch in 0..ch_count {
                    let ptr = (*self.frame).extended_data.add(ch).read() as *const i32;
                    if !ptr.is_null() {
                        let plane = std::slice::from_raw_parts(ptr, nb_samples);
                        for (s, &v) in plane.iter().enumerate() {
                            out[s * ch_count + ch] = v as f32 / 2_147_483_648.0;
                        }
                    }
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_S32 as c_int {
                let ptr = (*self.frame).data[0] as *const i32;
                if !ptr.is_null() {
                    let src = std::slice::from_raw_parts(ptr, nb_samples * ch_count);
                    for (dst, &v) in out.iter_mut().zip(src.iter()) {
                        *dst = v as f32 / 2_147_483_648.0;
                    }
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_DBLP as c_int {
                for ch in 0..ch_count {
                    let ptr = (*self.frame).extended_data.add(ch).read() as *const f64;
                    if !ptr.is_null() {
                        let plane = std::slice::from_raw_parts(ptr, nb_samples);
                        for (s, &v) in plane.iter().enumerate() {
                            out[s * ch_count + ch] = v as f32;
                        }
                    }
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_DBL as c_int {
                let ptr = (*self.frame).data[0] as *const f64;
                if !ptr.is_null() {
                    let src = std::slice::from_raw_parts(ptr, nb_samples * ch_count);
                    for (dst, &v) in out.iter_mut().zip(src.iter()) {
                        *dst = v as f32;
                    }
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_U8P as c_int {
                for ch in 0..ch_count {
                    let ptr = (*self.frame).extended_data.add(ch).read() as *const u8;
                    if !ptr.is_null() {
                        let plane = std::slice::from_raw_parts(ptr, nb_samples);
                        for (s, &v) in plane.iter().enumerate() {
                            out[s * ch_count + ch] = (v as f32 - 128.0) / 128.0;
                        }
                    }
                }
            } else if fmt == AVSampleFormat::AV_SAMPLE_FMT_U8 as c_int {
                let ptr = (*self.frame).data[0] as *const u8;
                if !ptr.is_null() {
                    let src = std::slice::from_raw_parts(ptr, nb_samples * ch_count);
                    for (dst, &v) in out.iter_mut().zip(src.iter()) {
                        *dst = (v as f32 - 128.0) / 128.0;
                    }
                }
            } else {
                return Err(format!("Unsupported FFmpeg AVSampleFormat {}", fmt));
            }

            Ok((out, ch_count as u16, sample_rate))
        }
        unsafe fn demux_from_avformat_only(&mut self) -> Result<Option<RawCompressedPacket>, String> {
            if self.demux_eof {
                return Ok(None);
            }
            loop {
                let rd = av_read_frame(self.fmt_ctx, self.pkt);
                if rd == AVERROR_EOF {
                    self.demux_eof = true;
                    return Ok(None);
                }
                if rd < 0 {
                    return Err(format!("av_read_frame error: {}", rd));
                }
                let is_target = (*self.pkt).stream_index == self.stream_index;
                if !is_target {
                    av_packet_unref(self.pkt);
                    continue;
                }
                let pts_us = if (*self.pkt).pts != AV_NOPTS_VALUE {
                    av_rescale_q(
                        (*self.pkt).pts,
                        self.time_base,
                        AVRational {
                            num: 1,
                            den: 1_000_000,
                        },
                    ) - self.base_start_pts_us
                } else if (*self.pkt).dts != AV_NOPTS_VALUE {
                    av_rescale_q(
                        (*self.pkt).dts,
                        self.time_base,
                        AVRational {
                            num: 1,
                            den: 1_000_000,
                        },
                    ) - self.base_start_pts_us
                } else {
                    self.next_pts_us
                };
                let duration_us = if (*self.pkt).duration > 0 {
                    av_rescale_q(
                        (*self.pkt).duration,
                        self.time_base,
                        AVRational {
                            num: 1,
                            den: 1_000_000,
                        },
                    )
                } else {
                    0
                };
                let data = if !(*self.pkt).data.is_null() && (*self.pkt).size > 0 {
                    std::slice::from_raw_parts((*self.pkt).data, (*self.pkt).size as usize)
                        .to_vec()
                } else {
                    Vec::new()
                };
                av_packet_unref(self.pkt);
                if data.is_empty() {
                    continue;
                }
                let is_major_sync = self.codec_name.eq_ignore_ascii_case("truehd")
                    && crate::truehd_vbap::is_truehd_major_sync(&data);
                return Ok(Some(RawCompressedPacket {
                    pts_us,
                    duration_us,
                    data,
                    is_major_sync,
                }));
            }
        }
    }

    impl AudioSourceStream for FfmpegAudioDecoder {
        fn codec_name(&self) -> &str {
            &self.codec_name
        }

        fn codec_profile(&self) -> i32 {
            self.codec_profile
        }

        fn sample_rate_hz(&self) -> u32 {
            self.source_sample_rate_hz
        }

        fn bitstream_codec_params(&self) -> Option<BitstreamCodecParams> {
            Some(self.codec_params.clone())
        }

        fn probe_initial_packets(
            &mut self,
            max_packets: usize,
            max_bytes: usize,
        ) -> Result<Vec<RawCompressedPacket>, String> {
            let mut total_bytes: usize = self.replay_queue.iter().map(|p| p.data.len()).sum();
            while self.replay_queue.len() < max_packets && total_bytes < max_bytes {
                let Some(pkt) = (unsafe { self.demux_from_avformat_only()? }) else {
                    break;
                };
                total_bytes = total_bytes.saturating_add(pkt.data.len());
                self.replay_queue.push_back(pkt);
            }
            Ok(self.replay_queue.iter().cloned().collect())
        }

        fn push_front_raw_packets(&mut self, pkts: Vec<RawCompressedPacket>) {
            for pkt in pkts.into_iter().rev() {
                self.replay_queue.push_front(pkt);
            }
        }

        fn next_raw_packet(&mut self) -> Result<Option<RawCompressedPacket>, String> {
            if let Some(pkt) = self.replay_queue.pop_front() {
                return Ok(Some(pkt));
            }
            unsafe { self.demux_from_avformat_only() }
        }

        fn next_chunk_48k(&mut self) -> Result<Option<DecodedAudioChunk>, String> {
            let eagain_neg = -libc_eagain();
            unsafe {
                loop {
                    let rx_ret = avcodec_receive_frame(self.codec_ctx, self.frame);
                    if rx_ret == 0 {
                        let (mut raw_f32, chs, sr) = self.extract_frame_interleaved_f32()?;
                        self.channels = chs;
                        let nb_samples = raw_f32.len() / chs as usize;
                        let frame_ts = if (*self.frame).best_effort_timestamp != AV_NOPTS_VALUE {
                            av_rescale_q(
                                (*self.frame).best_effort_timestamp,
                                self.time_base,
                                AVRational {
                                    num: 1,
                                    den: 1_000_000,
                                },
                            ) - self.base_start_pts_us
                        } else if (*self.frame).pts != AV_NOPTS_VALUE {
                            av_rescale_q(
                                (*self.frame).pts,
                                self.time_base,
                                AVRational {
                                    num: 1,
                                    den: 1_000_000,
                                },
                            ) - self.base_start_pts_us
                        } else {
                            self.next_pts_us
                        };
                        av_frame_unref(self.frame);

                        if nb_samples == 0 {
                            continue;
                        }

                        // Pre-roll trim after backward seek
                        let mut trim_leading_samples = 0usize;
                        let keep_untrimmed_for_joc = self.is_eac3 && sr == BUS_SAMPLE_RATE_HZ;
                        if frame_ts < self.trim_until_pts_us {
                            let frame_dur_us = (nb_samples as i64) * 1_000_000 / sr as i64;
                            let end_ts = frame_ts + frame_dur_us;
                            if end_ts <= self.trim_until_pts_us {
                                // Drain paired raw packets for dropped pre-roll frames so metadata stays aligned
                                self.pending_raw_eac3.clear();
                                continue;
                            }
                            let drop_us = self.trim_until_pts_us - frame_ts;
                            let drop_samples =
                                (((drop_us as f64) * (sr as f64) / 1_000_000.0).round() as usize)
                                    .min(nb_samples);
                            if drop_samples > 0 {
                                if keep_untrimmed_for_joc {
                                    // Preserve complete 1,536-sample E-AC-3 frame for 64-band QMF; trim post-render
                                    trim_leading_samples = drop_samples;
                                } else {
                                    raw_f32.drain(..drop_samples * chs as usize);
                                }
                            }
                            self.trim_until_pts_us = 0;
                        }

                        if raw_f32.is_empty() {
                            self.pending_raw_eac3.clear();
                            continue;
                        }
                        if self.resampler.is_none() {
                            self.resampler = Some(StreamingResampler48k::new(sr, chs as usize)?);
                        }
                        let res = self.resampler.as_mut().unwrap();
                        let out_48k = res.push_interleaved(&raw_f32)?;
                        if out_48k.is_empty() {
                            continue;
                        }
                        let out_frames = out_48k.len() / chs as usize;
                        let effective_frames = out_frames.saturating_sub(trim_leading_samples);
                        let chunk_pts = self.next_pts_us.max(frame_ts);
                        self.next_pts_us = chunk_pts
                            + (effective_frames as i64) * 1_000_000 / BUS_SAMPLE_RATE_HZ as i64;
                        let raw_truehd_packets = std::mem::take(&mut self.pending_raw_truehd);
                        let raw_eac3_packets = if keep_untrimmed_for_joc {
                            std::mem::take(&mut self.pending_raw_eac3)
                        } else {
                            self.pending_raw_eac3.clear();
                            Vec::new()
                        };
                        return Ok(Some(DecodedAudioChunk {
                            pts_us: chunk_pts,
                            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                            channels: chs,
                            interleaved_48k: out_48k,
                            raw_truehd_packets,
                            raw_eac3_packets,
                            trim_leading_samples,
                        }));
                    } else if rx_ret == AVERROR_EOF {
                        if !self.flushed {
                            self.flushed = true;
                            if let Some(ref mut res) = self.resampler {
                                let tail = res.flush()?;
                                if !tail.is_empty() {
                                    let raw_truehd_packets =
                                        std::mem::take(&mut self.pending_raw_truehd);
                                    self.pending_raw_eac3.clear();
                                    return Ok(Some(DecodedAudioChunk {
                                        pts_us: self.next_pts_us,
                                        sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                                        channels: self.channels,
                                        interleaved_48k: tail,
                                        raw_truehd_packets,
                                        raw_eac3_packets: Vec::new(),
                                        trim_leading_samples: 0,
                                    }));
                                }
                            }
                        }
                        return Ok(None);
                    } else if rx_ret != eagain_neg {
                        return Err(format!("avcodec_receive_frame error: {}", rx_ret));
                    }

                    if self.eof_fed {
                        return Ok(None);
                    }

                    match self.next_raw_packet()? {
                        None => {
                            self.eof_fed = true;
                            let _ = avcodec_send_packet(self.codec_ctx, ptr::null());
                        }
                        Some(raw_pkt) => {
                            if av_new_packet(self.pkt, raw_pkt.data.len() as c_int) < 0 {
                                return Err("av_new_packet failed in next_chunk_48k".to_string());
                            }
                            ptr::copy_nonoverlapping(
                                raw_pkt.data.as_ptr(),
                                (*self.pkt).data,
                                raw_pkt.data.len(),
                            );
                            (*self.pkt).stream_index = self.stream_index;
                            let tb_pts = av_rescale_q(
                                raw_pkt.pts_us.saturating_add(self.base_start_pts_us),
                                AVRational {
                                    num: 1,
                                    den: 1_000_000,
                                },
                                self.time_base,
                            );
                            (*self.pkt).pts = tb_pts;
                            (*self.pkt).dts = tb_pts;
                            let tx_ret = avcodec_send_packet(self.codec_ctx, self.pkt);
                            av_packet_unref(self.pkt);
                            if tx_ret == eagain_neg {
                                self.replay_queue.push_front(raw_pkt);
                            } else if tx_ret < 0 {
                                return Err(format!("avcodec_send_packet error: {}", tx_ret));
                            } else {
                                if self.codec_name.eq_ignore_ascii_case("truehd") {
                                    self.pending_raw_truehd.push((
                                        raw_pkt.pts_us,
                                        raw_pkt.data.clone(),
                                        raw_pkt.is_major_sync,
                                    ));
                                }
                                if self.is_eac3 {
                                    self.pending_raw_eac3.push(raw_pkt.data);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[inline]
    const fn libc_eagain() -> c_int {
        11 // POSIX EAGAIN on Linux (x86_64 & aarch64)
    }

    impl Drop for FfmpegAudioDecoder {
        fn drop(&mut self) {
            unsafe {
                if !self.pkt.is_null() {
                    av_packet_free(&mut self.pkt);
                }
                if !self.frame.is_null() {
                    av_frame_free(&mut self.frame);
                }
                if !self.codec_ctx.is_null() {
                    avcodec_free_context(&mut self.codec_ctx);
                }
                if !self.fmt_ctx.is_null() {
                    avformat_close_input(&mut self.fmt_ctx);
                }
                if !self.avio_ctx.is_null() {
                    av_freep(&mut (*self.avio_ctx).buffer as *mut _ as *mut c_void);
                    avio_context_free(&mut self.avio_ctx);
                }
                if !self.opaque_ptr.is_null() {
                    drop(Box::from_raw(self.opaque_ptr));
                    self.opaque_ptr = ptr::null_mut();
                }
            }
        }
    }
}
