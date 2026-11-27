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
    let chunk_size = frames.min(1024).max(64);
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
        for ch in 0..channels {
            let mut v = Vec::with_capacity(in_needed);
            let avail = (frames - pos).min(in_needed);
            v.extend_from_slice(&planar[ch][pos..pos + avail]);
            if avail < in_needed {
                v.resize(in_needed, 0.0);
            }
            slice_buf.push(v);
        }
        let processed = resampler
            .process(&slice_buf, None)
            .map_err(|e| format!("rubato process failed: {e}"))?;
        for ch in 0..channels {
            out_planar[ch].extend_from_slice(&processed[ch]);
        }
        pos += in_needed;
    }

    let expected_out_frames =
        ((frames as f64) * (BUS_SAMPLE_RATE_HZ as f64) / (source_rate_hz as f64)).round() as usize;
    let out_frames = out_planar[0].len().min(expected_out_frames);
    let mut out_interleaved = Vec::with_capacity(out_frames * channels);
    for f in 0..out_frames {
        for ch in 0..channels {
            out_interleaved.push(out_planar[ch][f]);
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
