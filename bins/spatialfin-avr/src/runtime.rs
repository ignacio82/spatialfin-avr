use crate::auto_sync_ref::{
    downmix_processed_block_to_mono_i16, AutoSyncReferenceTap, BitstreamCodecParamsSnapshot,
};
#[allow(unused_imports)]
use crate::bitstream::{
    build_iec61937_pause_burst, is_eac3_dependent_packet, BitstreamDriftAction,
    BitstreamDriftController,
};
use crate::dsp::{
    compute_logical_crossovers, DriftMicroResampler, RoomEqProfile, TheaterDspEngine, UpmixMode,
    VideoDriftController, DSP_BLOCK_FRAMES,
};
use crate::eac3_joc::Eac3JocAtmosRenderer;
use crate::hdmi_routing::{BitstreamCodec, HdmiRouteMode};
use crate::ingest::{
    open_audio_source_stream_blocking_with_health, AudioSourceStream, IngestPacket,
    RangeReaderConfig, RawCompressedPacket, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
};
use crate::local_alsa::{
    LocalAlsaBitstreamStatus, LocalAlsaCommand, LocalAlsaHandle, LocalAlsaOutputMode,
};
use crate::sendspin::SendspinLiveHub;
use crate::spatial::{
    IdentityBedRenderer, LogicalAudioBlock, RendererStatus, SpatialRenderer, VisualizerObjectSlot,
    LOGICAL_BUS_CHANNELS,
};
use crate::truehd_vbap::TrueHdAtmosRenderer;
use crate::visualizer::{RtVisualizerAccumulator, VisualizerHandle};
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{
    clock_boottime_us, PipelineRecoveryCounters, RedactedSecret, RoomProfileResponse,
    RoomSpeakerConfig, BUS_SAMPLE_RATE_HZ, DEFAULT_SENDSPIN_BUFFER_US,
};
#[allow(unused_imports)]
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{info, info_span, warn};

const FADE_IN_FRAMES: usize = 1_440; // 30 ms at 48 kHz
const OAMD_NONE_SENTINEL: u16 = u16::MAX;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveRendererModeCode {
    Idle = 0,
    Bed = 1,
    TrueHdVbap = 2,
    Eac3Joc = 3,
    HdmiBitstream = 4,
}

impl LiveRendererModeCode {
    pub fn from_mode_str(mode: &str) -> Self {
        match mode {
            "truehd_vbap" => Self::TrueHdVbap,
            "eac3_joc" => Self::Eac3Joc,
            "hdmi_bitstream" => Self::HdmiBitstream,
            "bed" => Self::Bed,
            _ => Self::Idle,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Bed,
            2 => Self::TrueHdVbap,
            3 => Self::Eac3Joc,
            4 => Self::HdmiBitstream,
            _ => Self::Idle,
        }
    }

    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Bed => Some("bed"),
            Self::TrueHdVbap => Some("truehd_vbap"),
            Self::Eac3Joc => Some("eac3_joc"),
            Self::HdmiBitstream => Some("hdmi_bitstream"),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveFallbackReasonCode {
    None = 0,
    OamdParseError = 1,
    TrueHdDecodeError = 2,
    Other = 3,
    JocParseError = 4,
    AlsaBitstreamOpenFailed = 5,
    BitstreamPacketizeError = 6,
    RoomMutedRequiresLpcm = 7,
}

impl LiveFallbackReasonCode {
    fn from_opt_str(reason: Option<&str>) -> Self {
        match reason {
            None => Self::None,
            Some("oamd_parse_error") => Self::OamdParseError,
            Some("truehd_decode_error") => Self::TrueHdDecodeError,
            Some("joc_parse_error") => Self::JocParseError,
            Some("alsa_bitstream_open_failed") => Self::AlsaBitstreamOpenFailed,
            Some("bitstream_packetize_error") => Self::BitstreamPacketizeError,
            Some("room_muted_requires_lpcm") => Self::RoomMutedRequiresLpcm,
            Some(_) => Self::Other,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::OamdParseError,
            2 => Self::TrueHdDecodeError,
            3 => Self::Other,
            4 => Self::JocParseError,
            5 => Self::AlsaBitstreamOpenFailed,
            6 => Self::BitstreamPacketizeError,
            7 => Self::RoomMutedRequiresLpcm,
            _ => Self::None,
        }
    }

    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::OamdParseError => Some("oamd_parse_error"),
            Self::TrueHdDecodeError => Some("truehd_decode_error"),
            Self::JocParseError => Some("joc_parse_error"),
            Self::AlsaBitstreamOpenFailed => Some("alsa_bitstream_open_failed"),
            Self::BitstreamPacketizeError => Some("bitstream_packetize_error"),
            Self::RoomMutedRequiresLpcm => Some("room_muted_requires_lpcm"),
            Self::Other => Some("decoder_fallback"),
        }
    }
}

/// Lock-free, zero-allocation live renderer telemetry shared between `spatialfin-dsp-rt`
/// and Tokio HTTP/WS readers.
pub struct LiveRendererSnapshot {
    mode: AtomicU8,
    fallback_active: AtomicBool,
    fallback_reason: AtomicU8,
    active_oamd_objects: AtomicU16,
    decoded_oamd_payloads: AtomicU64,
}

impl Default for LiveRendererSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveRendererSnapshot {
    pub fn new() -> Self {
        Self {
            mode: AtomicU8::new(LiveRendererModeCode::Idle as u8),
            fallback_active: AtomicBool::new(false),
            fallback_reason: AtomicU8::new(LiveFallbackReasonCode::None as u8),
            active_oamd_objects: AtomicU16::new(OAMD_NONE_SENTINEL),
            decoded_oamd_payloads: AtomicU64::new(0),
        }
    }

    pub fn update_from_status(&self, status: &RendererStatus) {
        self.update_metrics(
            &status.renderer_mode,
            status.active_oamd_objects,
            status.fallback_active,
            status.fallback_reason.as_deref(),
        );
    }

    /// Zero-allocation atomic update suitable for the 10 ms real-time audio loop.
    pub fn update_metrics(
        &self,
        renderer_mode: &str,
        active_oamd_objects: Option<u16>,
        fallback_active: bool,
        fallback_reason: Option<&str>,
    ) {
        let mode = LiveRendererModeCode::from_mode_str(renderer_mode) as u8;
        let reason = LiveFallbackReasonCode::from_opt_str(fallback_reason) as u8;
        let objs = active_oamd_objects.unwrap_or(OAMD_NONE_SENTINEL);
        self.fallback_reason.store(reason, Ordering::Relaxed);
        self.active_oamd_objects.store(objs, Ordering::Relaxed);
        self.fallback_active
            .store(fallback_active, Ordering::Relaxed);
        self.mode.store(mode, Ordering::Release);
    }

    pub fn set_decoded_oamd_payloads(&self, count: u64) {
        self.decoded_oamd_payloads.store(count, Ordering::Relaxed);
    }

    pub fn reset(&self) {
        self.fallback_active.store(false, Ordering::Relaxed);
        self.fallback_reason
            .store(LiveFallbackReasonCode::None as u8, Ordering::Relaxed);
        self.active_oamd_objects
            .store(OAMD_NONE_SENTINEL, Ordering::Relaxed);
        self.decoded_oamd_payloads.store(0, Ordering::Relaxed);
        self.mode
            .store(LiveRendererModeCode::Idle as u8, Ordering::Release);
    }

