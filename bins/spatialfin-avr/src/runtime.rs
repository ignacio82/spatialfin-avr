use crate::dsp::{
    compute_logical_crossovers, DriftMicroResampler, RoomEqProfile, TheaterDspEngine, UpmixMode,
    VideoDriftController, DSP_BLOCK_FRAMES,
};
use crate::eac3_joc::Eac3JocAtmosRenderer;
use crate::ingest::{open_audio_source_stream_blocking, IngestPacket, RangeReaderConfig, DEFAULT_RANGE_SKIP_THRESHOLD_BYTES};
use crate::sendspin::SendspinLiveHub;
use crate::spatial::{
    IdentityBedRenderer, LogicalAudioBlock, RendererStatus, SpatialRenderer, VisualizerObjectSlot,
    LOGICAL_BUS_CHANNELS,
};
use crate::truehd_vbap::TrueHdAtmosRenderer;
use crate::visualizer::{RtVisualizerAccumulator, VisualizerHandle};
use avr_protocol::ssrf::SsrfPolicy;
use avr_protocol::{
    clock_boottime_us, RedactedSecret, RoomProfileResponse, RoomSpeakerConfig, BUS_SAMPLE_RATE_HZ,
    DEFAULT_SENDSPIN_BUFFER_US,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{info, warn};

const FADE_IN_FRAMES: usize = 1_440; // 30 ms at 48 kHz
const OAMD_NONE_SENTINEL: u16 = u16::MAX;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveRendererModeCode {
    Idle = 0,
    Bed = 1,
    TrueHdVbap = 2,
    Eac3Joc = 3,
}

impl LiveRendererModeCode {
    pub fn from_mode_str(mode: &str) -> Self {
        match mode {
            "truehd_vbap" => Self::TrueHdVbap,
            "eac3_joc" => Self::Eac3Joc,
            "bed" => Self::Bed,
            _ => Self::Idle,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Bed,
            2 => Self::TrueHdVbap,
            3 => Self::Eac3Joc,
            _ => Self::Idle,
        }
    }

    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Bed => Some("bed"),
            Self::TrueHdVbap => Some("truehd_vbap"),
            Self::Eac3Joc => Some("eac3_joc"),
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
}

impl LiveFallbackReasonCode {
    fn from_opt_str(reason: Option<&str>) -> Self {
        match reason {
            None => Self::None,
            Some("oamd_parse_error") => Self::OamdParseError,
            Some("truehd_decode_error") => Self::TrueHdDecodeError,
            Some("joc_parse_error") => Self::JocParseError,
            Some(_) => Self::Other,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::OamdParseError,
            2 => Self::TrueHdDecodeError,
            3 => Self::Other,
            4 => Self::JocParseError,
            _ => Self::None,
        }
    }

    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::OamdParseError => Some("oamd_parse_error"),
            Self::TrueHdDecodeError => Some("truehd_decode_error"),
            Self::JocParseError => Some("joc_parse_error"),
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

/// Active playback pipeline handle managing the dedicated OS DSP/ingest thread for one session.
pub struct ActivePipelineHandle {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ActivePipelineHandle {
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
}

/// Spawns a dedicated named OS thread (`spatialfin-dsp-rt`) that pulls media from Jellyfin over
/// the SSRF-pinned HTTP `Range` reader, decodes frames continuously, runs `SpatialRenderer` ->
/// `DriftMicroResampler` -> `TheaterDspEngine`, and fans out 24-bit interleaved PCM blocks over
/// [SendspinLiveHub].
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

fn run_pipeline_loop(params: PipelineLaunchParams, stop: Arc<AtomicBool>, launch_clear_seq: u64) {
    info!("spatialfin-dsp-rt starting url={} pts={}", params.stream_url, params.start_pts_us);
    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
    else {
        warn!("Failed to initialize pipeline ingest runtime");
        return;
    };

    let mut source = match open_audio_source_stream_blocking(
        RangeReaderConfig {
            url: params.stream_url.clone(),
            jellyfin_token: params.jellyfin_token.clone(),
            skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
            ssrf_policy: params.ssrf_policy.clone(),
        },
        params.source_codec.clone(),
        params.audio_stream_index,
        params.start_pts_us,
        rt.handle().clone(),
    ) {
        Ok(src) => src,
        Err(e) => {
            warn!("Pipeline audio stream open failed: {}", e);
            return;
        }
    };

    let live_control = params.live_control.clone().unwrap_or_else(|| {
        Arc::new(LiveRuntimeControl::new(
            params.master_volume,
            params.muted,
            params.eq_bypass,
        ))
    });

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

    if let Some(ref snap) = params.live_renderer {
        snap.update_from_status(&renderer.status());
    }

    let mut resampler = DriftMicroResampler::new();
    let mut visualizer_acc = RtVisualizerAccumulator::default();
    let mut visualizer_obj_buf = [VisualizerObjectSlot::default(); 16];
    let mut eof_reached = false;
    let mut media_pts_us: f64 = params.start_pts_us.max(0) as f64;
    let mut block_idx: i64 = 0;
    let mut fade_samples_done: usize = 0;
    let sendspin_buf_us = if params.sendspin_buffer_us > 0 {
        params.sendspin_buffer_us
    } else {
        DEFAULT_SENDSPIN_BUFFER_US
    };

    info!(
        "spatialfin-dsp-rt streaming codec={} mode={} start_pts_us={} t_dac_0_us={} peers={}",
        source.codec_name(),
        renderer.status().renderer_mode,
        params.start_pts_us,
        params.t_dac_0_avr_us,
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
                    warn!("spatialfin-dsp-rt decode error: {}", e);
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
                snap.update_metrics(mode, objs, fb, reason);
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
        let play_at_avr_us = params.t_dac_0_avr_us + block_idx * 10_000;
        let t_mlp_avr_us = params.t_play_avr_us + block_idx * 10_000;
        let pts_rounded = media_pts_us.round() as i64;

        if block_idx % 5 == 0 {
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

        media_pts_us += consumed_frames * 1_000_000.0 / BUS_SAMPLE_RATE_HZ as f64;
        block_idx += 1;

        if eof_reached && resampler.buffered_frames() < DSP_BLOCK_FRAMES + 6 {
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
