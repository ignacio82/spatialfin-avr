use crate::dsp::{ProcessedPhysicalBlock, VideoDriftController};
use avr_protocol::BUS_SAMPLE_RATE_HZ;
use rubato::{FftFixedInOut, Resampler};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Mutex;

pub const AUTO_SYNC_REF_SAMPLE_RATE_HZ: u32 = 8_000;
pub const DEFAULT_ARM_DURATION_MS: u32 = 15_000;
pub const MAX_ARM_DURATION_MS: u32 = 30_000;
pub const MIN_SYNC_WINDOW_US: i64 = 2_000_000;
pub const MAX_SYNC_WINDOW_US: i64 = 6_000_000;
pub const MAX_BITSTREAM_RING_BYTES: usize = 24 * 1024 * 1024; // 24 MiB armed cap
pub const MAX_LPCM_RING_SAMPLES: usize = (BUS_SAMPLE_RATE_HZ as usize) * 7; // ~672 KiB (7 s @ 48 kHz mono i16)
pub const BITSTREAM_PREROLL_SEARCH_US: i64 = 400_000; // ~400 ms before window start
pub const SYNC_DECODE_TIMEOUT_SECS: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncRefErrorCode {
    NotArmed,
    Discontinuity,
    InvalidWindow,
    DecodeTimeout,
    Busy,
    DecodeFailed,
}

#[derive(Debug, Clone)]
pub struct SyncRefError {
    pub code: SyncRefErrorCode,
    pub message: String,
}