    /// Reads `(renderer_mode, active_oamd_objects, fallback_active, fallback_reason)`.
    pub fn read(&self) -> (Option<&'static str>, Option<u16>, bool, Option<&'static str>) {
        let mode = LiveRendererModeCode::from_u8(self.mode.load(Ordering::Acquire)).as_str();
        let fallback_active = self.fallback_active.load(Ordering::Relaxed);
        let fallback_reason =
            LiveFallbackReasonCode::from_u8(self.fallback_reason.load(Ordering::Relaxed)).as_str();
        let raw_objs = self.active_oamd_objects.load(Ordering::Relaxed);
        let active_oamd_objects = if raw_objs == OAMD_NONE_SENTINEL {
            None
        } else {
            Some(raw_objs)
        };
        (mode, active_oamd_objects, fallback_active, fallback_reason)
    }
}

/// Lock-free runtime parameters shared between `RoomBackend` RPCs and `spatialfin-dsp-rt`.
pub struct LiveRuntimeControl {
    master_volume_bits: AtomicU64,
    muted: AtomicBool,
    eq_bypass: AtomicBool,
    upmix_mode: AtomicU8,
    target_ppm_bits: AtomicU64,
    crossover_version: AtomicU64,
    crossover_hz: [AtomicU16; LOGICAL_BUS_CHANNELS],
}

impl LiveRuntimeControl {
    pub fn new(master_volume: f64, muted: bool, eq_bypass: bool) -> Self {
        Self::new_with_mode(master_volume, muted, eq_bypass, UpmixMode::Native, &[80; LOGICAL_BUS_CHANNELS])
    }

    pub fn new_with_mode(
        master_volume: f64,
        muted: bool,
        eq_bypass: bool,
        upmix_mode: UpmixMode,
        crossovers: &[u16; LOGICAL_BUS_CHANNELS],
    ) -> Self {
        Self {
            master_volume_bits: AtomicU64::new(master_volume.to_bits()),
            muted: AtomicBool::new(muted),
            eq_bypass: AtomicBool::new(eq_bypass),
            upmix_mode: AtomicU8::new(upmix_mode as u8),
            target_ppm_bits: AtomicU64::new(0.0_f64.to_bits()),
            crossover_version: AtomicU64::new(0),
            crossover_hz: std::array::from_fn(|i| AtomicU16::new(crossovers[i].clamp(40, 200))),
        }
    }

    pub fn set_volume(&self, volume: f64, muted: bool) {
        self.master_volume_bits
            .store(volume.to_bits(), Ordering::Relaxed);
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_eq_bypass(&self, bypass: bool) {
        self.eq_bypass.store(bypass, Ordering::Relaxed);
    }

    pub fn set_upmix_mode(&self, mode: UpmixMode) {
        self.upmix_mode.store(mode as u8, Ordering::Relaxed);
    }

    pub fn set_target_ppm(&self, ppm: f64) {
        self.target_ppm_bits.store(ppm.to_bits(), Ordering::Relaxed);
    }

    pub fn set_crossovers_from_speakers(&self, speakers: &[RoomSpeakerConfig]) {
        let hz = compute_logical_crossovers(speakers);
        for (slot, &val) in self.crossover_hz.iter().zip(hz.iter()) {
            slot.store(val, Ordering::Relaxed);
        }
        self.crossover_version.fetch_add(1, Ordering::Release);
    }

    pub fn crossover_version(&self) -> u64 {
        self.crossover_version.load(Ordering::Acquire)
    }

    pub fn crossover_hz_snapshot(&self) -> [u16; LOGICAL_BUS_CHANNELS] {
        std::array::from_fn(|i| self.crossover_hz[i].load(Ordering::Relaxed))
    }

    pub fn snapshot(&self) -> (f64, bool, bool, UpmixMode, f64) {
        (
            f64::from_bits(self.master_volume_bits.load(Ordering::Relaxed)),
            self.muted.load(Ordering::Relaxed),
            self.eq_bypass.load(Ordering::Relaxed),
            UpmixMode::from_u8(self.upmix_mode.load(Ordering::Relaxed)),
            f64::from_bits(self.target_ppm_bits.load(Ordering::Relaxed)),
        )
    }
}

/// Generation-fenced pipeline health state reported from `spatialfin-dsp-rt` and background ingest
/// workers to `RoomBackend`'s watchdog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineHealthState {
    Starting,
    Streaming,
    Recovering {
        stage: String,
        code: String,
    },
    Stalled {
        stage: String,
        code: String,
    },
    Failed {
        stage: String,
        code: String,
        retryable: bool,
    },
    CleanEof,
}

impl PipelineHealthState {
    pub fn as_label(&self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Streaming => "streaming",
            Self::Recovering { .. } => "recovering",
            Self::Stalled { .. } => "stalled",
            Self::Failed { .. } => "failed",
            Self::CleanEof => "clean_eof",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PipelineHealthSnapshot {
    pub pipeline_epoch: u64,
    pub barrier_seq: u64,
    pub state: PipelineHealthState,
    pub state_label: &'static str,
    pub counters: PipelineRecoveryCounters,
    pub last_fault: Option<(String, String, bool)>,
    pub last_progress_avr_us: i64,
}

/// Shared, generation-fenced pipeline health and recovery counter tracker.
pub struct PipelineHealthTracker {
    pub pipeline_epoch: u64,
    pub barrier_seq: u64,
    state: Mutex<PipelineHealthState>,
    last_fault: Mutex<Option<(String, String, bool)>>,
    last_progress_avr_us: AtomicI64,
    http_retries: AtomicU64,
    decode_skips: AtomicU64,
    alsa_xruns: AtomicU64,
    alsa_reopens: AtomicU64,
}

impl PipelineHealthTracker {
    pub fn new(pipeline_epoch: u64, barrier_seq: u64) -> Self {
        Self {
            pipeline_epoch,
            barrier_seq,
            state: Mutex::new(PipelineHealthState::Starting),
            last_fault: Mutex::new(None),
            last_progress_avr_us: AtomicI64::new(clock_boottime_us()),
            http_retries: AtomicU64::new(0),
            decode_skips: AtomicU64::new(0),
            alsa_xruns: AtomicU64::new(0),
            alsa_reopens: AtomicU64::new(0),
        }
    }

    pub fn record_streaming(&self, now_avr_us: i64) {
        self.last_progress_avr_us
            .store(now_avr_us, Ordering::Release);
        if let Ok(mut g) = self.state.lock() {
            if !matches!(*g, PipelineHealthState::Failed { .. } | PipelineHealthState::CleanEof) {
                *g = PipelineHealthState::Streaming;
            }
        }
    }

    pub fn record_progress(&self, now_avr_us: i64) {
        self.last_progress_avr_us
            .store(now_avr_us, Ordering::Release);
    }

    pub fn record_recovering(&self, stage: impl Into<String>, code: impl Into<String>) {
        let stage = stage.into();
        let code = code.into();
        if let Ok(mut f) = self.last_fault.lock() {
            *f = Some((stage.clone(), code.clone(), true));
        }
        if let Ok(mut g) = self.state.lock() {
            if !matches!(*g, PipelineHealthState::Failed { .. } | PipelineHealthState::CleanEof) {
                *g = PipelineHealthState::Recovering { stage, code };
            }
        }
    }

    pub fn record_stalled(&self, stage: impl Into<String>, code: impl Into<String>) {
        let stage = stage.into();
        let code = code.into();
        if let Ok(mut f) = self.last_fault.lock() {
            *f = Some((stage.clone(), code.clone(), true));
        }
        if let Ok(mut g) = self.state.lock() {
            if !matches!(*g, PipelineHealthState::Failed { .. } | PipelineHealthState::CleanEof) {
                *g = PipelineHealthState::Stalled { stage, code };
            }
        }
    }

    pub fn record_failed(&self, stage: impl Into<String>, code: impl Into<String>, retryable: bool) {
        let stage = stage.into();
        let code = code.into();
        if let Ok(mut f) = self.last_fault.lock() {
            *f = Some((stage.clone(), code.clone(), retryable));
        }
        if let Ok(mut g) = self.state.lock() {
            *g = PipelineHealthState::Failed {
                stage,
                code,
                retryable,
            };
        }
    }

    pub fn record_clean_eof(&self) {
        if let Ok(mut g) = self.state.lock() {
            if !matches!(*g, PipelineHealthState::Failed { .. }) {
                *g = PipelineHealthState::CleanEof;
            }
        }
    }

    pub fn inc_http_retries(&self) -> u64 {
        self.http_retries.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn inc_decode_skips(&self) -> u64 {
        self.decode_skips.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn inc_alsa_xruns(&self) -> u64 {
        self.alsa_xruns.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn inc_alsa_reopens(&self) -> u64 {
        self.alsa_reopens.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn counters(&self) -> PipelineRecoveryCounters {
        PipelineRecoveryCounters {
            http_retries: self.http_retries.load(Ordering::Relaxed),
            decode_skips: self.decode_skips.load(Ordering::Relaxed),
            alsa_xruns: self.alsa_xruns.load(Ordering::Relaxed),
            alsa_reopens: self.alsa_reopens.load(Ordering::Relaxed),
        }
    }

    pub fn last_fault(&self) -> Option<(String, String, bool)> {
        self.last_fault.lock().ok().and_then(|g| g.clone())
    }

    pub fn snapshot(&self) -> PipelineHealthSnapshot {
        let state = self
            .state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(PipelineHealthState::Starting);
        let state_label = state.as_label();
        PipelineHealthSnapshot {
            pipeline_epoch: self.pipeline_epoch,
            barrier_seq: self.barrier_seq,
            state,
            state_label,
            counters: self.counters(),
            last_fault: self.last_fault(),
            last_progress_avr_us: self.last_progress_avr_us.load(Ordering::Acquire),
        }
    }
}

/// Active playback pipeline handle managing the dedicated OS DSP/ingest thread for one session.
pub struct ActivePipelineHandle {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ActivePipelineHandle {
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|h| h.is_finished())
    }

    /// Signals the pipeline thread to exit without blocking the caller (used on hot RPC paths
    /// such as `playback.ready` / `playback.pause` / `playback.stall` so `T_play` lead budgets
    /// are never stalled by an in-flight HTTP Range read).
    pub fn cancel(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.thread.take();
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ActivePipelineHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }
}

pub struct PipelineLaunchParams {
    pub room_id: String,
    pub session_id: String,
    pub barrier_seq: u64,
    pub pipeline_epoch: u64,
    pub stream_url: String,
    pub jellyfin_token: Option<RedactedSecret>,
    pub audio_stream_index: i32,
    pub source_codec: String,
    pub start_pts_us: i64,
    pub t_dac_0_avr_us: i64,
    pub t_play_avr_us: i64,
    pub sendspin_buffer_us: i64,
    pub room_profile: RoomProfileResponse,
    pub eq_profile: RoomEqProfile,
    pub max_safe_volume: f64,
    pub master_volume: f64,
    pub muted: bool,
    pub eq_bypass: bool,
    pub ssrf_policy: SsrfPolicy,
    pub live_hub: SendspinLiveHub,
    pub live_control: Option<Arc<LiveRuntimeControl>>,
    pub live_renderer: Option<Arc<LiveRendererSnapshot>>,
    pub shared_drift: Option<Arc<Mutex<VideoDriftController>>>,
    pub visualizer_frame: Option<Arc<VisualizerHandle>>,
    pub disable_eac3_joc: bool,
    pub preopened_source: Option<Box<dyn AudioSourceStream>>,
    pub hdmi_route: HdmiRouteMode,
    pub effective_bitstream_hw_delay_us: i64,
    pub actual_preroll_us: i64,
    pub max_air_flight_us: i64,
    pub allow_discrete_edits: bool,
    pub force_fallback_flag: Option<Arc<AtomicBool>>,
    pub local_alsa_handle: Option<LocalAlsaHandle>,
    pub rt_handle: Option<tokio::runtime::Handle>,
    pub health_tracker: Option<Arc<PipelineHealthTracker>>,
    pub auto_sync_tap: Option<Arc<AutoSyncReferenceTap>>,
}

/// Aligns bitstream burst 0's `play_at_avr_us` to the trimmed first packet PTS so backward-seek
/// major-sync alignment never pulls burst 0 earlier than `t_dac_0_avr_us`.
pub fn align_bitstream_first_burst_play_at_us(
    t_dac_0_avr_us: i64,
    start_pts_us: i64,
    first_pkt_pts_us: i64,
) -> i64 {
    let delta = first_pkt_pts_us.saturating_sub(start_pts_us);
    t_dac_0_avr_us.saturating_add(delta.max(0))
}

/// Spawns a dedicated named OS thread (`spatialfin-dsp-rt`) that pulls media from Jellyfin over
/// the SSRF-pinned HTTP `Range` reader, decodes frames continuously, runs `SpatialRenderer` ->
/// `DriftMicroResampler` -> `TheaterDspEngine`, and fans out 24-bit interleaved PCM blocks over
/// [SendspinLiveHub] (or streams IEC 61937 bitstream bursts to [LocalAlsaHandle]).
pub fn spawn_session_pipeline(params: PipelineLaunchParams) -> ActivePipelineHandle {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_ref = stop_flag.clone();
    let launch_clear_seq = params.live_hub.current_clear_seq();

    let handle = std::thread::Builder::new()
        .name("spatialfin-dsp-rt".to_string())
        .spawn(move || {
            run_pipeline_loop(params, stop_ref, launch_clear_seq);
        })
        .ok();

    ActivePipelineHandle {
        stop_flag,
        thread: handle,
    }
}

#[allow(dead_code)]
enum BitstreamExit {
    Finished,
    Stopped,
    IngestFailed {
        stage: String,
        code: String,
        retryable: bool,
    },
    AlsaTransient {
        code: &'static str,
    },
    Fallback {
        reason: &'static str,
        buffered_packets: Vec<RawCompressedPacket>,
        resume_pts_us: i64,
    },
}

#[allow(clippy::too_many_arguments)]
fn send_bitstream_cmd_blocking(
    alsa_handle: &LocalAlsaHandle,
    stop: &AtomicBool,
    force_fallback: Option<&AtomicBool>,
    mut cmd: LocalAlsaCommand,
) -> Result<(), &'static str> {
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err("stopped");
        }
        match alsa_handle.bitstream_status() {
            LocalAlsaBitstreamStatus::Failed => return Err("alsa_bitstream_open_failed"),
            LocalAlsaBitstreamStatus::FailedTransient => return Err("alsa_io"),
            LocalAlsaBitstreamStatus::Idle | LocalAlsaBitstreamStatus::Active => {}
        }
        if force_fallback.is_some_and(|f| f.load(Ordering::Acquire)) {
            return Err("room_muted_requires_lpcm");
        }
        match alsa_handle.cmd_tx.try_send(cmd) {
            Ok(()) => return Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                cmd = returned;
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                return Err("alsa_io");
            }
        }
    }
}

fn run_bitstream_loop(
    source: &mut Box<dyn AudioSourceStream>,
    bs_codec: BitstreamCodec,
    params: &PipelineLaunchParams,
    alsa_handle: &LocalAlsaHandle,
    stop: &AtomicBool,
    launch_clear_seq: u64,
) -> BitstreamExit {
    let cfg = bs_codec.alsa_config();
    let burst_dur_us = cfg.pause_burst_duration_us.max(1_000);
    let t_dac_bitstream_0_us =
        params.t_play_avr_us - params.max_air_flight_us - params.effective_bitstream_hw_delay_us;
    let sendspin_buf_us = if params.sendspin_buffer_us > 0 {
        params.sendspin_buffer_us
    } else {
        DEFAULT_SENDSPIN_BUFFER_US
    };

    if let Some(ref snap) = params.live_renderer {
        snap.update_metrics("hdmi_bitstream", None, false, None);
    }
    if let Some(ref tap) = params.auto_sync_tap {
        tap.set_bitstream_codec_params(BitstreamCodecParamsSnapshot {
            codec_name: params.source_codec.clone(),
            sample_rate_hz: cfg.sample_rate_hz,
            channels: cfg.channels,
            extradata: Vec::new(),
        });
    }

    // 1. Emit burst-quantized IEC 61937 Type 3 PAUSE pre-roll before codec-typed frame 0
    let n_preroll = if params.actual_preroll_us > 0 {
        (params.actual_preroll_us + burst_dur_us - 1) / burst_dur_us
    } else {
        0
    };
    let pause_bytes = build_iec61937_pause_burst(cfg.pause_burst_bytes);
    for i in 0..n_preroll {
        let play_at = t_dac_bitstream_0_us - (n_preroll - i) * burst_dur_us;
        if let Err(err) = send_bitstream_cmd_blocking(
            alsa_handle,
            stop,
            params.force_fallback_flag.as_deref(),
            LocalAlsaCommand::BitstreamBurst {
                clear_seq: launch_clear_seq,
                pts_us: i64::MIN,
                play_at_avr_us: play_at,
                config: cfg,
                iec61937_bytes: pause_bytes.clone(),
            },
        ) {
            return if err == "stopped" {
                BitstreamExit::Stopped
            } else if err == "alsa_io" {
                BitstreamExit::AlsaTransient { code: "alsa_io" }
            } else {
                BitstreamExit::Fallback {
                    reason: err,
                    buffered_packets: Vec::new(),
                    resume_pts_us: params.start_pts_us,
                }
            };
        }
    }

    #[cfg(not(feature = "ffmpeg-native"))]
    {
        let _ = (source, pause_bytes, sendspin_buf_us, bs_codec);
        BitstreamExit::Fallback {
            reason: "bitstream_packetize_error",
            buffered_packets: Vec::new(),
            resume_pts_us: params.start_pts_us,
        }
    }

    #[cfg(feature = "ffmpeg-native")]
    {
        use crate::bitstream::ffmpeg_spdif::Iec61937Packetizer;

        let Some(codec_params) = source.bitstream_codec_params() else {
            return BitstreamExit::Fallback {
                reason: "bitstream_packetize_error",
                buffered_packets: Vec::new(),
                resume_pts_us: params.start_pts_us,
            };
        };
        let mut packetizer = match Iec61937Packetizer::new(codec_params, bs_codec) {
            Ok(p) => p,
            Err(e) => {
                warn!("Iec61937Packetizer init failed ({}), failing back to LPCM: {}", bs_codec.as_wire_str(), e);
                return BitstreamExit::Fallback {
                    reason: "bitstream_packetize_error",
                    buffered_packets: Vec::new(),
                    resume_pts_us: params.start_pts_us,
                };
            }
        };

        let mut lookahead: VecDeque<RawCompressedPacket> = VecDeque::new();
        let mut demux_eof = false;
        let fill_lookahead =
            |src: &mut Box<dyn AudioSourceStream>,
             q: &mut VecDeque<RawCompressedPacket>,
             eof: &mut bool,
             target: usize|
             -> Result<(), String> {
                while q.len() < target && !*eof {
                    match src.next_raw_packet()? {
                        Some(p) => q.push_back(p),
                        None => *eof = true,
                    }
                }
                Ok(())
            };

        let mut next_play_at_us = t_dac_bitstream_0_us;
        let mut last_pts_us = params.start_pts_us.max(0);
        let mut drift_ctrl = BitstreamDriftController::new(params.allow_discrete_edits);
        let mut seek_trimmed = params.start_pts_us <= 0;

        loop {
            if stop.load(Ordering::SeqCst) {
                return BitstreamExit::Stopped;
            }
            match alsa_handle.bitstream_status() {
                LocalAlsaBitstreamStatus::Failed => {
                    return BitstreamExit::Fallback {
                        reason: "alsa_bitstream_open_failed",
                        buffered_packets: lookahead.into_iter().collect(),
                        resume_pts_us: last_pts_us,
                    };
                }
                LocalAlsaBitstreamStatus::FailedTransient => {
                    return BitstreamExit::AlsaTransient { code: "alsa_io" };
                }
                LocalAlsaBitstreamStatus::Idle | LocalAlsaBitstreamStatus::Active => {}
            }
            if params
                .force_fallback_flag
                .as_ref()
                .is_some_and(|f| f.load(Ordering::Acquire))
            {
                return BitstreamExit::Fallback {
                    reason: "room_muted_requires_lpcm",
                    buffered_packets: lookahead.into_iter().collect(),
                    resume_pts_us: last_pts_us,
                };
            }

            if let Err(e) = fill_lookahead(source, &mut lookahead, &mut demux_eof, 48) {
                warn!("Bitstream demux/ingest error: {}", e);
                if let Some((stage, code, retryable)) =
                    params.health_tracker.as_ref().and_then(|h| h.last_fault())
                {
                    return BitstreamExit::IngestFailed {
                        stage,
                        code,
                        retryable,
                    };
                }
                return BitstreamExit::IngestFailed {
                    stage: "ingest".to_string(),
                    code: "http_reset".to_string(),
                    retryable: true,
                };
            }
            if lookahead.is_empty() {
                if let Err(e) = packetizer.flush() {
                    warn!("Bitstream spdif flush error: {}", e);
                }
                while let Some((b_pts, bytes)) = packetizer.pop_burst() {
                    if let Err(err) = send_bitstream_cmd_blocking(
                        alsa_handle,
                        stop,
                        params.force_fallback_flag.as_deref(),
                        LocalAlsaCommand::BitstreamBurst {
                            clear_seq: launch_clear_seq,
                            pts_us: b_pts,
                            play_at_avr_us: next_play_at_us,
                            config: cfg,
                            iec61937_bytes: bytes,
                        },
                    ) {
                        return if err == "stopped" {
                            BitstreamExit::Stopped
                        } else if err == "alsa_io" {
                            BitstreamExit::AlsaTransient { code: "alsa_io" }
                        } else {
                            BitstreamExit::Fallback {
                                reason: err,
                                buffered_packets: Vec::new(),
                                resume_pts_us: b_pts.max(0),
                            }
                        };
                    }
                    next_play_at_us += burst_dur_us;
                }
                return BitstreamExit::Finished;
            }

            // Skip backward-seek pre-roll cleanly at independent/major-sync boundaries and shift
            // burst 0's launch time by `(first_pkt.pts_us - params.start_pts_us)` (clamped >= 0).
            if !seek_trimmed {
                while lookahead.len() > 1 {
                    let front = lookahead.front().unwrap();
                    let next_p = lookahead.get(1).unwrap();
                    if front.pts_us + front.duration_us <= params.start_pts_us {
                        if matches!(bs_codec, BitstreamCodec::TrueHd | BitstreamCodec::TrueHdAtmos)
                            && !next_p.is_major_sync
                        {
                            break;
                        }
                        if matches!(bs_codec, BitstreamCodec::Eac3 | BitstreamCodec::Eac3Joc)
                            && is_eac3_dependent_packet(&next_p.data)
                        {
                            break;
                        }
                        lookahead.pop_front();
                    } else {
                        break;
                    }
                }
                if let Some(first_pkt) = lookahead.front() {
                    next_play_at_us = align_bitstream_first_burst_play_at_us(
                        params.t_dac_0_avr_us,
                        params.start_pts_us,
                        first_pkt.pts_us,
                    );
                }
                seek_trimmed = true;
            }

            // Evaluate discrete bitstream drift correction
            if let Some(sample) = params
                .shared_drift
                .as_ref()
                .and_then(|s| s.lock().ok().map(|d| d.bitstream_drift_sample()))
            {
                let prev_edit = drift_ctrl.last_edit_avr_us();
                match drift_ctrl.evaluate(
                    sample.drift_us,
                    sample.clock_uncertainty_us,
                    clock_boottime_us(),
                ) {
                    BitstreamDriftAction::Hold => {}
                    BitstreamDriftAction::InsertPauseBurst => {
                        info!(
                            "Bitstream drift edit: InsertPauseBurst drift_us={} uncertainty_us={}",
                            sample.drift_us, sample.clock_uncertainty_us
                        );
                        if let Err(err) = send_bitstream_cmd_blocking(
                            alsa_handle,
                            stop,
                            params.force_fallback_flag.as_deref(),
                            LocalAlsaCommand::BitstreamBurst {
                                clear_seq: launch_clear_seq,
                                pts_us: i64::MIN,
                                play_at_avr_us: next_play_at_us,
                                config: cfg,
                                iec61937_bytes: pause_bytes.clone(),
                            },
                        ) {
                            return if err == "stopped" {
                                BitstreamExit::Stopped
                            } else if err == "alsa_io" {
                                BitstreamExit::AlsaTransient { code: "alsa_io" }
                            } else {
                                BitstreamExit::Fallback {
                                    reason: err,
                                    buffered_packets: lookahead.into_iter().collect(),
                                    resume_pts_us: last_pts_us,
                                }
                            };
                        }
                        next_play_at_us += burst_dur_us;
                        if let Some(ref sd) = params.shared_drift {
                            if let Ok(mut d) = sd.lock() {
                                d.notify_discrete_edit();
                            }
                        }
                    }
                    BitstreamDriftAction::DropAccessUnit => {
                        let dropped = if matches!(
                            bs_codec,
                            BitstreamCodec::TrueHd | BitstreamCodec::TrueHdAtmos
                        ) {
                            // Never drop mid-MAT-frame: only drop if consecutive major syncs are <= 40 ms apart
                            let major_idxs: Vec<usize> = lookahead
                                .iter()
                                .enumerate()
                                .filter(|(_, p)| p.is_major_sync)
                                .map(|(i, _)| i)
                                .take(2)
                                .collect();
                            if major_idxs.len() == 2
                                && (lookahead[major_idxs[1]].pts_us
                                    - lookahead[major_idxs[0]].pts_us)
                                    <= 40_000
                            {
                                for _ in 0..major_idxs[1] {
                                    lookahead.pop_front();
                                }
                                let _ = packetizer.reset_at_major_sync();
                                true
                            } else {
                                false
                            }
                        } else if matches!(bs_codec, BitstreamCodec::Eac3 | BitstreamCodec::Eac3Joc)
                        {
                            let mut dropped_any = false;
                            if lookahead.pop_front().is_some() {
                                dropped_any = true;
                                while lookahead
                                    .front()
                                    .is_some_and(|p| is_eac3_dependent_packet(&p.data))
                                {
                                    lookahead.pop_front();
                                }
                            }
                            dropped_any
                        } else {
                            lookahead.pop_front().is_some()
                        };
                        if dropped {
                            info!(
                                "Bitstream drift edit: DropAccessUnit drift_us={} uncertainty_us={}",
                                sample.drift_us, sample.clock_uncertainty_us
                            );
                            if let Some(ref sd) = params.shared_drift {
                                if let Ok(mut d) = sd.lock() {
                                    d.notify_discrete_edit();
                                }
                            }
                        } else {
                            drift_ctrl.rollback_edit(prev_edit);
                        }
                    }
                }
            }

            let Some(pkt) = lookahead.pop_front() else {
                continue;
            };
            if let Some(ref tap) = params.auto_sync_tap {
                let now_us = clock_boottime_us();
                if tap.is_armed(now_us) {
                    tap.push_bitstream_packet(
                        now_us,
                        params.barrier_seq,
                        pkt.pts_us,
                        pkt.is_major_sync,
                        &pkt.data,
                    );
                }
            }
            last_pts_us = pkt.pts_us;
            let pkt_dur_us = pkt.duration_us;
            if let Err(e) = packetizer.push_packet(pkt.pts_us, &pkt.data) {
                warn!("Bitstream packetize error: {}", e);
                return BitstreamExit::Fallback {
                    reason: "bitstream_packetize_error",
                    buffered_packets: std::iter::once(pkt).chain(lookahead).collect(),
                    resume_pts_us: last_pts_us,
                };
            }

            while let Some((burst_pts_us, iec61937_bytes)) = packetizer.pop_burst() {
                let burst_bytes_len = iec61937_bytes.len();
                if let Err(err) = send_bitstream_cmd_blocking(
                    alsa_handle,
                    stop,
                    params.force_fallback_flag.as_deref(),
                    LocalAlsaCommand::BitstreamBurst {
                        clear_seq: launch_clear_seq,
                        pts_us: burst_pts_us,
                        play_at_avr_us: next_play_at_us,
                        config: cfg,
                        iec61937_bytes,
                    },
                ) {
                    return if err == "stopped" {
                        BitstreamExit::Stopped
                    } else if err == "alsa_io" {
                        BitstreamExit::AlsaTransient { code: "alsa_io" }
                    } else {
                        BitstreamExit::Fallback {
                            reason: err,
                            buffered_packets: lookahead.into_iter().collect(),
                            resume_pts_us: burst_pts_us.max(0),
                        }
                    };
                }
                if let Some(ref h) = params.health_tracker {
                    h.record_streaming(clock_boottime_us());
                }
                let step_us = if burst_bytes_len > 0 && cfg.sample_rate_hz > 0 && cfg.channels > 0 {
                    ((burst_bytes_len as i64) * 1_000_000)
                        / ((cfg.channels as i64) * 2 * (cfg.sample_rate_hz as i64))
                } else if pkt_dur_us > 0 {
                    pkt_dur_us
                } else {
                    burst_dur_us
                };
                next_play_at_us += step_us;

                // Demand-driven burst-fill pacing
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return BitstreamExit::Stopped;
                    }
                    match alsa_handle.bitstream_status() {
                        LocalAlsaBitstreamStatus::Failed => {
                            return BitstreamExit::Fallback {
                                reason: "alsa_bitstream_open_failed",
                                buffered_packets: lookahead.into_iter().collect(),
                                resume_pts_us: last_pts_us,
                            };
                        }
                        LocalAlsaBitstreamStatus::FailedTransient => {
                            return BitstreamExit::AlsaTransient { code: "alsa_io" };
                        }
                        LocalAlsaBitstreamStatus::Idle | LocalAlsaBitstreamStatus::Active => {}
                    }
                    if params
                        .force_fallback_flag
                        .as_ref()
                        .is_some_and(|f| f.load(Ordering::Acquire))
                    {
                        return BitstreamExit::Fallback {
                            reason: "room_muted_requires_lpcm",
                            buffered_packets: lookahead.into_iter().collect(),
                            resume_pts_us: last_pts_us,
                        };
                    }
                    let now_us = clock_boottime_us();
                    let lead_ahead_us = next_play_at_us - now_us;
                    if lead_ahead_us <= sendspin_buf_us {
                        break;
                    }
                    let sleep_us = (lead_ahead_us - sendspin_buf_us).min(10_000) as u64;
                    if sleep_us > 0 {
                        std::thread::sleep(Duration::from_micros(sleep_us));
                    }
                }
            }
        }
    }
}