impl SyncRefError {
    pub fn new(code: SyncRefErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BitstreamCodecParamsSnapshot {
    pub codec_name: String,
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub extradata: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ArmedBitstreamPacket {
    pub pts_us: i64,
    pub barrier_seq: u64,
    pub is_major_sync: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ArmedLpcmChunk {
    /// Wire feed time `t_dac_avr_us` (do NOT add `dsp_group_delay_us`; it is already in the post-DSP waveform).
    pub t_dac_avr_us: i64,
    pub barrier_seq: u64,
    pub mono_48k_i16: Vec<i16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapCaptureMode {
    Lpcm,
    Bitstream,
}

impl TapCaptureMode {
    pub fn as_output_mode_str(self) -> &'static str {
        match self {
            Self::Lpcm => "lpcm",
            Self::Bitstream => "hdmi_bitstream",
        }
    }
}

#[derive(Debug)]
struct TapRingInner {
    mode: TapCaptureMode,
    session_id: String,
    barrier_seq: u64,
    armed_drift_edit_epoch: u64,
    codec_family: String,
    bitstream_params: Option<BitstreamCodecParamsSnapshot>,
    bitstream_packets: VecDeque<ArmedBitstreamPacket>,
    bitstream_bytes: usize,
    lpcm_chunks: VecDeque<ArmedLpcmChunk>,
    lpcm_samples: usize,
}

impl Default for TapRingInner {
    fn default() -> Self {
        Self {
            mode: TapCaptureMode::Lpcm,
            session_id: String::new(),
            barrier_seq: 0,
            armed_drift_edit_epoch: 0,
            codec_family: "lpcm".to_string(),
            bitstream_params: None,
            bitstream_packets: VecDeque::new(),
            bitstream_bytes: 0,
            lpcm_chunks: VecDeque::new(),
            lpcm_samples: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TapSnapshot {
    pub mode: TapCaptureMode,
    pub session_id: String,
    pub barrier_seq: u64,
    pub drift_edit_epoch: u64,
    pub codec_family: String,
    pub bitstream_params: Option<BitstreamCodecParamsSnapshot>,
    pub bitstream_packets: Vec<ArmedBitstreamPacket>,
    pub lpcm_chunks: Vec<ArmedLpcmChunk>,
}

#[derive(Debug, Clone)]
pub struct ExtractedSyncReference {
    pub pcm_8k_le_i16: Vec<u8>,
    pub ref_start_avr_us: i64,
    pub sample_rate_hz: u32,
    pub barrier_seq: u64,
    pub drift_edit_epoch: u64,
    pub applied_hw_delay_us: i64,
    pub air_flight_us: i64,
    pub output_mode: String,
    pub codec_family: String,
}

pub struct InFlightGuard<'a> {
    flag: &'a AtomicBool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Armed on-demand reference tap for Phase 3 Live Auto-Sync.
///
/// Steady-state overhead is zero bytes and a single atomic load (`tap_armed_until_us`) per block/packet.
/// No audio is ever written to disk.
pub struct AutoSyncReferenceTap {
    tap_armed_until_us: AtomicI64,
    in_flight: AtomicBool,
    inner: Mutex<TapRingInner>,
}

impl Default for AutoSyncReferenceTap {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoSyncReferenceTap {
    pub fn new() -> Self {
        Self {
            tap_armed_until_us: AtomicI64::new(0),
            in_flight: AtomicBool::new(false),
            inner: Mutex::new(TapRingInner::default()),
        }
    }

    #[inline]
    pub fn is_armed(&self, now_avr_us: i64) -> bool {
        self.tap_armed_until_us.load(Ordering::Acquire) > now_avr_us
    }

    pub fn armed_until_us(&self) -> i64 {
        self.tap_armed_until_us.load(Ordering::Acquire)
    }

    pub fn try_acquire_in_flight(&self) -> Option<InFlightGuard<'_>> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            Some(InFlightGuard {
                flag: &self.in_flight,
            })
        } else {
            None
        }
    }

    /// Arms the reference tap for `duration_ms` (clamped to `1_000..=30_000 ms`).
    #[allow(clippy::too_many_arguments)]
    pub fn arm(
        &self,
        now_avr_us: i64,
        duration_ms: u32,
        session_id: String,
        barrier_seq: u64,
        drift_edit_epoch: u64,
        mode: TapCaptureMode,
        codec_family: String,
    ) -> i64 {
        let clamped_ms = duration_ms.clamp(1_000, MAX_ARM_DURATION_MS) as i64;
        let armed_until = now_avr_us.saturating_add(clamped_ms * 1_000);
        if let Ok(mut g) = self.inner.lock() {
            let needs_reset = g.session_id != session_id
                || g.barrier_seq != barrier_seq
                || g.mode != mode
                || g.armed_drift_edit_epoch != drift_edit_epoch;
            if needs_reset {
                g.bitstream_packets.clear();
                g.bitstream_bytes = 0;
                g.lpcm_chunks.clear();
                g.lpcm_samples = 0;
            }
            g.mode = mode;
            g.session_id = session_id;
            g.barrier_seq = barrier_seq;
            g.armed_drift_edit_epoch = drift_edit_epoch;
            g.codec_family = codec_family;
        }
        self.tap_armed_until_us.store(armed_until, Ordering::Release);
        armed_until
    }

    /// Immediately disarms the tap and frees all ring buffers back to 0 bytes.
    pub fn disarm_and_clear(&self) {
        self.tap_armed_until_us.store(0, Ordering::Release);
        if let Ok(mut g) = self.inner.lock() {
            g.bitstream_packets.clear();
            g.bitstream_packets.shrink_to_fit();
            g.bitstream_bytes = 0;
            g.lpcm_chunks.clear();
            g.lpcm_chunks.shrink_to_fit();
            g.lpcm_samples = 0;
        }
    }

    pub fn set_bitstream_codec_params(&self, params: BitstreamCodecParamsSnapshot) {
        if let Ok(mut g) = self.inner.lock() {
            g.bitstream_params = Some(params);
        }
    }

    pub fn push_bitstream_packet(
        &self,
        now_avr_us: i64,
        barrier_seq: u64,
        pts_us: i64,
        is_major_sync: bool,
        data: &[u8],
    ) {
        if !self.is_armed(now_avr_us) || data.is_empty() {
            return;
        }
        if let Ok(mut g) = self.inner.lock() {
            if g.mode != TapCaptureMode::Bitstream || g.barrier_seq != barrier_seq {
                return;
            }
            if data.len() > MAX_BITSTREAM_RING_BYTES {
                return;
            }
            let len = data.len();
            g.bitstream_packets.push_back(ArmedBitstreamPacket {
                pts_us,
                barrier_seq,
                is_major_sync,
                data: data.to_vec(),
            });
            g.bitstream_bytes += len;
            while g.bitstream_bytes > MAX_BITSTREAM_RING_BYTES {
                if let Some(evicted) = g.bitstream_packets.pop_front() {
                    g.bitstream_bytes = g.bitstream_bytes.saturating_sub(evicted.data.len());
                } else {
                    g.bitstream_bytes = 0;
                    break;
                }
            }
        }
    }

    pub fn push_lpcm_mono_48k_block(
        &self,
        now_avr_us: i64,
        barrier_seq: u64,
        t_dac_avr_us: i64,
        mono_48k_i16: Vec<i16>,
    ) {
        if !self.is_armed(now_avr_us) || mono_48k_i16.is_empty() {
            return;
        }
        if let Ok(mut g) = self.inner.lock() {
            if g.mode != TapCaptureMode::Lpcm || g.barrier_seq != barrier_seq {
                return;
            }
            let n = mono_48k_i16.len();
            g.lpcm_chunks.push_back(ArmedLpcmChunk {
                t_dac_avr_us,
                barrier_seq,
                mono_48k_i16,
            });
            g.lpcm_samples += n;
            while g.lpcm_samples > MAX_LPCM_RING_SAMPLES {
                if let Some(evicted) = g.lpcm_chunks.pop_front() {
                    g.lpcm_samples = g.lpcm_samples.saturating_sub(evicted.mono_48k_i16.len());
                } else {
                    g.lpcm_samples = 0;
                    break;
                }
            }
        }
    }

    pub fn buffered_stats(&self) -> (usize, usize) {
        if let Ok(g) = self.inner.lock() {
            (g.bitstream_bytes, g.lpcm_samples)
        } else {
            (0, 0)
        }
    }

    /// Validates armed state and `(session_id, barrier_seq, drift_edit_epoch)` continuity,
    /// extracts the buffered packets/samples, and immediately disarms + frees the ring.
    pub fn take_snapshot_and_disarm(
        &self,
        now_avr_us: i64,
        session_id: &str,
        requested_barrier_seq: u64,
        current_barrier_seq: u64,
        current_drift_edit_epoch: u64,
    ) -> Result<TapSnapshot, SyncRefError> {
        if !self.is_armed(now_avr_us) {
            return Err(SyncRefError::new(
                SyncRefErrorCode::NotArmed,
                "Sync reference tap is not armed",
            ));
        }

        let mut g = self
            .inner
            .lock()
            .map_err(|_| SyncRefError::new(SyncRefErrorCode::DecodeFailed, "Tap lock poisoned"))?;

        if g.session_id != session_id
            || g.barrier_seq != requested_barrier_seq
            || current_barrier_seq != requested_barrier_seq
            || g.armed_drift_edit_epoch != current_drift_edit_epoch
        {
            // Discontinuity intervened (seek/pause/track-switch/discrete bitstream edit)
            self.tap_armed_until_us.store(0, Ordering::Release);
            g.bitstream_packets.clear();
            g.bitstream_packets.shrink_to_fit();
            g.bitstream_bytes = 0;
            g.lpcm_chunks.clear();
            g.lpcm_chunks.shrink_to_fit();
            g.lpcm_samples = 0;
            return Err(SyncRefError::new(
                SyncRefErrorCode::Discontinuity,
                "Playback discontinuity detected during Auto-Sync window",
            ));
        }

        let snap = TapSnapshot {
            mode: g.mode,
            session_id: g.session_id.clone(),
            barrier_seq: g.barrier_seq,
            drift_edit_epoch: current_drift_edit_epoch,
            codec_family: g.codec_family.clone(),
            bitstream_params: g.bitstream_params.clone(),
            bitstream_packets: g.bitstream_packets.drain(..).collect(),
            lpcm_chunks: g.lpcm_chunks.drain(..).collect(),
        };

        self.tap_armed_until_us.store(0, Ordering::Release);
        g.bitstream_packets.shrink_to_fit();
        g.bitstream_bytes = 0;
        g.lpcm_chunks.shrink_to_fit();
        g.lpcm_samples = 0;

        Ok(snap)
    }
}

/// Downmixes a post-DSP `ProcessedPhysicalBlock` (48 kHz multi-speaker) to mono `i16`.
/// Call ONLY when `tap.is_armed(now_us)` is true so steady-state CPU cost is zero.
pub fn downmix_processed_block_to_mono_i16(processed: &ProcessedPhysicalBlock) -> Vec<i16> {
    let frames = processed.frames;
    if frames == 0 || processed.speaker_samples.is_empty() {
        return Vec::new();
    }
    let ch_count = processed.speaker_samples.len() as f32;
    let mut out = Vec::with_capacity(frames);
    for i in 0..frames {
        let mut sum = 0.0_f32;
        for (_, _, _, samples) in &processed.speaker_samples {
            if let Some(&s) = samples.get(i) {
                sum += s;
            }
        }
        let avg = (sum / ch_count).clamp(-1.0, 1.0);
        out.push((avg * 32767.0).round() as i16);
    }
    out
}

/// Validates a requested sync reference window (`2.0..=6.0 s`).
pub fn validate_sync_window(window_start_avr_us: i64, window_end_avr_us: i64) -> Result<i64, SyncRefError> {
    let span = window_end_avr_us.saturating_sub(window_start_avr_us);
    if !(MIN_SYNC_WINDOW_US..=MAX_SYNC_WINDOW_US).contains(&span) {
        return Err(SyncRefError::new(
            SyncRefErrorCode::InvalidWindow,
            format!(
                "Sync reference window span {span} µs must be in {MIN_SYNC_WINDOW_US}..={MAX_SYNC_WINDOW_US} µs"
            ),
        ));
    }
    Ok(span)
}

/// Resamples mono `f32` samples from `source_rate_hz` to `8_000 Hz` little-endian `i16` bytes using `rubato`.
pub fn resample_mono_to_8k_le_i16(
    samples: &[f32],
    source_rate_hz: u32,
) -> Result<Vec<u8>, SyncRefError> {
    if samples.is_empty() || source_rate_hz == 0 {
        return Err(SyncRefError::new(
            SyncRefErrorCode::DecodeFailed,
            "No audio samples available in requested sync reference window",
        ));
    }
    let mono_8k: Vec<f32> = if source_rate_hz == AUTO_SYNC_REF_SAMPLE_RATE_HZ {
        samples.to_vec()
    } else {
        let chunk_size = samples.len().clamp(64, 1024);
        let mut resampler = FftFixedInOut::<f32>::new(
            source_rate_hz as usize,
            AUTO_SYNC_REF_SAMPLE_RATE_HZ as usize,
            chunk_size,
            1,
        )
        .map_err(|e| SyncRefError::new(SyncRefErrorCode::DecodeFailed, format!("rubato init: {e}")))?;

        let in_needed = resampler.input_frames_next();
        let mut out = Vec::with_capacity(
            ((samples.len() as f64) * (AUTO_SYNC_REF_SAMPLE_RATE_HZ as f64)
                / (source_rate_hz as f64))
                .ceil() as usize
                + 64,
        );
        let mut pos = 0usize;
        while pos < samples.len() {
            let avail = (samples.len() - pos).min(in_needed);
            let mut block = Vec::with_capacity(in_needed);
            block.extend_from_slice(&samples[pos..pos + avail]);
            if avail < in_needed {
                block.resize(in_needed, 0.0);
            }
            let processed = resampler.process(&[block], None).map_err(|e| {
                SyncRefError::new(SyncRefErrorCode::DecodeFailed, format!("rubato process: {e}"))
            })?;
            if let Some(ch0) = processed.first() {
                out.extend_from_slice(ch0);
            }
            pos += in_needed;
        }
        let expected_len = ((samples.len() as f64) * (AUTO_SYNC_REF_SAMPLE_RATE_HZ as f64)
            / (source_rate_hz as f64))
            .round() as usize;
        out.truncate(expected_len);
        out
    };

    let mut bytes = Vec::with_capacity(mono_8k.len() * 2);
    for s in mono_8k {
        let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        bytes.extend_from_slice(&q.to_le_bytes());
    }
    Ok(bytes)
}

/// Off-RT reference extractor (run on `tokio::task::spawn_blocking` with a `5 s` timeout).
///
/// Produces `8 kHz` mono little-endian `i16` PCM aligned to DAC/HDMI wire time (`ref_start_avr_us`).
#[allow(clippy::too_many_arguments)]
pub fn extract_8k_mono_reference(
    snapshot: TapSnapshot,
    window_start_avr_us: i64,
    window_end_avr_us: i64,
    applied_hw_delay_us: i64,
    air_flight_us: i64,
    drift_controller: &VideoDriftController,
) -> Result<ExtractedSyncReference, SyncRefError> {
    validate_sync_window(window_start_avr_us, window_end_avr_us)?;

    let (ref_start_avr_us, mono_samples, source_rate_hz) = match snapshot.mode {
        TapCaptureMode::Lpcm => extract_lpcm_window(
            &snapshot.lpcm_chunks,
            window_start_avr_us,
            window_end_avr_us,
        )?,
        TapCaptureMode::Bitstream => extract_bitstream_window(
            &snapshot.bitstream_packets,
            snapshot.bitstream_params.as_ref(),
            window_start_avr_us,
            window_end_avr_us,
            applied_hw_delay_us,
            air_flight_us,
            drift_controller,
        )?,
    };

    let pcm_8k_le_i16 = resample_mono_to_8k_le_i16(&mono_samples, source_rate_hz)?;

    Ok(ExtractedSyncReference {
        pcm_8k_le_i16,
        ref_start_avr_us,
        sample_rate_hz: AUTO_SYNC_REF_SAMPLE_RATE_HZ,
        barrier_seq: snapshot.barrier_seq,
        drift_edit_epoch: snapshot.drift_edit_epoch,
        applied_hw_delay_us,
        air_flight_us,
        output_mode: snapshot.mode.as_output_mode_str().to_string(),
        codec_family: snapshot.codec_family,
    })
}

fn extract_lpcm_window(
    chunks: &[ArmedLpcmChunk],
    window_start_avr_us: i64,
    window_end_avr_us: i64,
) -> Result<(i64, Vec<f32>, u32), SyncRefError> {
    if chunks.is_empty() {
        return Err(SyncRefError::new(
            SyncRefErrorCode::Discontinuity,
            "No buffered LPCM audio in armed sync reference window",
        ));
    }
    let sample_rate = BUS_SAMPLE_RATE_HZ as i64;
    let mut ref_start_us: Option<i64> = None;
    let mut mono_48k: Vec<f32> = Vec::new();
    let mut cursor_us: i64 = 0;

    for chunk in chunks {
        let chunk_dur_us = (chunk.mono_48k_i16.len() as i64 * 1_000_000) / sample_rate;
        let chunk_end_us = chunk.t_dac_avr_us + chunk_dur_us;
        if chunk_end_us <= window_start_avr_us || chunk.t_dac_avr_us >= window_end_avr_us {
            continue;
        }
        let skip_us = (window_start_avr_us - chunk.t_dac_avr_us).max(0);
        let skip_samples = ((skip_us * sample_rate) / 1_000_000) as usize;
        if skip_samples >= chunk.mono_48k_i16.len() {
            continue;
        }
        let take_end_us = (window_end_avr_us - chunk.t_dac_avr_us).min(chunk_dur_us);
        let take_end_samples = (((take_end_us * sample_rate) / 1_000_000) as usize)
            .min(chunk.mono_48k_i16.len());
        if take_end_samples <= skip_samples {
            continue;
        }
        let slice_start_us = chunk.t_dac_avr_us + (skip_samples as i64 * 1_000_000) / sample_rate;
        if ref_start_us.is_none() {
            ref_start_us = Some(slice_start_us);
        } else if slice_start_us > cursor_us + 2_000 {
            let gap_samples = (((slice_start_us - cursor_us) * sample_rate) / 1_000_000)
                .clamp(0, BUS_SAMPLE_RATE_HZ as i64) as usize;
            mono_48k.resize(mono_48k.len() + gap_samples, 0.0);
        }
        for &s in &chunk.mono_48k_i16[skip_samples..take_end_samples] {
            mono_48k.push(s as f32 / 32768.0);
        }
        cursor_us = slice_start_us
            + (((take_end_samples - skip_samples) as i64 * 1_000_000) / sample_rate);
    }

    let Some(start) = ref_start_us else {
        return Err(SyncRefError::new(
            SyncRefErrorCode::Discontinuity,
            "Armed LPCM ring did not overlap requested sync window",
        ));
    };
    if mono_48k.len() < (BUS_SAMPLE_RATE_HZ as usize) / 2 {
        return Err(SyncRefError::new(
            SyncRefErrorCode::Discontinuity,
            "Insufficient LPCM reference audio captured in requested window",
        ));
    }
    Ok((start, mono_48k, BUS_SAMPLE_RATE_HZ))
}

fn extract_bitstream_window(
    packets: &[ArmedBitstreamPacket],
    params: Option<&BitstreamCodecParamsSnapshot>,
    window_start_avr_us: i64,
    window_end_avr_us: i64,
    applied_hw_delay_us: i64,
    air_flight_us: i64,
    drift_controller: &VideoDriftController,
) -> Result<(i64, Vec<f32>, u32), SyncRefError> {
    if packets.is_empty() {
        return Err(SyncRefError::new(
            SyncRefErrorCode::Discontinuity,
            "No buffered bitstream packets in armed sync reference window",
        ));
    }

    // Anchor each packet's wire emission time via VideoDriftController::expected_mlp_avr_us_for_pts
    // minus (applied_hw_delay_us + air_flight_us).
    let hw_plus_air_us = applied_hw_delay_us.saturating_add(air_flight_us);
    let target_preroll_start_us = window_start_avr_us.saturating_sub(BITSTREAM_PREROLL_SEARCH_US);

    let mut anchored: Vec<(usize, i64)> = Vec::with_capacity(packets.len());
    for (idx, pkt) in packets.iter().enumerate() {
        if let Some(mlp_us) = drift_controller.expected_mlp_avr_us_for_pts(pkt.pts_us) {
            let wire_us = mlp_us.saturating_sub(hw_plus_air_us);
            anchored.push((idx, wire_us));
        }
    }
    if anchored.is_empty() {
        return Err(SyncRefError::new(
            SyncRefErrorCode::Discontinuity,
            "Unable to anchor bitstream packets to AVR wire clock",
        ));
    }

    // Select an `is_major_sync`/independent packet ~400 ms before `window_start_avr_us`.
    let start_entry = anchored
        .iter()
        .rev()
        .find(|&&(idx, wire_us)| wire_us <= target_preroll_start_us && packets[idx].is_major_sync)
        .or_else(|| {
            anchored
                .iter()
                .find(|&&(idx, wire_us)| wire_us <= window_start_avr_us && packets[idx].is_major_sync)
        })
        .or_else(|| anchored.iter().find(|&&(idx, _)| packets[idx].is_major_sync))
        .copied()
        .ok_or_else(|| {
            SyncRefError::new(
                SyncRefErrorCode::Discontinuity,
                "No independent/major-sync bitstream frame available for Auto-Sync decode",
            )
        })?;

    let end_idx = anchored
        .iter()
        .rfind(|&&(_, wire_us)| wire_us <= window_end_avr_us + 200_000)
        .map(|&(idx, _)| idx)
        .unwrap_or(packets.len() - 1);

    if end_idx < start_entry.0 {
        return Err(SyncRefError::new(
            SyncRefErrorCode::Discontinuity,
            "Bitstream packet range does not cover sync reference window",
        ));
    }

    let selected = &packets[start_entry.0..=end_idx];

    // Native FFmpeg decode path (production Linux/Docker build with `--features ffmpeg-native`).
    #[cfg(feature = "ffmpeg-native")]
    if let Some(cp) = params.filter(|p| p.codec_name != "pcm_s16le_test") {
        return decode_bitstream_packets_ffmpeg(
            selected,
            cp,
            window_start_avr_us,
            window_end_avr_us,
            hw_plus_air_us,
            drift_controller,
        );
    }

    // Deterministic synthetic test packet decoder (`pcm_s16le_test` or non-native builds):
    // each packet's `data` carries little-endian `i16` 48 kHz mono samples anchored by `pkt.pts_us`.
    let codec_name = params.map(|p| p.codec_name.as_str()).unwrap_or("pcm_s16le_test");
    if codec_name != "pcm_s16le_test" {
        return Err(SyncRefError::new(
            SyncRefErrorCode::DecodeFailed,
            format!("Native FFmpeg bitstream decode is required for codec '{codec_name}'"),
        ));
    }
    let sample_rate = params
        .map(|p| p.sample_rate_hz)
        .filter(|&r| r > 0)
        .unwrap_or(BUS_SAMPLE_RATE_HZ);

    let mut chunks = Vec::with_capacity(selected.len());
    for pkt in selected {
        let Some(mlp_us) = drift_controller.expected_mlp_avr_us_for_pts(pkt.pts_us) else {
            continue;
        };
        let wire_us = mlp_us.saturating_sub(hw_plus_air_us);
        let mut mono = Vec::with_capacity(pkt.data.len() / 2);
        for pair in pkt.data.chunks_exact(2) {
            mono.push(i16::from_le_bytes([pair[0], pair[1]]));
        }
        chunks.push(ArmedLpcmChunk {
            t_dac_avr_us: wire_us,
            barrier_seq: pkt.barrier_seq,
            mono_48k_i16: mono,
        });
    }
    let (start_us, samples, _) = extract_lpcm_window(&chunks, window_start_avr_us, window_end_avr_us)?;
    Ok((start_us, samples, sample_rate))
}

#[cfg(feature = "ffmpeg-native")]
fn decode_bitstream_packets_ffmpeg(
    packets: &[ArmedBitstreamPacket],
    params: &BitstreamCodecParamsSnapshot,
    window_start_avr_us: i64,
    window_end_avr_us: i64,
    hw_plus_air_us: i64,
    drift_controller: &VideoDriftController,
) -> Result<(i64, Vec<f32>, u32), SyncRefError> {
    use ffmpeg_next as ff;
    let _ = ff::init();
    let codec_id = match params.codec_name.to_ascii_lowercase().as_str() {
        c if c.contains("truehd") => ff::codec::Id::TRUEHD,
        c if c.contains("eac3") || c.contains("ec-3") || c.contains("ec3") => ff::codec::Id::EAC3,
        c if c.contains("ac3") => ff::codec::Id::AC3,
        c if c.contains("dts") => ff::codec::Id::DTS,
        other => {
            return Err(SyncRefError::new(
                SyncRefErrorCode::DecodeFailed,
                format!("Unsupported bitstream reference codec '{other}'"),
            ));
        }
    };
    let decoder_codec = ff::decoder::find(codec_id).ok_or_else(|| {
        SyncRefError::new(
            SyncRefErrorCode::DecodeFailed,
            format!("FFmpeg decoder unavailable for {:?}", codec_id),
        )
    })?;
    let ctx = ff::codec::context::Context::new_with_codec(decoder_codec);
    let mut opts = ff::Dictionary::new();
    opts.set("drc_scale", "0");
    let mut decoder = ctx
        .decoder()
        .open_as_with(decoder_codec, opts)
        .map_err(|e| SyncRefError::new(SyncRefErrorCode::DecodeFailed, format!("decoder open: {e}")))?
        .audio()
        .map_err(|e| SyncRefError::new(SyncRefErrorCode::DecodeFailed, format!("audio decoder: {e}")))?;

    let mut chunks: Vec<ArmedLpcmChunk> = Vec::new();
    let mut decoded_rate: u32 = BUS_SAMPLE_RATE_HZ;
    let mut frame = ff::util::frame::audio::Audio::empty();

    for pkt in packets {
        let mut ff_pkt = ff::Packet::copy(&pkt.data);
        ff_pkt.set_pts(Some(pkt.pts_us));
        if decoder.send_packet(&ff_pkt).is_err() {
            continue;
        }
        while decoder.receive_frame(&mut frame).is_ok() {
            let sr = frame.rate();
            if sr > 0 {
                decoded_rate = sr;
            }
            let frame_pts = frame.pts().unwrap_or(pkt.pts_us);
            let Some(mlp_us) = drift_controller.expected_mlp_avr_us_for_pts(frame_pts) else {
                continue;
            };
            let wire_us = mlp_us.saturating_sub(hw_plus_air_us);
            let samples_per_ch = frame.samples();
            let ch_count = frame.channels() as usize;
            if samples_per_ch == 0 || ch_count == 0 {
                continue;
            }
            let mono = downmix_ffmpeg_frame_to_mono_i16(&frame, samples_per_ch, ch_count);
            chunks.push(ArmedLpcmChunk {
                t_dac_avr_us: wire_us,
                barrier_seq: pkt.barrier_seq,
                mono_48k_i16: mono,
            });
        }
    }
    let _ = decoder.send_eof();
    while decoder.receive_frame(&mut frame).is_ok() {
        let frame_pts = frame.pts().unwrap_or(0);
        let Some(mlp_us) = drift_controller.expected_mlp_avr_us_for_pts(frame_pts) else {
            continue;
        };
        let wire_us = mlp_us.saturating_sub(hw_plus_air_us);
        let samples_per_ch = frame.samples();
        let ch_count = frame.channels() as usize;
        if samples_per_ch == 0 || ch_count == 0 {
            continue;
        }
        let mono = downmix_ffmpeg_frame_to_mono_i16(&frame, samples_per_ch, ch_count);
        chunks.push(ArmedLpcmChunk {
            t_dac_avr_us: wire_us,
            barrier_seq: packets.first().map(|p| p.barrier_seq).unwrap_or(0),
            mono_48k_i16: mono,
        });
    }

    let (start_us, mono_samples, _) = extract_lpcm_window(&chunks, window_start_avr_us, window_end_avr_us)?;
    Ok((start_us, mono_samples, decoded_rate))
}

#[cfg(feature = "ffmpeg-native")]
fn downmix_ffmpeg_frame_to_mono_i16(
    frame: &ffmpeg_next::util::frame::audio::Audio,
    samples_per_ch: usize,
    ch_count: usize,
) -> Vec<i16> {
    use ffmpeg_next::format::{sample::Type, Sample};
    let mut out = Vec::with_capacity(samples_per_ch);
    let inv_ch = 1.0_f32 / (ch_count as f32);
    match frame.format() {
        Sample::F32(Type::Planar) => {
            for i in 0..samples_per_ch {
                let mut sum = 0.0_f32;
                for ch in 0..ch_count {
                    let plane = frame.plane::<f32>(ch);
                    sum += plane.get(i).copied().unwrap_or(0.0);
                }
                out.push(((sum * inv_ch).clamp(-1.0, 1.0) * 32767.0).round() as i16);
            }
        }
        Sample::F32(Type::Packed) => {
            let packed = frame.plane::<f32>(0);
            for i in 0..samples_per_ch {
                let mut sum = 0.0_f32;
                for ch in 0..ch_count {
                    sum += packed.get(i * ch_count + ch).copied().unwrap_or(0.0);
                }
                out.push(((sum * inv_ch).clamp(-1.0, 1.0) * 32767.0).round() as i16);
            }
        }
        Sample::I32(Type::Planar) => {
            for i in 0..samples_per_ch {
                let mut sum = 0.0_f32;
                for ch in 0..ch_count {
                    let plane = frame.plane::<i32>(ch);
                    sum += (plane.get(i).copied().unwrap_or(0) as f32) / 2147483648.0;
                }
                out.push(((sum * inv_ch).clamp(-1.0, 1.0) * 32767.0).round() as i16);
            }
        }
        Sample::I32(Type::Packed) => {
            let packed = frame.plane::<i32>(0);
            for i in 0..samples_per_ch {
                let mut sum = 0.0_f32;
                for ch in 0..ch_count {
                    sum += (packed.get(i * ch_count + ch).copied().unwrap_or(0) as f32)
                        / 2147483648.0;
                }
                out.push(((sum * inv_ch).clamp(-1.0, 1.0) * 32767.0).round() as i16);
            }
        }
        Sample::I16(Type::Planar) => {
            for i in 0..samples_per_ch {
                let mut sum = 0.0_f32;
                for ch in 0..ch_count {
                    let plane = frame.plane::<i16>(ch);
                    sum += (plane.get(i).copied().unwrap_or(0) as f32) / 32768.0;
                }
                out.push(((sum * inv_ch).clamp(-1.0, 1.0) * 32767.0).round() as i16);
            }
        }
        Sample::I16(Type::Packed) => {
            let packed = frame.plane::<i16>(0);
            for i in 0..samples_per_ch {
                let mut sum = 0.0_f32;
                for ch in 0..ch_count {
                    sum += (packed.get(i * ch_count + ch).copied().unwrap_or(0) as f32) / 32768.0;
                }
                out.push(((sum * inv_ch).clamp(-1.0, 1.0) * 32767.0).round() as i16);
            }
        }
        _ => {
            out.resize(samples_per_ch, 0);
        }
    }
    out
}