fn run_pipeline_loop(mut params: PipelineLaunchParams, stop: Arc<AtomicBool>, mut launch_clear_seq: u64) {
    let span = info_span!(
        "spatialfin_dsp_rt",
        room_id = %params.room_id,
        session_id = %params.session_id,
        barrier_seq = params.barrier_seq,
        pipeline_epoch = params.pipeline_epoch
    );
    let _entered = span.enter();
    info!("spatialfin-dsp-rt starting url={} pts={}", params.stream_url, params.start_pts_us);
    let mut owned_rt: Option<tokio::runtime::Runtime> = None;
    let mut source = if let Some(pre) = params.preopened_source.take() {
        pre
    } else {
        let rt_handle = if let Some(handle) = params
            .rt_handle
            .as_ref()
            .filter(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            handle.clone()
        } else {
            let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
            else {
                warn!("Failed to initialize pipeline ingest runtime");
                if let Some(ref h) = params.health_tracker {
                    h.record_failed("ingest", "http_reset", true);
                }
                return;
            };
            let h = rt.handle().clone();
            owned_rt = Some(rt);
            h
        };
        match open_audio_source_stream_blocking_with_health(
            RangeReaderConfig {
                url: params.stream_url.clone(),
                jellyfin_token: params.jellyfin_token.clone(),
                skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
                ssrf_policy: params.ssrf_policy.clone(),
            },
            params.source_codec.clone(),
            params.audio_stream_index,
            params.start_pts_us,
            rt_handle,
            params.health_tracker.clone(),
            Some(stop.clone()),
        ) {
            Ok(src) => src,
            Err(e) => {
                warn!("Pipeline audio stream open failed: {}", e);
                if let Some(ref h) = params.health_tracker {
                    h.record_failed(e.stage, e.code, e.retryable);
                }
                return;
            }
        }
    };
    let _keep_rt_alive = owned_rt;

    let live_control = params.live_control.clone().unwrap_or_else(|| {
        Arc::new(LiveRuntimeControl::new(
            params.master_volume,
            params.muted,
            params.eq_bypass,
        ))
    });

    let mut fallback_override_reason: Option<&'static str> = None;
    let mut base_t_dac_0_avr_us = params.t_dac_0_avr_us;
    let mut base_t_play_avr_us = params.t_play_avr_us;
    let mut effective_sendspin_buf_us = if params.sendspin_buffer_us > 0 {
        params.sendspin_buffer_us
    } else {
        DEFAULT_SENDSPIN_BUFFER_US
    };
    let mut rejoin_pts_sync = false;

    if let HdmiRouteMode::HdmiBitstream(bs_codec) = params.hdmi_route {
        if let Some(ref alsa_handle) = params.local_alsa_handle {
            match run_bitstream_loop(
                &mut source,
                bs_codec,
                &params,
                alsa_handle,
                &stop,
                launch_clear_seq,
            ) {
                BitstreamExit::Finished => {
                    if let Some(ref h) = params.health_tracker {
                        h.record_clean_eof();
                    }
                    return;
                }
                BitstreamExit::Stopped => return,
                BitstreamExit::IngestFailed {
                    stage,
                    code,
                    retryable,
                } => {
                    warn!(
                        "HDMI bitstream halted on ingest/demux fault (stage={} code={} retryable={}); NOT latching bitstream downgrade",
                        stage, code, retryable
                    );
                    if let Some(ref h) = params.health_tracker {
                        h.record_failed(stage, code, retryable);
                    }
                    return;
                }
                BitstreamExit::AlsaTransient { code } => {
                    warn!(
                        "HDMI bitstream halted on transient ALSA fault (code={}); NOT latching bitstream downgrade",
                        code
                    );
                    if let Some(ref h) = params.health_tracker {
                        h.record_failed("alsa", code, true);
                    }
                    return;
                }
                BitstreamExit::Fallback {
                    reason,
                    mut buffered_packets,
                    resume_pts_us,
                } => {
                    warn!(
                        "HDMI bitstream triggered mid-stream LPCM fallback (reason={}, resume_pts_us={})",
                        reason, resume_pts_us
                    );
                    // 5-step deterministic mid-stream fallback:
                    // (1) Bump clear_seq & flush ALSA queue
                    params.live_hub.broadcast_stream_clear();
                    launch_clear_seq = params.live_hub.current_clear_seq();
                    let fallback_dsp_delay_us = params.eq_profile.eq_group_delay_us.max(0)
                        + crate::dsp::LIMITER_LOOKAHEAD_US;
                    let fallback_hw_delay_us = params
                        .room_profile
                        .speakers
                        .iter()
                        .map(|s| s.fixed_hw_delay_us.clamp(0, crate::timing::MAX_HW_DELAY_US))
                        .max()
                        .unwrap_or(0);
                    // (2) Switch ALSA handle to LPCM (clears AES0 non-audio bit)
                    if let Err(e) = alsa_handle.send_prepare_mode_blocking(
                        LocalAlsaOutputMode::Lpcm,
                        launch_clear_seq,
                        params.shared_drift.clone(),
                        fallback_dsp_delay_us,
                        params.max_air_flight_us,
                        fallback_hw_delay_us,
                    ) {
                        warn!("ALSA LPCM fallback prepare_mode failed: {}", e);
                        if let Some(ref h) = params.health_tracker {
                            h.record_failed("alsa", "alsa_open_failed", false);
                        }
                        return;
                    }
                    // (3) Disable bitstream drift mode (re-enable PI micro-resampler)
                    if let Some(ref sd) = params.shared_drift {
                        if let Ok(mut d) = sd.lock() {
                            d.set_bitstream_mode(false);
                            d.reset();
                        }
                    }
                    // (4) Requeue unplayed compressed packets aligning TrueHD/E-AC-3 sync boundary
                    if matches!(bs_codec, BitstreamCodec::TrueHd | BitstreamCodec::TrueHdAtmos) {
                        if let Some(idx) = buffered_packets.iter().position(|p| p.is_major_sync) {
                            buffered_packets.drain(..idx);
                        }
                    }
                    if !buffered_packets.is_empty() {
                        source.push_front_raw_packets(buffered_packets);
                    }
                    fallback_override_reason = Some(reason);
                    let now_rejoin = clock_boottime_us();
                    effective_sendspin_buf_us = 80_000; // Local-only HDMI fast rejoin without 600 ms fill
                    let (rejoin_t_dac_0, rejoin_t_play, _, _) =
                        crate::timing::compute_unified_causal_launch(
                            now_rejoin,
                            0,
                            fallback_dsp_delay_us,
                            fallback_hw_delay_us,
                            params.max_air_flight_us,
                            effective_sendspin_buf_us,
                            0,
                            crate::timing::LAUNCH_MARGIN_US,
                        );
                    base_t_dac_0_avr_us = rejoin_t_dac_0;
                    base_t_play_avr_us = rejoin_t_play;
                    rejoin_pts_sync = true;
                }
            }
        }
    }

    let is_eac3_codec = params.source_codec.eq_ignore_ascii_case("eac3")
        || params.source_codec.eq_ignore_ascii_case("eac3-joc")
        || source.codec_name().eq_ignore_ascii_case("eac3")
        || source.codec_name().eq_ignore_ascii_case("eac3-joc");
    let mut renderer: Box<dyn SpatialRenderer> = if params.source_codec.eq_ignore_ascii_case("truehd")
        || source.codec_name().eq_ignore_ascii_case("truehd")
    {
        Box::new(TrueHdAtmosRenderer::new(
            params.room_profile.layout.clone(),
            &params.room_profile.speakers,
        ))
    } else if is_eac3_codec && !params.disable_eac3_joc {
        Box::new(Eac3JocAtmosRenderer::new(
            params.room_profile.layout.clone(),
            &params.room_profile.speakers,
        ))
    } else {
        Box::new(IdentityBedRenderer::new(
            source.codec_name().to_string(),
            params.room_profile.layout.clone(),
        ))
    };

    let mut dsp = TheaterDspEngine::new(
        &params.room_profile,
        params.eq_profile.clone(),
        params.max_safe_volume,
    );
    let (init_vol, init_muted, init_eq_bypass, init_upmix, _) = live_control.snapshot();
    dsp.set_volume(init_vol, init_muted);
    dsp.set_eq_bypass(init_eq_bypass);
    dsp.set_upmix_mode(init_upmix);
    let mut seen_crossover_version = live_control.crossover_version();
    dsp.update_crossovers_hz(&live_control.crossover_hz_snapshot());

    if fallback_override_reason.is_some() {
        base_t_play_avr_us =
            base_t_dac_0_avr_us + dsp.dsp_group_delay_us() + params.max_air_flight_us;
    }

    if let Some(ref snap) = params.live_renderer {
        let st = renderer.status();
        snap.update_metrics(
            &st.renderer_mode,
            st.active_oamd_objects,
            fallback_override_reason.is_some() || st.fallback_active,
            fallback_override_reason.or(st.fallback_reason.as_deref()),
        );
    }

    let mut resampler = DriftMicroResampler::new();
    let mut visualizer_acc = RtVisualizerAccumulator::default();
    let mut visualizer_obj_buf = [VisualizerObjectSlot::default(); 16];
    let mut eof_reached = false;
    let mut media_pts_us: f64 = params.start_pts_us.max(0) as f64;
    let mut block_idx: i64 = 0;
    let mut fade_samples_done: usize = 0;
    let sendspin_buf_us = effective_sendspin_buf_us;

    info!(
        "spatialfin-dsp-rt streaming codec={} mode={} start_pts_us={} t_dac_0_us={} peers={}",
        source.codec_name(),
        renderer.status().renderer_mode,
        params.start_pts_us,
        base_t_dac_0_avr_us,
        params.live_hub.connected_peer_count()
    );

    while !stop.load(Ordering::SeqCst) {
        let (_, _, _, _, target_ppm) = live_control.snapshot();

        while !eof_reached && !resampler.can_pull_480() {
            // Re-check stop flag between network decodes
            if stop.load(Ordering::SeqCst) {
                return;
            }
            match source.next_chunk_48k() {
                Ok(Some(chunk)) => {
                    if rejoin_pts_sync && chunk.pts_us >= 0 {
                        media_pts_us = chunk.pts_us as f64;
                        rejoin_pts_sync = false;
                    }
                    let mut pushed_atmos = false;
                    if !chunk.raw_truehd_packets.is_empty() && !renderer.status().fallback_active {
                        for (pkt_pts, data, is_major_sync) in chunk.raw_truehd_packets {
                            let raw_pkt = IngestPacket::Compressed {
                                codec: "truehd".to_string(),
                                pts_us: pkt_pts,
                                data,
                                is_major_sync,
                            };
                            if let Ok(logical) = renderer.render(&raw_pkt) {
                                if !renderer.status().fallback_active && logical.frames > 0 {
                                    resampler.push_block(&logical);
                                    pushed_atmos = true;
                                }
                            }
                            if renderer.status().fallback_active {
                                let st = renderer.status();
                                if let Some(ref snap) = params.live_renderer {
                                    snap.update_from_status(&st);
                                }
                                warn!(
                                    "TrueHD Atmos renderer failed over to FFmpeg PCM bed: {:?}",
                                    st.fallback_reason
                                );
                                break;
                            }
                        }
                    }
                    if !pushed_atmos && !chunk.raw_eac3_packets.is_empty() {
                        let was_fallback = renderer.status().fallback_active;
                        let joc_pkt = IngestPacket::Eac3JocFrame {
                            pts_us: chunk.pts_us,
                            raw_syncframes: chunk.raw_eac3_packets,
                            core_pcm: chunk.interleaved_48k,
                            channels: chunk.channels,
                            sample_rate_hz: chunk.sample_rate_hz,
                            trim_leading_samples: chunk.trim_leading_samples,
                        };
                        if let Ok(logical) = renderer.render(&joc_pkt) {
                            if logical.frames > 0 {
                                resampler.push_block(&logical);
                            }
                        }
                        if !was_fallback && renderer.status().fallback_active {
                            let st = renderer.status();
                            if let Some(ref snap) = params.live_renderer {
                                snap.update_from_status(&st);
                            }
                            warn!(
                                "E-AC-3 JOC Atmos renderer failed over to FFmpeg PCM bed: {:?}",
                                st.fallback_reason
                            );
                        }
                    } else if !pushed_atmos {
                        let pkt = IngestPacket::DecodedPcm {
                            pts_us: chunk.pts_us,
                            sample_rate_hz: chunk.sample_rate_hz,
                            channels: chunk.channels,
                            interleaved: chunk.interleaved_48k,
                        };
                        if let Ok(logical) = renderer.render(&pkt) {
                            resampler.push_block(&logical);
                        }
                    }
                }
                Ok(None) => {
                    eof_reached = true;
                    let eof_tail = renderer.flush_eof(media_pts_us.round() as i64);
                    if eof_tail.frames > 0 {
                        resampler.push_block(&eof_tail);
                    }
                    if resampler.buffered_frames() > 0 {
                        // Pad tail so final partial block flushes cleanly
                        resampler.push_silence(DSP_BLOCK_FRAMES + 8);
                    }
                    break;
                }
                Err(e) => {
                    warn!("spatialfin-dsp-rt decode/ingest error: {}", e);
                    if let Some(ref h) = params.health_tracker {
                        if !matches!(h.snapshot().state, PipelineHealthState::Failed { .. }) {
                            if e.starts_with("ingest/") {
                                let code = e
                                    .split_once(':')
                                    .map(|(head, _)| head.trim_start_matches("ingest/"))
                                    .unwrap_or("http_reset");
                                let retryable = !matches!(
                                    code,
                                    "http_auth" | "http_not_found" | "ssrf_rejected"
                                );
                                h.record_failed("ingest", code, retryable);
                            } else {
                                h.record_failed("decode", "decode_error", false);
                            }
                        }
                    }
                    return;
                }
            }
            if resampler.can_pull_480() {
                break;
            }
        }

        let Some((mut block, consumed_frames)) =
            resampler.pull_480_frames(target_ppm, media_pts_us.round() as i64)
        else {
            break;
        };

        // 30 ms cosine fade-in on stream start / seek (Spec 2 CUJ 1)
        if fade_samples_done < FADE_IN_FRAMES {
            apply_fade_in(&mut block, fade_samples_done);
            fade_samples_done = (fade_samples_done + block.frames).min(FADE_IN_FRAMES);
        }

        let (vol, muted, eq_bypass, upmix_mode, _) = live_control.snapshot();
        dsp.set_volume(vol, muted);
        dsp.set_eq_bypass(eq_bypass);
        dsp.set_upmix_mode(upmix_mode);
        let cur_xover_ver = live_control.crossover_version();
        if cur_xover_ver != seen_crossover_version {
            seen_crossover_version = cur_xover_ver;
            dsp.update_crossovers_hz(&live_control.crossover_hz_snapshot());
        }

        if block_idx % 100 == 0 {
            if let Some(ref snap) = params.live_renderer {
                let (mode, objs, fb, reason) = renderer.live_metrics();
                snap.update_metrics(
                    mode,
                    objs,
                    fallback_override_reason.is_some() || fb,
                    fallback_override_reason.or(reason),
                );
            }
        }

        let processed = dsp.process_block(&block);
        if let Some(ref vis) = params.visualizer_frame {
            if visualizer_acc.accumulate(&processed) {
                let (spk_slots, spk_count) = visualizer_acc.finish_and_reset();
                let (mode_str, _, _, _) = renderer.live_metrics();
                let obj_count = renderer.snapshot_objects(&mut visualizer_obj_buf);
                vis.publish_rt(mode_str, &visualizer_obj_buf, obj_count, &spk_slots, spk_count);
            }
        }
        let play_at_avr_us = base_t_dac_0_avr_us + block_idx * 10_000;
        let t_mlp_avr_us = base_t_play_avr_us + block_idx * 10_000;
        let pts_rounded = media_pts_us.round() as i64;

        if let Some(ref tap) = params.auto_sync_tap {
            let now_us = clock_boottime_us();
            if tap.is_armed(now_us) {
                let mono = downmix_processed_block_to_mono_i16(&processed);
                // Tag with actual DAC wire time `play_at_avr_us` (t_dac_avr_us), NOT +dsp_group_delay_us.
                tap.push_lpcm_mono_48k_block(now_us, params.barrier_seq, play_at_avr_us, mono);
            }
        }

        #[cfg(feature = "alsa-native")]
        let alsa_owns_drift_anchor = params.local_alsa_handle.is_some();
        #[cfg(not(feature = "alsa-native"))]
        let alsa_owns_drift_anchor = false;
        if !alsa_owns_drift_anchor && block_idx % 5 == 0 {
            if let Some(ref shared_drift) = params.shared_drift {
                if let Ok(mut d) = shared_drift.lock() {
                    d.record_emitted(t_mlp_avr_us, pts_rounded);
                }
            }
        }

        let packets = pack_processed_block_for_hub(&processed);
        if stop.load(Ordering::SeqCst) {
            return;
        }
        params.live_hub.send_audio_chunks_for_epoch(
            launch_clear_seq,
            pts_rounded,
            play_at_avr_us,
            packets,
        );
        if let Some(ref h) = params.health_tracker {
            h.record_streaming(clock_boottime_us());
        }

        media_pts_us += consumed_frames * 1_000_000.0 / BUS_SAMPLE_RATE_HZ as f64;
        block_idx += 1;

        if eof_reached && resampler.buffered_frames() < DSP_BLOCK_FRAMES + 6 {
            if let Some(ref h) = params.health_tracker {
                h.record_clean_eof();
            }
            break;
        }

        // Demand-driven burst-fill up to `sendspin_buffer_us`, then pace 10 ms ahead
        loop {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let now_us = clock_boottime_us();
            let lead_ahead_us = play_at_avr_us - now_us;
            if lead_ahead_us <= sendspin_buf_us {
                break;
            }
            let sleep_us = (lead_ahead_us - sendspin_buf_us).min(10_000) as u64;
            if sleep_us > 0 {
                std::thread::sleep(Duration::from_micros(sleep_us));
            }
        }
    }

    info!("spatialfin-dsp-rt finished (blocks={} stop={})", block_idx, stop.load(Ordering::SeqCst));
}

fn apply_fade_in(block: &mut LogicalAudioBlock, start_sample: usize) {
    for f in 0..block.frames {
        let idx = start_sample + f;
        if idx >= FADE_IN_FRAMES {
            break;
        }
        let phase = (idx as f32) / (FADE_IN_FRAMES as f32);
        let gain = 0.5 * (1.0 - (std::f32::consts::PI * phase).cos());
        for ch in &mut block.channels {
            ch[f] *= gain;
        }
    }
}

fn pack_processed_block_for_hub(
    block: &crate::dsp::ProcessedPhysicalBlock,
) -> HashMap<String, (u32, Vec<u8>)> {
    let mut by_client: HashMap<String, Vec<(u32, &[f32])>> = HashMap::new();
    for (_role, client_id, ch_idx, samples) in &block.speaker_samples {
        by_client
            .entry(client_id.clone())
            .or_default()
            .push((*ch_idx, samples.as_slice()));
    }
    let mut out = HashMap::new();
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
        out.insert(client_id, (max_ch as u32, buf));
    }
    out
}
