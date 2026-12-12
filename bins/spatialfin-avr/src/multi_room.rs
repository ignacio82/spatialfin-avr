use crate::auto_sync_ref::{
    extract_8k_mono_reference, validate_sync_window, AutoSyncReferenceTap, SyncRefErrorCode,
    TapCaptureMode, DEFAULT_ARM_DURATION_MS, SYNC_DECODE_TIMEOUT_SECS,
};
use crate::bitstream::{detect_stream_object_audio, parse_allow_discrete_edits};
use crate::calibration_audio::{
    build_sweep_signals, generate_bandlimited_pink_noise_signal, generate_chime_signal,
    generate_hdmi_wakeup_dither, generate_lfe_chime_signal, generate_lfe_pink_noise_signal,
    generate_lipsync_chirp_signal, generate_pink_noise_signal, resolve_target_role,
    spawn_calibration_timeline, CalibrationPlaybackHandle, TimedRoleSignal, CALIBRATION_LEAD_US,
};
use crate::calibration_tier1::import_camilladsp_bundle;
use crate::calibration_tier2::{
    build_sweep_plan, solve_tier2_sweep, ActiveSweepPlan, CalibrationDraftState,
    REF_CHIRP_DURATION_S,
};
use crate::dsp::{
    compute_logical_crossovers, compute_room_timing_delays, RoomEqProfile, TheaterDspEngine,
    UpmixMode, VideoDriftController,
};
use crate::timing::{
    canonical_codec_family, compute_unified_causal_launch, eld_monitor_matches,
    resolve_effective_hw_delay, BITSTREAM_DECODE_PRIME_US, BITSTREAM_PREROLL_COLD_US,
    BITSTREAM_PREROLL_WARM_US, LAUNCH_MARGIN_US, LPCM_DECODE_PRIME_US, MAX_HW_DELAY_US,
    MAX_LEARNED_HW_DELAYS_PER_ROOM,
};
use crate::hdmi_cec::{CecStepOutcome, HdmiCecVolumeBridge, VolumeControlMode};
use crate::hdmi_routing::{
    decide_hdmi_output_route, is_single_hdmi_room, normalize_stream_codec, HdmiOutputPolicy,
    HdmiRouteDecision, HdmiRouteInput, HdmiRouteMode, StreamProbeResult,
};
use crate::ingest::{
    open_audio_source_stream_blocking_with_health, AudioSourceStream, RangeReaderConfig,
    DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
};
use crate::local_alsa::{
    discover_local_alsa_outputs, is_deterministic_alsa_capability_error, lookup_cached_device,
    probe_local_alsa_chime, LocalAlsaOutputConfig, LocalAlsaOutputManager, LocalAlsaOutputMode,
    DEFAULT_LOCAL_ALSA_HW_DELAY_US,
};
use crate::ma_bridge::{
    normalized_ma_origin, pause_matching_ma_players, resume_ma_players, MaConfigSource,
    MusicAssistantClientConfig, MusicAssistantHandoffAdapter, RuntimeMusicAssistantState,
};
use crate::runtime::{
    spawn_session_pipeline, ActivePipelineHandle, LiveRendererSnapshot, LiveRuntimeControl,
    PipelineHealthState, PipelineHealthTracker, PipelineLaunchParams,
};
use crate::visualizer::{spawn_visualizer_publisher, VisualizerHandle};
use crate::sendspin::{EndpointEvent, SendspinDownstreamBridge, SendspinLiveHub};
use crate::sendspin_ws::{
    discover_lan_sendspin_speakers, probe_ws_speaker_chime, validate_ws_target_url,
    SendspinWsEndpointConfig, SendspinWsSessionManager, DEFAULT_WS_FIXED_HW_DELAY_US,
};
use crate::storage::{
    default_coord_for_role, default_room_master_volume, default_room_upmix_mode, default_speaker,
    infer_layout_from_speakers, AvrStorage, PersistedAvrState, PersistedMusicAssistantConfig,
    PersistedRoomRecord, PersistedSendspinKeys, DEFAULT_ROOM_ID,
};
use avr_protocol::auth::PairedClientRecord;
use avr_protocol::http::{
    BackendError, BoxFuture, ControlPlaneBackend, UploadedBundleFiles, UploadedSweepFiles,
};
use avr_protocol::ssrf::{validate_stream_url_syntax, SsrfPolicy};
use avr_protocol::{
    advertised_codecs, clock_boottime_us, validate_cec_step, validate_hdmi_output_mode,
    ArmSyncReferenceOkPayload, ArmSyncReferenceRequest, AvrStatusResponse, CalibrationApplyRequest, CalibrationApplyResponse,
    CalibrationBundleResponse, CalibrationCenterSnapOkPayload, CalibrationCenterSnapPayload,
    CalibrationChimeRequest, CalibrationLipSyncChirpOkPayload, CalibrationLipSyncChirpPayload,
    CalibrationRevertResponse, CalibrationSweepAbortResponse, CalibrationSweepStartRequest,
    CalibrationSweepStartResponse, CalibrationSweepUploadResponse, CreateRoomRequest,
    DeleteRoomResponse, DeleteSyncDelaysResponse, HelloOkPayload, HelloRequest,
    LearnedHardwareDelay, LocalOutputPairRequest,
    LocalOutputProbeChimeRequest, LocalOutputsDiscoverResponse, MusicAssistantSettingsRequest,
    MusicAssistantSettingsResponse, NoiseEndpointProvisionRequest, NoiseEndpointProvisionResponse,
    PairedSpeakerEndpointInfo, PlaybackAudioInterruptedPayload,
    PlaybackAudioRecoveredPayload, PlaybackLoadOkPayload, PlaybackLoadRequest,
    PlaybackPauseOkPayload, PlaybackPauseRequest, PlaybackReadyOkPayload, PlaybackReadyRequest,
    PlaybackResyncRequiredPayload, PlaybackStallRequest, PlaybackVideoTimingPayload,
    RedactedSecret, RoomControlsUpdateRequest, RoomFaultEvent, RoomProfileResponse,
    RoomProfileUpdatedPayload,
    RoomSetEqBypassOkPayload, RoomSetEqBypassRequest, RoomSetUpmixModeOkPayload,
    RoomSetUpmixModeRequest, RoomSetVolumeOkPayload, RoomSetVolumeRequest, RoomSpeakerConfig,
    RoomStateChangedPayload, RoomSummary, RoomsListResponse, SessionHeartbeatPayload,
    SessionReleasedPayload, SessionStartOkPayload, SessionStartRequest, SessionStopOkPayload,
    SessionStopRequest, SetSyncDelayOkPayload, SetSyncDelayRequest, SpeakerPairRequest,
    SpeakerPairResponse, SpeakerProbeChimeRequest, SpeakerUnpairResponse,
    SpeakersDiscoverResponse, SpeakersListResponse, SyncDelayBudget, SyncReferenceRequest,
    SyncReferenceResponse, UpdateRoomRequest,
    WsEnvelope, BUS_SAMPLE_RATE_HZ, DEFAULT_HEARTBEAT_TTL_MS, DEFAULT_MAX_SAFE_VOLUME,
    DEFAULT_PAUSE_IDLE_RELEASE_MS, DEFAULT_SENDSPIN_BUFFER_US, DEFAULT_VIDEO_TIMING_CADENCE_HZ,
    MAX_SPEAKER_SLOTS, PROTOCOL_VERSION,
};
use axum::http::StatusCode;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex, RwLock};
use tracing::{info, warn};

const MAX_RECENT_FAULTS: usize = 32;
const SERVER_IN_PLACE_RECOVERY_BUDGET_MS: u32 = 4_500;
const HARDWARE_STALL_THRESHOLD_US: i64 = 1_500_000;

fn is_non_retryable_release_reason(reason: &str) -> bool {
    matches!(
        reason,
        "taken_over"
            | "user_stopped"
            | "auth_revoked"
            | "hdmi_unplugged"
            | "codec_unsupported"
            | "fatal_decode_error"
            | "http_auth"
            | "http_not_found"
            | "ssrf_rejected"
    )
}

/// Tracks physical audio outputs (WS speaker `client_id`s, ALSA `device_id`s, Noise `client_id`s)
/// currently claimed by an active cinema session or calibration run across rooms.
#[derive(Default)]
pub struct ResourceClaimRegistry {
    owners: std::sync::Mutex<HashMap<String, String>>,
}

impl ResourceClaimRegistry {
    pub fn claim_for_room(&self, room_id: &str, keys: &[String]) -> Result<(), String> {
        let mut g = self.owners.lock().unwrap();
        for k in keys {
            if let Some(existing) = g.get(k) {
                if existing != room_id {
                    return Err(format!(
                        "Audio output '{}' is currently in use by room '{}'",
                        k, existing
                    ));
                }
            }
        }
        for k in keys {
            g.insert(k.clone(), room_id.to_string());
        }
        Ok(())
    }

    pub fn is_claimed_by_other(&self, key: &str, self_room: Option<&str>) -> Option<String> {
        let g = self.owners.lock().unwrap();
        g.get(key)
            .filter(|owner| self_room.is_none_or(|r| owner.as_str() != r))
            .cloned()
    }

    pub fn release_room(&self, room_id: &str) {
        let mut g = self.owners.lock().unwrap();
        g.retain(|_, owner| owner != room_id);
    }
}

pub struct SharedServerState {
    pub server_id: String,
    pub sendspin_port: u16,
    pub storage: AvrStorage,
    pub persisted_state: Mutex<PersistedAvrState>,
    pub pending_room_saves: std::sync::Mutex<HashMap<String, PersistedRoomRecord>>,
    pub save_notify: Arc<tokio::sync::Notify>,
    pub keys: Arc<RwLock<PersistedSendspinKeys>>,
    pub ssrf_policy: SsrfPolicy,
    pub claims: Arc<ResourceClaimRegistry>,
    pub noise_hub_map: Arc<std::sync::RwLock<HashMap<String, SendspinLiveHub>>>,
    pub music_assistant: Arc<RwLock<RuntimeMusicAssistantState>>,
    pub disable_eac3_joc: AtomicBool,
    pub default_cec_device: std::sync::RwLock<Option<PathBuf>>,
    pub disable_bitstream_edits: std::sync::RwLock<String>,
    pub client_bitstream_aware: std::sync::RwLock<HashMap<String, bool>>,
    pub total_room_count: std::sync::atomic::AtomicUsize,
    pub rt_handle: std::sync::RwLock<Option<tokio::runtime::Handle>>,
}

impl SharedServerState {
    fn drain_pending_room_saves(&self) -> HashMap<String, PersistedRoomRecord> {
        let mut guard = self.pending_room_saves.lock().unwrap();
        std::mem::take(&mut *guard)
    }

    fn apply_record_to_state(st: &mut PersistedAvrState, record: PersistedRoomRecord) {
        if let Some(slot) = st.rooms.iter_mut().find(|r| r.room_id == record.room_id) {
            *slot = record;
        } else {
            st.rooms.push(record);
        }
    }

    fn merge_pending_into_locked(&self, st: &mut PersistedAvrState) -> bool {
        let pending = self.drain_pending_room_saves();
        if pending.is_empty() {
            return false;
        }
        for (_, rec) in pending {
            // Only apply if the room still exists in persisted state (never resurrect deleted rooms).
            if let Some(slot) = st.rooms.iter_mut().find(|r| r.room_id == rec.room_id) {
                *slot = rec;
            }
        }
        true
    }

    /// Persists `record` immediately via the single serialized `avr_state.json` writer,
    /// coalescing any other queued debounced room snapshots in the same atomic rename.
    pub async fn persist_room_now(&self, record: PersistedRoomRecord) {
        let rid = record.room_id.clone();
        let mut st = self.persisted_state.lock().await;
        let _ = self.merge_pending_into_locked(&mut st);
        Self::apply_record_to_state(&mut st, record);
        if let Err(e) = self.storage.sync_legacy_mirror_and_save(&mut st) {
            warn!("Failed saving room '{}' state: {}", rid, e);
        }
    }

    /// Queues a room snapshot for coalesced `500 ms` persistence (used for rapid volume drags).
    pub fn enqueue_debounced_room_save(&self, record: PersistedRoomRecord) {
        {
            let mut guard = self.pending_room_saves.lock().unwrap();
            guard.insert(record.room_id.clone(), record);
        }
        self.save_notify.notify_one();
    }

    /// Flushes any queued debounced room snapshots to disk immediately (used by the 500 ms
    /// coalescing worker and the `SIGTERM`/`SIGINT` shutdown barrier).
    pub async fn flush_pending_room_saves(&self) {
        let mut st = self.persisted_state.lock().await;
        if self.merge_pending_into_locked(&mut st) {
            if let Err(e) = self.storage.sync_legacy_mirror_and_save(&mut st) {
                warn!("Failed flushing coalesced room state: {}", e);
            }
        }
    }
}

type TrackProbeKey = (String, Option<String>, i32);

struct ActiveCinemaSession {
    session_id: String,
    owner_client_id: String,
    barrier_seq: u64,
    state: String,
    source_codec: String,
    audio_stream_index: i32,
    stream_url: String,
    media_source_id: Option<String>,
    jellyfin_token: Option<RedactedSecret>,
    target_pts_us: i64,
    last_heartbeat: Instant,
    paused_since: Option<Instant>,
    fallback_broadcast_sent: bool,
    client_hdmi_bitstream_aware: bool,
    bitstream_codec: Option<String>,
    hdmi_route_reason: Option<String>,
    bitstream_failed_for_session: bool,
    cached_track_probe: Option<(TrackProbeKey, StreamProbeResult)>,
    force_fallback_flag: Arc<AtomicBool>,
    launched_decode_chain: Option<String>,
    fallback_from_chain: Option<String>,
    t_dac_0_avr_us: i64,
    pipeline_health: Option<Arc<PipelineHealthTracker>>,
    audio_interrupted_active: bool,
    audio_interrupted_since: Option<Instant>,
    audio_interrupted_stage: Option<String>,
    active_delay_budget: Option<SyncDelayBudget>,
    active_hw_delay_source: Option<String>,
    active_delay_key: Option<String>,
    active_eld_monitor_name: Option<String>,
    session_hw_delay_override: Option<(String, i64, String)>,
}

struct RoomInner {
    room_profile: RoomProfileResponse,
    ws_endpoints: Vec<SendspinWsEndpointConfig>,
    local_alsa_outputs: Vec<LocalAlsaOutputConfig>,
    noise_client_ids: Vec<String>,
    learned_hw_delays: BTreeMap<String, LearnedHardwareDelay>,
    dsp: TheaterDspEngine,
    sendspin: SendspinDownstreamBridge,
    ma_bridge: MusicAssistantHandoffAdapter,
    active_session: Option<ActiveCinemaSession>,
    active_pipeline: Option<ActivePipelineHandle>,
    active_calibration_playback: Option<(u64, CalibrationPlaybackHandle)>,
    calibration_playback_seq: u64,
    pipeline_epoch: u64,
    recent_faults: VecDeque<RoomFaultEvent>,
    active_eq_profile: RoomEqProfile,
    backup_eq_profile: Option<RoomEqProfile>,
    draft_eq_profile: Option<RoomEqProfile>,
    active_sweep: Option<ActiveSweepPlan>,
    tier2_draft: Option<CalibrationDraftState>,
    master_volume: f64,
    muted: bool,
    upmix_mode: String,
    hdmi_output_mode: HdmiOutputPolicy,
}

impl RoomInner {
    fn push_fault(
        &mut self,
        barrier_seq: u64,
        stage: impl Into<String>,
        code: impl Into<String>,
        retryable: bool,
        recovered: bool,
    ) {
        if self.recent_faults.len() >= MAX_RECENT_FAULTS {
            self.recent_faults.pop_front();
        }
        self.recent_faults.push_back(RoomFaultEvent {
            ts_us: clock_boottime_us(),
            barrier_seq,
            stage: stage.into(),
            code: code.into(),
            retryable,
            recovered,
        });
    }
}

pub struct RoomBackend {
    pub room_id: String,
    shared: Arc<SharedServerState>,
    pub live_hub: SendspinLiveHub,
    ws_manager: Arc<SendspinWsSessionManager>,
    local_alsa: Arc<LocalAlsaOutputManager>,
    live_control: Arc<LiveRuntimeControl>,
    live_renderer: Arc<LiveRendererSnapshot>,
    shared_drift: Arc<std::sync::Mutex<VideoDriftController>>,
    auto_sync_tap: Arc<AutoSyncReferenceTap>,
    visualizer_handle: Arc<VisualizerHandle>,
    visualizer_shutdown_tx: tokio::sync::watch::Sender<bool>,
    cec_bridge: std::sync::RwLock<HdmiCecVolumeBridge>,
    inner: Arc<Mutex<RoomInner>>,
    pub ws_tx: broadcast::Sender<WsEnvelope>,
}

fn sanitize_persisted_upmix_mode(raw: &str) -> String {
    match raw {
        "native" | "dts_height_upmix" | "all_channel_stereo" | "neural_height" => raw.to_string(),
        _ => default_room_upmix_mode(),
    }
}

impl RoomBackend {
    pub fn auto_sync_tap(&self) -> Arc<AutoSyncReferenceTap> {
        self.auto_sync_tap.clone()
    }

    pub fn shared_drift(&self) -> Arc<std::sync::Mutex<VideoDriftController>> {
        self.shared_drift.clone()
    }

    fn resolve_room_cec_path(
        shared: &SharedServerState,
        local_alsa_outputs: &[LocalAlsaOutputConfig],
    ) -> Option<PathBuf> {
        if let Some(p) = local_alsa_outputs
            .iter()
            .find_map(|o| o.cec_device.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        {
            return Some(PathBuf::from(p));
        }
        if shared
            .total_room_count
            .load(std::sync::atomic::Ordering::Relaxed)
            <= 1
        {
            return shared.default_cec_device.read().ok().and_then(|d| d.clone());
        }
        None
    }

    pub fn refresh_cec_bridge_with_outputs(&self, local_alsa_outputs: &[LocalAlsaOutputConfig]) {
        let target_path = Self::resolve_room_cec_path(&self.shared, local_alsa_outputs);
        let needs_reopen = self
            .cec_bridge
            .read()
            .map(|b| b.device_path() != target_path.as_deref())
            .unwrap_or(true);
        if needs_reopen {
            let new_bridge = HdmiCecVolumeBridge::open(target_path.as_deref());
            if let Ok(mut w) = self.cec_bridge.write() {
                *w = new_bridge;
            }
        }
    }

    pub fn cec_available(&self) -> bool {
        self.cec_bridge
            .read()
            .map(|b| b.cec_available())
            .unwrap_or(false)
    }

    fn effective_volume_control(&self, g: &RoomInner) -> VolumeControlMode {
        let live_mode = self.live_renderer.read().0;
        let is_bs = match live_mode {
            Some("hdmi_bitstream") => true,
            Some(_) => false,
            None => g
                .active_session
                .as_ref()
                .is_some_and(|s| s.bitstream_codec.is_some()),
        };
        if is_bs {
            if self.cec_available() {
                VolumeControlMode::Cec
            } else {
                VolumeControlMode::HardwareFixed
            }
        } else {
            VolumeControlMode::Software
        }
    }

    fn is_bitstream_active_locked(&self, g: &RoomInner) -> bool {
        let live_mode = self.live_renderer.read().0;
        match live_mode {
            Some("hdmi_bitstream") => true,
            Some(_) => false,
            None => g
                .active_session
                .as_ref()
                .is_some_and(|s| s.bitstream_codec.is_some()),
        }
    }

    async fn dispatch_cec_step(&self, step: &str) -> Result<(), BackendError> {
        if let Err(v) = validate_cec_step(step) {
            return Err(BackendError::new(
                StatusCode::BAD_REQUEST,
                v.code,
                v.message,
            ));
        }
        let mode = {
            let g = self.inner.lock().await;
            self.effective_volume_control(&g)
        };
        if mode != VolumeControlMode::Cec {
            return Err(BackendError::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!(
                    "cec_step is only valid when volume_control is 'cec' (currently '{}')",
                    mode.as_str()
                ),
            ));
        }
        let bridge = self
            .cec_bridge
            .read()
            .map(|b| b.clone())
            .map_err(|_| {
                BackendError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "CEC bridge lock poisoned",
                )
            })?;
        match bridge.send_step(step.trim()).await {
            Ok(CecStepOutcome::Sent) | Ok(CecStepOutcome::RateLimited) => Ok(()),
            Err(e) => Err(BackendError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "cec_unavailable",
                e,
            )),
        }
    }

    pub fn from_record(
        mut record: PersistedRoomRecord,
        shared: Arc<SharedServerState>,
        keys_snapshot: &PersistedSendspinKeys,
    ) -> Arc<Self> {
        let active_eq = shared.storage.load_room_active_eq_profile(&record.room_id);
        let backup_eq = shared.storage.load_room_backup_eq_profile(&record.room_id);
        // One-time load migration: if an existing active EQ profile carries a non-zero channel
        // trim while RoomSpeakerConfig.trim_db is still 0.0, mirror it into the authoritative
        // RoomSpeakerConfig.trim_db so playback trims remain unchanged after upgrading.
        for sp in &mut record.room_profile.speakers {
            if sp.trim_db.abs() < 1e-6 {
                if let Some(ch_eq) = active_eq.channels.get(&sp.role.to_ascii_uppercase()) {
                    if ch_eq.trim_db.is_finite() && ch_eq.trim_db.abs() > 1e-6 {
                        sp.trim_db = ch_eq.trim_db.clamp(-24.0, 12.0);
                    }
                }
            }
        }
        let master_volume = if record.master_volume.is_finite() {
            record.master_volume.clamp(0.0, DEFAULT_MAX_SAFE_VOLUME)
        } else {
            default_room_master_volume()
        };
        let muted = record.muted;
        let eq_bypass = record.eq_bypass;
        let upmix_mode = sanitize_persisted_upmix_mode(&record.upmix_mode);
        let hdmi_output_mode = HdmiOutputPolicy::from_str_name(&record.hdmi_output_mode);
        let parsed_upmix = UpmixMode::from_str_name(&upmix_mode);
        let crossovers = compute_logical_crossovers(&record.room_profile.speakers);

        let mut dsp = TheaterDspEngine::new(
            &record.room_profile,
            active_eq.clone(),
            DEFAULT_MAX_SAFE_VOLUME,
        );
        let (hydrated_vol, hydrated_muted) = dsp.set_volume(master_volume, muted);
        dsp.set_eq_bypass(eq_bypass);
        dsp.set_upmix_mode(parsed_upmix);

        let mut sendspin = SendspinDownstreamBridge::new(shared.sendspin_port);
        let names = Self::build_provisioned_names(
            keys_snapshot,
            &record.ws_endpoints,
            &record.local_alsa_outputs,
            &record.noise_client_ids,
        );
        sendspin.sync_from_room_profile(&record.room_profile.speakers, &names);
        let ma_bridge = MusicAssistantHandoffAdapter::new(record.room_profile.room_name.clone());
        let (ws_tx, _) = broadcast::channel::<WsEnvelope>(256);
        let shared_drift = Arc::new(std::sync::Mutex::new(VideoDriftController::default()));
        let (vis_tx, _) = tokio::sync::watch::channel::<Option<Arc<String>>>(None);
        let visualizer_handle = Arc::new(VisualizerHandle::new(vis_tx));
        let (visualizer_shutdown_tx, visualizer_shutdown_rx) =
            tokio::sync::watch::channel::<bool>(false);
        if tokio::runtime::Handle::try_current().is_ok() {
            spawn_visualizer_publisher(
                visualizer_handle.clone(),
                shared_drift.clone(),
                visualizer_shutdown_rx,
            );
        }
        let cec_path = Self::resolve_room_cec_path(&shared, &record.local_alsa_outputs);
        let cec_bridge = HdmiCecVolumeBridge::open(cec_path.as_deref());

        Arc::new(Self {
            room_id: record.room_id,
            shared,
            live_hub: SendspinLiveHub::new(),
            ws_manager: Arc::new(SendspinWsSessionManager::new()),
            local_alsa: Arc::new(LocalAlsaOutputManager::new()),
            live_control: Arc::new(LiveRuntimeControl::new_with_mode(
                hydrated_vol,
                hydrated_muted,
                eq_bypass,
                parsed_upmix,
                &crossovers,
            )),
            live_renderer: Arc::new(LiveRendererSnapshot::new()),
            shared_drift,
            auto_sync_tap: Arc::new(AutoSyncReferenceTap::new()),
            visualizer_handle,
            visualizer_shutdown_tx,
            cec_bridge: std::sync::RwLock::new(cec_bridge),
            inner: Arc::new(Mutex::new(RoomInner {
                room_profile: record.room_profile,
                ws_endpoints: record.ws_endpoints,
                local_alsa_outputs: record.local_alsa_outputs,
                noise_client_ids: record.noise_client_ids,
                learned_hw_delays: record.learned_hw_delays,
                dsp,
                sendspin,
                ma_bridge,
                active_session: None,
                active_pipeline: None,
                active_calibration_playback: None,
                calibration_playback_seq: 0,
                pipeline_epoch: 0,
                recent_faults: VecDeque::with_capacity(MAX_RECENT_FAULTS),
                active_eq_profile: active_eq,
                backup_eq_profile: backup_eq,
                draft_eq_profile: None,
                active_sweep: None,
                tier2_draft: None,
                master_volume: hydrated_vol,
                muted: hydrated_muted,
                upmix_mode,
                hdmi_output_mode,
            })),
            ws_tx,
        })
    }

    pub fn live_renderer_snapshot(&self) -> Arc<LiveRendererSnapshot> {
        self.live_renderer.clone()
    }

    pub fn visualizer_handle(&self) -> Arc<VisualizerHandle> {
        self.visualizer_handle.clone()
    }

    fn build_provisioned_names(
        keys: &PersistedSendspinKeys,
        ws_endpoints: &[SendspinWsEndpointConfig],
        local_alsa_outputs: &[LocalAlsaOutputConfig],
        noise_client_ids: &[String],
    ) -> HashMap<String, String> {
        let mut names = HashMap::new();
        for cid in noise_client_ids {
            if keys.endpoints.iter().any(|e| &e.client_id == cid) {
                names.insert(cid.clone(), cid.clone());
            }
        }
        for ep in ws_endpoints {
            names.insert(ep.client_id.clone(), ep.name.clone());
        }
        for loc in local_alsa_outputs {
            names.insert(loc.client_id.clone(), loc.name.clone());
        }
        names
    }

    fn collect_resource_keys(g: &RoomInner) -> Vec<String> {
        let mut keys = Vec::new();
        for ws in &g.ws_endpoints {
            keys.push(format!("ws:{}", ws.client_id));
        }
        for loc in &g.local_alsa_outputs {
            keys.push(format!("alsa:{}", loc.device_id));
        }
        for cid in &g.noise_client_ids {
            keys.push(format!("noise:{}", cid));
        }
        keys
    }

    fn build_paired_speaker_infos(
        g: &RoomInner,
        keys: &PersistedSendspinKeys,
    ) -> Vec<PairedSpeakerEndpointInfo> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        for ws in &g.ws_endpoints {
            seen.insert(ws.client_id.clone());
            let roles: Vec<String> = g
                .room_profile
                .speakers
                .iter()
                .filter(|s| s.client_id == ws.client_id)
                .map(|s| s.role.clone())
                .collect();
            let online = g
                .sendspin
                .endpoint(&ws.client_id)
                .map(|ep| ep.online)
                .unwrap_or(false);
            let hw_delay = g
                .room_profile
                .speakers
                .iter()
                .find(|s| s.client_id == ws.client_id)
                .map(|s| s.fixed_hw_delay_us)
                .unwrap_or(ws.fixed_hw_delay_us);
            out.push(PairedSpeakerEndpointInfo {
                client_id: ws.client_id.clone(),
                name: ws.name.clone(),
                ws_url: Some(ws.ws_url.clone()),
                transport_tier: "wifi_sendspin_ws".to_string(),
                roles: if roles.is_empty() { ws.roles.clone() } else { roles },
                fixed_hw_delay_us: hw_delay,
                online,
            });
        }

        for loc in &g.local_alsa_outputs {
            seen.insert(loc.client_id.clone());
            let roles: Vec<String> = g
                .room_profile
                .speakers
                .iter()
                .filter(|s| s.client_id == loc.client_id)
                .map(|s| s.role.clone())
                .collect();
            let online = g
                .sendspin
                .endpoint(&loc.client_id)
                .map(|ep| ep.online)
                .unwrap_or(false);
            out.push(PairedSpeakerEndpointInfo {
                client_id: loc.client_id.clone(),
                name: loc.name.clone(),
                ws_url: Some(format!("alsa://{}", loc.device_id)),
                transport_tier: "local_alsa_multich".to_string(),
                roles: if roles.is_empty() { loc.roles.clone() } else { roles },
                fixed_hw_delay_us: loc.fixed_hw_delay_us,
                online,
            });
        }

        for cid in &g.noise_client_ids {
            if !seen.insert(cid.clone()) {
                continue;
            }
            let Some(tcp) = keys.endpoints.iter().find(|e| &e.client_id == cid) else {
                continue;
            };
            let roles: Vec<String> = g
                .room_profile
                .speakers
                .iter()
                .filter(|s| s.client_id == tcp.client_id)
                .map(|s| s.role.clone())
                .collect();
            let online = g
                .sendspin
                .endpoint(&tcp.client_id)
                .map(|ep| ep.online)
                .unwrap_or(false);
            out.push(PairedSpeakerEndpointInfo {
                client_id: tcp.client_id.clone(),
                name: tcp.client_id.clone(),
                ws_url: None,
                transport_tier: tcp.transport_tier.clone(),
                roles: if roles.is_empty() { tcp.roles.clone() } else { roles },
                fixed_hw_delay_us: tcp.fixed_hw_delay_us,
                online,
            });
        }

        out.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
        out
    }

    async fn persist_room_record(&self, record: PersistedRoomRecord) {
        self.shared.persist_room_now(record).await;
    }

    fn snapshot_record(&self, g: &RoomInner) -> PersistedRoomRecord {
        PersistedRoomRecord {
            room_id: self.room_id.clone(),
            room_profile: g.room_profile.clone(),
            ws_endpoints: g.ws_endpoints.clone(),
            local_alsa_outputs: g.local_alsa_outputs.clone(),
            noise_client_ids: g.noise_client_ids.clone(),
            master_volume: g.master_volume,
            muted: g.muted,
            eq_bypass: g.dsp.eq_bypass(),
            upmix_mode: g.upmix_mode.clone(),
            hdmi_output_mode: g.hdmi_output_mode.as_str().to_string(),
            learned_hw_delays: g.learned_hw_delays.clone(),
        }
    }

    pub async fn summary(&self, is_default: bool) -> RoomSummary {
        let g = self.inner.lock().await;
        let mut output_kinds = Vec::new();
        if !g.ws_endpoints.is_empty() {
            output_kinds.push("sendspin_ws".to_string());
        }
        if !g.local_alsa_outputs.is_empty() {
            output_kinds.push("local_alsa".to_string());
        }
        if !g.noise_client_ids.is_empty() {
            output_kinds.push("noise_tcp".to_string());
        }
        RoomSummary {
            room_id: self.room_id.clone(),
            room_name: g.room_profile.room_name.clone(),
            layout: g.room_profile.layout.clone(),
            speaker_count: g.room_profile.speakers.len(),
            state: g
                .active_session
                .as_ref()
                .map(|s| s.state.clone())
                .unwrap_or_else(|| "idle".to_string()),
            active_session_id: g.active_session.as_ref().map(|s| s.session_id.clone()),
            is_default,
            output_kinds,
        }
    }

    pub async fn rename(&self, new_name: String) {
        let rec = {
            let mut g = self.inner.lock().await;
            g.room_profile.room_name = new_name.clone();
            g.room_profile.room_profile_version += 1;
            g.ma_bridge = MusicAssistantHandoffAdapter::new(new_name);
            self.snapshot_record(&g)
        };
        self.persist_room_record(rec).await;
    }

    pub async fn owns_noise_client(&self, client_id: &str) -> bool {
        let g = self.inner.lock().await;
        g.noise_client_ids.iter().any(|c| c == client_id)
    }

    pub async fn local_alsa_assignments(&self) -> Vec<(String, Vec<String>)> {
        let g = self.inner.lock().await;
        g.local_alsa_outputs
            .iter()
            .map(|l| (l.device_id.clone(), l.roles.clone()))
            .collect()
    }

    pub async fn record_external_heartbeat(&self, client_id: &str, skew_us: i64) {
        let mut g = self.inner.lock().await;
        g.sendspin
            .record_heartbeat(client_id, skew_us, Instant::now());
    }

    async fn connect_all_outputs(
        &self,
        ws_endpoints: &[SendspinWsEndpointConfig],
        local_alsa_outputs: &[LocalAlsaOutputConfig],
        room_name: &str,
    ) -> (Vec<String>, Vec<String>) {
        let inner_ws = self.inner.clone();
        let rt_ws = tokio::runtime::Handle::current();
        let connected_ws = if ws_endpoints.is_empty() {
            Vec::new()
        } else {
            self.ws_manager
                .connect_all(
                    ws_endpoints,
                    &self.shared.server_id,
                    room_name,
                    &self.shared.ssrf_policy,
                    &self.live_hub,
                    Arc::new(move |cid, skew_us, _underruns| {
                        let inner_ref = inner_ws.clone();
                        rt_ws.spawn(async move {
                            let mut g = inner_ref.lock().await;
                            g.sendspin.record_heartbeat(&cid, skew_us, Instant::now());
                        });
                    }),
                )
                .await
        };

        let inner_alsa = self.inner.clone();
        let rt_alsa = tokio::runtime::Handle::current();
        let connected_alsa = if local_alsa_outputs.is_empty() {
            Vec::new()
        } else {
            self.local_alsa
                .connect_all(
                    local_alsa_outputs,
                    &self.live_hub,
                    Arc::new(move |cid, skew_us, _underruns| {
                        let inner_ref = inner_alsa.clone();
                        rt_alsa.spawn(async move {
                            let mut g = inner_ref.lock().await;
                            g.sendspin.record_heartbeat(&cid, skew_us, Instant::now());
                        });
                    }),
                )
                .await
        };

        (connected_ws, connected_alsa)
    }

    async fn disconnect_all_outputs(&self) {
        self.ws_manager.disconnect_all().await;
        self.local_alsa.disconnect_all().await;
        self.shared.claims.release_room(&self.room_id);
    }

    async fn ensure_outputs_connected_for_calibration(&self) -> Result<bool, BackendError> {
        if self.live_hub.connected_peer_count() > 0 {
            return Ok(false);
        }
        let (ws_endpoints, local_outputs, room_name, resource_keys) = {
            let g = self.inner.lock().await;
            (
                g.ws_endpoints.clone(),
                g.local_alsa_outputs.clone(),
                g.room_profile.room_name.clone(),
                Self::collect_resource_keys(&g),
            )
        };
        if ws_endpoints.is_empty() && local_outputs.is_empty() {
            return Ok(false);
        }
        if let Err(msg) = self
            .shared
            .claims
            .claim_for_room(&self.room_id, &resource_keys)
        {
            return Err(BackendError::new(
                StatusCode::CONFLICT,
                "speaker_busy",
                msg,
            ));
        }

        let (connected_ws, connected_alsa) = self
            .connect_all_outputs(&ws_endpoints, &local_outputs, &room_name)
            .await;
        {
            let mut g = self.inner.lock().await;
            for cid in connected_ws.iter().chain(connected_alsa.iter()) {
                g.sendspin.mark_online(cid, true);
            }
        }
        if connected_ws.is_empty() && connected_alsa.is_empty() {
            self.disconnect_all_outputs().await;
            return Err(BackendError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "speaker_offline_critical",
                "Configured room outputs are offline or unavailable",
            ));
        }
        if !connected_ws.is_empty() {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(true)
    }

    async fn spawn_calibration_audio(
        &self,
        room_profile: RoomProfileResponse,
        signals: Vec<TimedRoleSignal>,
        timeline_start_us: i64,
        timeline_end_us: i64,
        clear_stream_first: bool,
        release_on_complete: bool,
    ) {
        let mut g = self.inner.lock().await;
        if let Some((_, prev)) = g.active_calibration_playback.take() {
            prev.cancel();
        }
        g.calibration_playback_seq = g.calibration_playback_seq.saturating_add(1);
        let my_seq = g.calibration_playback_seq;
        if clear_stream_first {
            g.sendspin.stream_clear_all();
            self.live_hub.broadcast_stream_clear();
        }
        let inner_ref = self.inner.clone();
        let ws_mgr = self.ws_manager.clone();
        let alsa_mgr = self.local_alsa.clone();
        let claims = self.shared.claims.clone();
        let rid = self.room_id.clone();

        let handle = spawn_calibration_timeline(
            room_profile,
            signals,
            timeline_start_us,
            timeline_end_us,
            self.live_hub.clone(),
            DEFAULT_SENDSPIN_BUFFER_US,
            move |completed_naturally| {
                tokio::spawn(async move {
                    let (should_disconnect, keep_warm_alsa) = {
                        let mut g = inner_ref.lock().await;
                        if g.calibration_playback_seq == my_seq {
                            g.active_calibration_playback = None;
                        }
                        let disc = completed_naturally
                            && release_on_complete
                            && g.calibration_playback_seq == my_seq
                            && g.active_session.is_none();
                        (disc, !g.local_alsa_outputs.is_empty())
                    };
                    if should_disconnect {
                        if keep_warm_alsa {
                            // Keep local HDMI/ALSA outputs warm with inaudible 1-LSB keep-alive
                            // for 12 seconds so consecutive speaker test chimes/sweeps play
                            // instantly without triggering a ~2 s soundbar HDMI re-mute.
                            tokio::time::sleep(Duration::from_secs(12)).await;
                            let still_idle = {
                                let g = inner_ref.lock().await;
                                g.calibration_playback_seq == my_seq
                                    && g.active_session.is_none()
                                    && g.active_sweep.is_none()
                            };
                            if !still_idle {
                                return;
                            }
                        }
                        ws_mgr.disconnect_all().await;
                        alsa_mgr.disconnect_all().await;
                        claims.release_room(&rid);
                    }
                });
            },
        );
        g.active_calibration_playback = Some((my_seq, handle));
    }

    fn broadcast(&self, msg_type: &str, session_id: Option<String>, payload: serde_json::Value) {
        let _ = self.ws_tx.send(WsEnvelope {
            v: PROTOCOL_VERSION,
            msg_type: msg_type.to_string(),
            id: None,
            session_id,
            ts_us: clock_boottime_us(),
            payload,
        });
    }

    pub async fn shutdown_gracefully(&self) {
        let released_sid = {
            let mut g = self.inner.lock().await;
            if let Some((_, cal)) = g.active_calibration_playback.take() {
                cal.cancel();
            }
            if let Some(p) = g.active_pipeline.take() {
                p.stop();
            }
            let sid = g.active_session.take().map(|mut s| {
                s.jellyfin_token = None;
                s.session_id
            });
            g.sendspin.stream_clear_all();
            self.live_hub.broadcast_stream_clear();
            self.live_renderer.reset();
            self.visualizer_handle.reset();
            self.visualizer_handle.close();
            let _ = self.visualizer_shutdown_tx.send(true);
            g.ma_bridge.on_cinema_session_stop();
            sid
        };
        self.disconnect_all_outputs().await;
        if let Some(sid) = released_sid {
            self.broadcast(
                "session.released",
                Some(sid),
                serde_json::to_value(SessionReleasedPayload {
                    reason: "server_shutdown".to_string(),
                    retryable: Some(true),
                })
                .unwrap_or_else(|_| json!({})),
            );
        }
    }

    pub async fn run_watchdog_tick(&self) {
        let now = Instant::now();
        let now_avr_us = clock_boottime_us();
        let mut released: Option<(String, String, bool)> = None;
        let endpoint_events: Vec<EndpointEvent>;
        let mut telemetry_to_send: Option<(String, avr_protocol::TelemetrySessionPayload)> = None;
        let mut fallback_to_send: Option<(String, avr_protocol::DecoderFallbackPayload)> = None;
        let mut interrupted_to_send: Option<(String, PlaybackAudioInterruptedPayload)> = None;
        let mut recovered_to_send: Option<(String, PlaybackAudioRecoveredPayload)> = None;

        // Snapshot local ALSA hardware progress before locking `RoomInner` so we never hold both locks.
        let alsa_handles = self.local_alsa.all_handles().await;
        let alsa_snapshots: Vec<crate::local_alsa::LocalAlsaHealthSnapshot> = alsa_handles
            .iter()
            .map(|h| h.health.snapshot())
            .collect();

        {
            let mut g = self.inner.lock().await;
            endpoint_events = g.sendspin.check_disconnects(now);
            for ev in &endpoint_events {
                match ev {
                    EndpointEvent::Degraded { role, .. } => g.dsp.mark_speaker_degraded(role, true),
                    EndpointEvent::Restored { role, .. } => g.dsp.mark_speaker_degraded(role, false),
                }
            }

            if let Some(ref s) = g.active_session {
                if now.saturating_duration_since(s.last_heartbeat)
                    > Duration::from_millis(DEFAULT_HEARTBEAT_TTL_MS)
                {
                    released = Some((s.session_id.clone(), "heartbeat_timeout".to_string(), true));
                } else if s.paused_since.is_some_and(|p| {
                    now.saturating_duration_since(p)
                        > Duration::from_millis(DEFAULT_PAUSE_IDLE_RELEASE_MS)
                }) {
                    released = Some((s.session_id.clone(), "pause_idle_timeout".to_string(), true));
                }
            }

            // Phase 1 pipeline/ALSA/drift/speaker health supervision while `state == "playing"`.
            if released.is_none() && g.active_session.is_some() {
                let critical_online = g.sendspin.critical_front_roles_online();
                let pipeline_finished = g
                    .active_pipeline
                    .as_ref()
                    .is_some_and(|p| p.is_finished());
                let drift_stale = self
                    .shared_drift
                    .lock()
                    .map(|d| d.is_emitted_stale(now_avr_us, HARDWARE_STALL_THRESHOLD_US))
                    .unwrap_or(false);

                let mut fault_to_record: Option<(u64, String, String, bool, bool)> = None;
                {
                    let s = g.active_session.as_mut().unwrap();
                    let is_playing = s.state == "playing";
                    let past_launch_grace =
                        is_playing && s.t_dac_0_avr_us > 0 && now_avr_us > s.t_dac_0_avr_us + HARDWARE_STALL_THRESHOLD_US;

                    let health_snap = s.pipeline_health.as_ref().map(|h| h.snapshot());

                    // Inspect local ALSA outputs for stalls/faults once past launch grace.
                    let alsa_fault = alsa_snapshots.iter().find_map(|st| {
                        if !st.pcm_healthy {
                            Some(("alsa".to_string(), "alsa_io".to_string(), true))
                        } else if past_launch_grace
                            && (st.last_hw_commit_us == 0
                                || now_avr_us.saturating_sub(st.last_hw_commit_us)
                                    > HARDWARE_STALL_THRESHOLD_US)
                        {
                            Some(("alsa".to_string(), "alsa_stalled".to_string(), true))
                        } else {
                            None
                        }
                    });

                    let mut detected_issue: Option<(String, String, bool, bool)> = None; // (stage, code, retryable, recovering)

                    if let Some(ref hs) = health_snap {
                        match &hs.state {
                            PipelineHealthState::Failed {
                                stage,
                                code,
                                retryable,
                            } => {
                                detected_issue =
                                    Some((stage.clone(), code.clone(), *retryable, false));
                            }
                            PipelineHealthState::Stalled { stage, code } => {
                                detected_issue = Some((stage.clone(), code.clone(), true, true));
                            }
                            PipelineHealthState::Recovering { stage, code } => {
                                // Only emit `playback.audio_interrupted` if headroom actually emptied or hardware stalled.
                                if past_launch_grace && (drift_stale || alsa_fault.is_some()) {
                                    detected_issue =
                                        Some((stage.clone(), code.clone(), true, true));
                                }
                            }
                            PipelineHealthState::CleanEof => {}
                            PipelineHealthState::Starting | PipelineHealthState::Streaming => {
                                if is_playing && pipeline_finished {
                                    let (st, cd, ret) = hs.last_fault.clone().unwrap_or_else(|| {
                                        ("ingest".to_string(), "http_reset".to_string(), true)
                                    });
                                    detected_issue = Some((st, cd, ret, false));
                                }
                            }
                        }
                    } else if is_playing && pipeline_finished {
                        detected_issue =
                            Some(("ingest".to_string(), "http_reset".to_string(), true, false));
                    }

                    if detected_issue.is_none() && is_playing && !critical_online {
                        detected_issue = Some((
                            "speaker".to_string(),
                            "critical_speaker_offline".to_string(),
                            true,
                            true,
                        ));
                    }

                    if detected_issue.is_none() {
                        if let Some((stage, code, retryable)) = alsa_fault {
                            detected_issue = Some((stage, code, retryable, true));
                        } else if past_launch_grace && drift_stale {
                            detected_issue = Some((
                                "alsa".to_string(),
                                "alsa_stalled".to_string(),
                                true,
                                true,
                            ));
                        }
                    }

                    if let Some((stage, code, retryable, recovering)) = detected_issue {
                        if !retryable {
                            let release_reason = if code == "decode_error" {
                                "fatal_decode_error".to_string()
                            } else {
                                code.clone()
                            };
                            fault_to_record =
                                Some((s.barrier_seq, stage.clone(), code.clone(), false, false));
                            released = Some((s.session_id.clone(), release_reason, false));
                        } else if !recovering {
                            fault_to_record =
                                Some((s.barrier_seq, stage.clone(), code.clone(), true, false));
                            released = Some((s.session_id.clone(), code.clone(), true));
                        } else if !s.audio_interrupted_active {
                            s.audio_interrupted_active = true;
                            s.audio_interrupted_since = Some(now);
                            s.audio_interrupted_stage = Some(stage.clone());
                            fault_to_record =
                                Some((s.barrier_seq, stage.clone(), code.clone(), true, false));
                            interrupted_to_send = Some((
                                s.session_id.clone(),
                                PlaybackAudioInterruptedPayload {
                                    barrier_seq: s.barrier_seq,
                                    stage,
                                    code,
                                    retryable: true,
                                    recovering: true,
                                    recovery_budget_ms: SERVER_IN_PLACE_RECOVERY_BUDGET_MS,
                                },
                            ));
                        } else if s.audio_interrupted_since.is_some_and(|since| {
                            now.saturating_duration_since(since)
                                > Duration::from_millis(SERVER_IN_PLACE_RECOVERY_BUDGET_MS as u64)
                        }) {
                            fault_to_record =
                                Some((s.barrier_seq, stage.clone(), code.clone(), true, false));
                            released = Some((s.session_id.clone(), code, true));
                        }
                    } else if s.audio_interrupted_active {
                        let elapsed_ms = s
                            .audio_interrupted_since
                            .map(|t| now.saturating_duration_since(t).as_millis() as u32)
                            .unwrap_or(0);
                        let stage = s
                            .audio_interrupted_stage
                            .take()
                            .unwrap_or_else(|| "ingest".to_string());
                        s.audio_interrupted_active = false;
                        s.audio_interrupted_since = None;
                        fault_to_record = Some((
                            s.barrier_seq,
                            stage.clone(),
                            "recovered".to_string(),
                            true,
                            true,
                        ));
                        recovered_to_send = Some((
                            s.session_id.clone(),
                            PlaybackAudioRecoveredPayload {
                                barrier_seq: s.barrier_seq,
                                stage,
                                elapsed_ms,
                            },
                        ));
                    }
                }
                if let Some((bseq, stage, code, retryable, recovered)) = fault_to_record {
                    g.push_fault(bseq, stage, code, retryable, recovered);
                }
            }

            if let Some((ref sid, ref reason, retryable)) = released {
                warn!(
                    "Watchdog releasing room={} session_id={} reason={} retryable={}",
                    self.room_id, sid, reason, retryable
                );
                if let Some(p) = g.active_pipeline.take() {
                    p.stop();
                }
                if let Some(mut s) = g.active_session.take() {
                    s.jellyfin_token = None;
                }
                g.sendspin.stream_clear_all();
                self.live_hub.broadcast_stream_clear();
                self.live_renderer.reset();
                self.visualizer_handle.reset();
                g.ma_bridge.on_cinema_session_stop();
            } else if g.active_session.is_some() {
                let layout = g.room_profile.layout.clone();
                let dsp_delay_raw = g.dsp.dsp_group_delay_us();
                let master_volume = g.master_volume;
                let muted = g.muted;
                let eq_bypass = g.dsp.eq_bypass();
                let upmix_mode = g.upmix_mode.clone();
                let ma_zone_state = g.ma_bridge.state.as_str().to_string();
                let speakers = g.sendspin.speaker_telemetry();
                let cec_avail = self.cec_available();
                let s = g.active_session.as_mut().unwrap();
                let is_truehd = s.source_codec.eq_ignore_ascii_case("truehd");
                let is_eac3_joc = s.source_codec.eq_ignore_ascii_case("eac3-joc")
                    && !self
                        .shared
                        .disable_eac3_joc
                        .load(std::sync::atomic::Ordering::Relaxed);
                let (live_mode, active_oamd_objects, fallback_active, fallback_reason) =
                    self.live_renderer.read();
                let renderer_mode = live_mode
                    .unwrap_or_else(|| {
                        if s.bitstream_codec.is_some() {
                            "hdmi_bitstream"
                        } else if is_truehd {
                            "truehd_vbap"
                        } else if is_eac3_joc {
                            "eac3_joc"
                        } else {
                            "bed"
                        }
                    })
                    .to_string();
                let is_bitstream_now = renderer_mode == "hdmi_bitstream";
                let chain_renderer = match renderer_mode.as_str() {
                    "hdmi_bitstream" => "iec61937-spdif",
                    "truehd_vbap" => "truehd+vbap",
                    "eac3_joc" => "eac3_joc+vbap",
                    _ => "ffmpeg-bed",
                };
                let to_chain = if is_bitstream_now {
                    s.launched_decode_chain.clone().unwrap_or_else(|| {
                        format!(
                            "{} -> iec61937-spdif -> alsa-hdmi",
                            s.bitstream_codec.as_deref().unwrap_or(&s.source_codec)
                        )
                    })
                } else {
                    format!("{} -> {}({}) -> rust-dsp -> sendspin", s.source_codec, chain_renderer, layout)
                };
                if fallback_active && !s.fallback_broadcast_sent {
                    s.fallback_broadcast_sent = true;
                    if s.bitstream_codec.is_some() && !is_bitstream_now {
                        // Only latch session-wide bitstream downgrade on deterministic ALSA/format rejection.
                        if matches!(
                            fallback_reason,
                            Some("alsa_bitstream_open_failed")
                                | Some("bitstream_packetize_error")
                                | Some("room_muted_requires_lpcm")
                        ) {
                            s.bitstream_failed_for_session = true;
                        }
                        s.bitstream_codec = None;
                        if let Some(reason) = fallback_reason {
                            s.hdmi_route_reason = Some(reason.to_string());
                        }
                    }
                    let from_renderer = if is_truehd {
                        "truehd+vbap"
                    } else {
                        "eac3_joc+vbap"
                    };
                    let from_chain = s.fallback_from_chain.clone().unwrap_or_else(|| {
                        format!("{} -> {}({}) -> rust-dsp -> sendspin", s.source_codec, from_renderer, layout)
                    });
                    fallback_to_send = Some((
                        s.session_id.clone(),
                        avr_protocol::DecoderFallbackPayload {
                            from_chain,
                            to_chain: to_chain.clone(),
                            codec_active: s.source_codec.clone(),
                            renderer_mode: renderer_mode.clone(),
                            reason: fallback_reason
                                .unwrap_or("decoder_fallback")
                                .to_string(),
                        },
                    ));
                }
                let bitstream_codec = if is_bitstream_now {
                    s.bitstream_codec.clone()
                } else {
                    None
                };
                let volume_control = if is_bitstream_now {
                    if cec_avail {
                        VolumeControlMode::Cec
                    } else {
                        VolumeControlMode::HardwareFixed
                    }
                } else {
                    VolumeControlMode::Software
                }
                .as_str()
                .to_string();
                let dsp_group_delay_us = if is_bitstream_now { 0 } else { dsp_delay_raw };
                let hdmi_route_reason = s.hdmi_route_reason.clone();
                let (drift_us, ppm) = self
                    .shared_drift
                    .lock()
                    .map(|d| (d.last_drift_us(), d.current_ppm()))
                    .unwrap_or((0, 0.0));
                let health_snap = s.pipeline_health.as_ref().map(|h| h.snapshot());
                let mut counters = health_snap
                    .as_ref()
                    .map(|h| h.counters.clone())
                    .unwrap_or_default();
                for st in &alsa_snapshots {
                    counters.alsa_xruns = counters.alsa_xruns.saturating_add(st.xrun_count as u64);
                    counters.alsa_reopens =
                        counters.alsa_reopens.saturating_add(st.reopen_count as u64);
                }
                let (last_fault_stage, last_fault_code) = health_snap
                    .as_ref()
                    .and_then(|h| h.last_fault.as_ref())
                    .map(|(st, cd, _)| (Some(st.clone()), Some(cd.clone())))
                    .unwrap_or((None, None));
                let pipeline_health = health_snap.as_ref().map(|h| h.state_label.to_string());

                telemetry_to_send = Some((
                    s.session_id.clone(),
                    avr_protocol::TelemetrySessionPayload {
                        state: s.state.clone(),
                        codec_active: s.source_codec.clone(),
                        renderer_mode,
                        active_decode_chain: to_chain,
                        active_oamd_objects,
                        fallback_active,
                        fallback_reason: fallback_reason.map(str::to_string),
                        bitstream_codec,
                        volume_control,
                        hdmi_route_reason,
                        drift_us,
                        resampler_ppm: ppm,
                        dsp_group_delay_us,
                        master_volume,
                        muted,
                        eq_bypass,
                        upmix_mode,
                        ma_zone_state,
                        speakers,
                        pipeline_health,
                        last_fault_stage,
                        last_fault_code,
                        recovery_counters: Some(counters),
                        delay_budget_us: s.active_delay_budget.clone(),
                        hw_delay_source: s.active_hw_delay_source.clone(),
                        delay_key: s.active_delay_key.clone(),
                    },
                ));
            }
        }

        if released.is_some() {
            self.disconnect_all_outputs().await;
        }

        for ev in endpoint_events {
            match ev {
                EndpointEvent::Degraded {
                    role,
                    client_id,
                    reason,
                } => {
                    let targets: Vec<String> = spatialfin_neighbor_names(&role);
                    self.broadcast(
                        "speaker.degraded",
                        None,
                        serde_json::to_value(avr_protocol::SpeakerDegradedPayload {
                            role,
                            client_id,
                            rerouted_to_roles: targets,
                            reason,
                        })
                        .unwrap_or_else(|_| json!({})),
                    );
                }
                EndpointEvent::Restored { role, client_id } => {
                    self.broadcast(
                        "speaker.restored",
                        None,
                        serde_json::to_value(avr_protocol::SpeakerRestoredPayload {
                            role,
                            client_id,
                        })
                        .unwrap_or_else(|_| json!({})),
                    );
                }
            }
        }

        if let Some((sid, fb_payload)) = fallback_to_send {
            self.broadcast(
                "decoder.fallback",
                Some(sid),
                serde_json::to_value(fb_payload).unwrap_or_else(|_| json!({})),
            );
        }

        if let Some((sid, intr)) = interrupted_to_send {
            self.broadcast(
                "playback.audio_interrupted",
                Some(sid),
                serde_json::to_value(intr).unwrap_or_else(|_| json!({})),
            );
        }

        if let Some((sid, rec)) = recovered_to_send {
            self.broadcast(
                "playback.audio_recovered",
                Some(sid),
                serde_json::to_value(rec).unwrap_or_else(|_| json!({})),
            );
        }

        if let Some((sid, reason, retryable)) = released {
            let effective_retryable = retryable && !is_non_retryable_release_reason(&reason);
            self.broadcast(
                "session.released",
                Some(sid),
                serde_json::to_value(SessionReleasedPayload {
                    reason,
                    retryable: Some(effective_retryable),
                })
                .unwrap_or_else(|_| json!({})),
            );
        } else if let Some((sid, payload)) = telemetry_to_send {
            self.broadcast(
                "telemetry.session",
                Some(sid),
                serde_json::to_value(payload).unwrap_or_else(|_| json!({})),
            );
        }
    }
}

fn spatialfin_neighbor_names(role: &str) -> Vec<String> {
    crate::dsp::static_neighbor_targets(role)
        .iter()
        .filter_map(|&idx| crate::spatial::LOGICAL_ROLE_NAMES.get(idx).map(|s| (*s).to_string()))
        .collect()
}

fn update_room_profile_for_endpoint(
    room_profile: &mut RoomProfileResponse,
    client_id: &str,
    roles: &[String],
    transport_tier: &str,
    fixed_hw_delay_us: i64,
    coord_override: Option<[f64; 3]>,
) {
    let prior_entries: Vec<RoomSpeakerConfig> = room_profile
        .speakers
        .iter()
        .filter(|sp| sp.client_id == client_id)
        .cloned()
        .collect();
    room_profile.speakers.retain(|sp| sp.client_id != client_id);

    for (idx, role) in roles.iter().enumerate() {
        let norm_role = role.trim().to_ascii_uppercase();
        let prior = prior_entries
            .iter()
            .find(|p| p.role.eq_ignore_ascii_case(&norm_role))
            .or_else(|| prior_entries.get(idx));
        let coord = coord_override.unwrap_or_else(|| {
            prior
                .and_then(|p| {
                    if p.coord_m.len() == 3 {
                        Some([p.coord_m[0], p.coord_m[1], p.coord_m[2]])
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| default_coord_for_role(&norm_role))
        });
        let mut sp = default_speaker(&norm_role, client_id, idx as u32, transport_tier, coord);
        sp.fixed_hw_delay_us = fixed_hw_delay_us;
        if let Some(p) = prior {
            sp.room_geom_delay_us = p.room_geom_delay_us;
            sp.trim_db = p.trim_db;
            sp.polarity_invert = p.polarity_invert;
            sp.crossover_hz = p.crossover_hz;
            sp.crossover_slope_db_oct = p.crossover_slope_db_oct;
        }
        room_profile.speakers.push(sp);
    }

    room_profile.layout = infer_layout_from_speakers(&room_profile.speakers);
    let has_front_stereo = room_profile
        .speakers
        .iter()
        .any(|s| s.role.eq_ignore_ascii_case("FL") || s.role.eq_ignore_ascii_case("STEREO_L"))
        && room_profile
            .speakers
            .iter()
            .any(|s| s.role.eq_ignore_ascii_case("FR") || s.role.eq_ignore_ascii_case("STEREO_R"));
    if !has_front_stereo {
        room_profile.lcr_screen_plane = None;
    }
    room_profile.room_profile_version += 1;
}

impl ControlPlaneBackend for RoomBackend {
    fn info(&self) -> BoxFuture<'_, HelloOkPayload> {
        Box::pin(async move {
            let g = self.inner.lock().await;
            let eac3_joc_enabled = !self
                .shared
                .disable_eac3_joc
                .load(std::sync::atomic::Ordering::Relaxed);
            let mut caps = BTreeMap::new();
            caps.insert("truehd_atmos_vbap".to_string(), json!(true));
            caps.insert("eac3_joc".to_string(), json!(eac3_joc_enabled));
            caps.insert("dts_height_upmix".to_string(), json!(true));
            caps.insert("tier1_camilladsp_import".to_string(), json!(true));
            caps.insert("tier2_umik1_solver".to_string(), json!(true));
            caps.insert("level_match_bandlimited".to_string(), json!(true));
            caps.insert("multi_room".to_string(), json!(true));
            caps.insert(
                "local_alsa_output".to_string(),
                json!(cfg!(feature = "alsa-native")),
            );
            caps.insert(
                "hdmi_bitstream".to_string(),
                json!(cfg!(feature = "alsa-native") && cfg!(feature = "ffmpeg-native")),
            );
            caps.insert("hdmi_cec".to_string(), json!(self.cec_available()));
            caps.insert("pipeline_health_events".to_string(), json!(true));
            caps.insert("per_codec_delays".to_string(), json!(true));
            caps.insert("live_auto_sync".to_string(), json!(true));
            HelloOkPayload {
                protocol_version: PROTOCOL_VERSION,
                server_id: self.shared.server_id.clone(),
                server_name: g.room_profile.room_name.clone(),
                software_version: env!("CARGO_PKG_VERSION").to_string(),
                layout: g.room_profile.layout.clone(),
                bus_sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                sendspin_buffer_us: DEFAULT_SENDSPIN_BUFFER_US,
                max_safe_volume: DEFAULT_MAX_SAFE_VOLUME,
                heartbeat_ttl_ms: DEFAULT_HEARTBEAT_TTL_MS,
                pause_idle_release_ms: DEFAULT_PAUSE_IDLE_RELEASE_MS,
                video_timing_cadence_hz: DEFAULT_VIDEO_TIMING_CADENCE_HZ,
                supported_audio_codecs: advertised_codecs(eac3_joc_enabled),
                capabilities: caps,
            }
        })
    }

    fn on_hello(&self, req: HelloRequest) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Ok(mut w) = self.shared.client_bitstream_aware.write() {
                w.insert(req.client_id, req.hdmi_bitstream_aware);
            }
        })
    }

    fn status(&self) -> BoxFuture<'_, AvrStatusResponse> {
        Box::pin(async move {
            let alsa_handles = self.local_alsa.all_handles().await;
            let alsa_snapshots: Vec<crate::local_alsa::LocalAlsaHealthSnapshot> = alsa_handles
                .iter()
                .map(|h| h.health.snapshot())
                .collect();
            let g = self.inner.lock().await;
            let hdmi_output_mode = g.hdmi_output_mode.as_str().to_string();
            let raw_delay = g.dsp.dsp_group_delay_us();
            let volume_control = if g.active_session.is_some() {
                self.effective_volume_control(&g)
            } else {
                VolumeControlMode::Software
            }
            .as_str()
            .to_string();
            let (
                session_id,
                state,
                codec_active,
                renderer_mode,
                decode_chain,
                active_oamd_objects,
                fallback_active,
                fallback_reason,
                bitstream_codec,
                hdmi_route_reason,
                dsp_group_delay_us,
                pipeline_health,
                recovery_counters,
            ) = if let Some(ref s) = g.active_session {
                let is_truehd = s.source_codec.eq_ignore_ascii_case("truehd");
                let is_eac3_joc = s.source_codec.eq_ignore_ascii_case("eac3-joc")
                    && !self
                        .shared
                        .disable_eac3_joc
                        .load(std::sync::atomic::Ordering::Relaxed);
                let (live_mode, oamd_objects, fb_active, fb_reason) = self.live_renderer.read();
                let mode_str = live_mode
                    .unwrap_or(if s.bitstream_codec.is_some() {
                        "hdmi_bitstream"
                    } else if is_truehd {
                        "truehd_vbap"
                    } else if is_eac3_joc {
                        "eac3_joc"
                    } else {
                        "bed"
                    })
                    .to_string();
                let is_bs_now = mode_str == "hdmi_bitstream";
                let chain_str = if is_bs_now {
                    s.launched_decode_chain.clone().unwrap_or_else(|| {
                        format!(
                            "{} -> iec61937-spdif -> alsa-hdmi",
                            s.bitstream_codec.as_deref().unwrap_or(&s.source_codec)
                        )
                    })
                } else {
                    let chain_renderer = match mode_str.as_str() {
                        "truehd_vbap" => "truehd+vbap",
                        "eac3_joc" => "eac3_joc+vbap",
                        _ => "ffmpeg-bed",
                    };
                    format!(
                        "{} -> {}({}) -> rust-dsp -> sendspin",
                        s.source_codec, chain_renderer, g.room_profile.layout
                    )
                };
                let health_snap = s.pipeline_health.as_ref().map(|h| h.snapshot());
                let mut counters = health_snap
                    .as_ref()
                    .map(|h| h.counters.clone())
                    .unwrap_or_default();
                for st in &alsa_snapshots {
                    counters.alsa_xruns = counters.alsa_xruns.saturating_add(st.xrun_count as u64);
                    counters.alsa_reopens =
                        counters.alsa_reopens.saturating_add(st.reopen_count as u64);
                }
                (
                    Some(s.session_id.clone()),
                    s.state.clone(),
                    Some(s.source_codec.clone()),
                    Some(mode_str),
                    Some(chain_str),
                    oamd_objects,
                    Some(fb_active),
                    fb_reason.map(str::to_string),
                    if is_bs_now { s.bitstream_codec.clone() } else { None },
                    s.hdmi_route_reason.clone(),
                    if is_bs_now { 0 } else { raw_delay },
                    health_snap.map(|h| h.state_label.to_string()),
                    Some(counters),
                )
            } else {
                (
                    None,
                    "idle".to_string(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    raw_delay,
                    None,
                    None,
                )
            };
            let (drift_us, ppm) = self
                .shared_drift
                .lock()
                .map(|d| (d.last_drift_us(), d.current_ppm()))
                .unwrap_or((0, 0.0));
            AvrStatusResponse {
                session_id,
                state,
                codec_active,
                renderer_mode,
                active_decode_chain: decode_chain,
                active_oamd_objects,
                fallback_active,
                fallback_reason,
                hdmi_output_mode,
                bitstream_codec,
                volume_control,
                hdmi_route_reason,
                drift_us,
                resampler_ppm: ppm,
                dsp_group_delay_us,
                master_volume: g.master_volume,
                muted: g.muted,
                eq_bypass: g.dsp.eq_bypass(),
                upmix_mode: g.upmix_mode.clone(),
                ma_zone_state: g.ma_bridge.state.as_str().to_string(),
                speakers: g.sendspin.speaker_telemetry(),
                connected_endpoints: g.sendspin.connected_endpoints(),
                pipeline_health,
                recovery_counters,
                recent_faults: g.recent_faults.iter().cloned().collect(),
                delay_budget_us: g.active_session.as_ref().and_then(|s| s.active_delay_budget.clone()),
                hw_delay_source: g.active_session.as_ref().and_then(|s| s.active_hw_delay_source.clone()),
                delay_key: g.active_session.as_ref().and_then(|s| s.active_delay_key.clone()),
                learned_hw_delays: g.learned_hw_delays.clone(),
                storage_degraded: if self.shared.storage.is_storage_degraded() {
                    Some(true)
                } else {
                    None
                },
            }
        })
    }

    fn get_room_profile(&self) -> BoxFuture<'_, (RoomProfileResponse, String)> {
        Box::pin(async move {
            let g = self.inner.lock().await;
            let etag = format!("\"v{}\"", g.room_profile.room_profile_version);
            (g.room_profile.clone(), etag)
        })
    }

    fn put_room_profile(
        &self,
        if_match: Option<String>,
        mut profile: RoomProfileResponse,
    ) -> BoxFuture<'_, Result<(RoomProfileResponse, String), BackendError>> {
        Box::pin(async move {
            if profile.speakers.len() > MAX_SPEAKER_SLOTS {
                return Err(BackendError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("Maximum {} speaker slots supported", MAX_SPEAKER_SLOTS),
                ));
            }
            let keys_snapshot = self.shared.keys.read().await.clone();
            let (updated, etag, record) = {
                let mut g = self.inner.lock().await;
                let expected_etag = format!("\"v{}\"", g.room_profile.room_profile_version);
                if let Some(ref im) = if_match {
                    if im.trim() != expected_etag && im.trim() != "*" {
                        return Err(BackendError::new(
                            StatusCode::PRECONDITION_FAILED,
                            "version_conflict",
                            format!("If-Match {} did not match current {}", im, expected_etag),
                        ));
                    }
                }
                profile.room_profile_version = g.room_profile.room_profile_version + 1;
                g.room_profile = profile.clone();
                for ws in &mut g.ws_endpoints {
                    let matching: Vec<_> = profile
                        .speakers
                        .iter()
                        .filter(|s| s.client_id == ws.client_id)
                        .collect();
                    if !matching.is_empty() {
                        ws.roles = matching.iter().map(|s| s.role.clone()).collect();
                        ws.fixed_hw_delay_us = matching[0].fixed_hw_delay_us;
                    }
                }
                for loc in &mut g.local_alsa_outputs {
                    let matching: Vec<_> = profile
                        .speakers
                        .iter()
                        .filter(|s| s.client_id == loc.client_id)
                        .collect();
                    if !matching.is_empty() {
                        loc.roles = matching.iter().map(|s| s.role.clone()).collect();
                        loc.fixed_hw_delay_us = matching[0].fixed_hw_delay_us;
                    }
                }
                let names = Self::build_provisioned_names(
                    &keys_snapshot,
                    &g.ws_endpoints,
                    &g.local_alsa_outputs,
                    &g.noise_client_ids,
                );
                g.sendspin
                    .sync_from_room_profile(&profile.speakers, &names);
                let eq_clone = g.active_eq_profile.clone();
                g.dsp.swap_eq_profile(&profile, eq_clone);
                self.live_control
                    .set_crossovers_from_speakers(&profile.speakers);
                let new_etag = format!("\"v{}\"", profile.room_profile_version);
                let rec = self.snapshot_record(&g);
                (profile, new_etag, rec)
            };
            self.persist_room_record(record).await;
            self.broadcast(
                "room.profile_updated",
                None,
                serde_json::to_value(RoomProfileUpdatedPayload {
                    room_profile_version: updated.room_profile_version,
                    layout: updated.layout.clone(),
                })
                .unwrap_or_else(|_| json!({})),
            );
            Ok((updated, etag))
        })
    }

    fn on_clients_changed(&self, clients: Vec<PairedClientRecord>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut st = self.shared.persisted_state.lock().await;
            let _ = self.shared.merge_pending_into_locked(&mut st);
            st.clients = clients;
            let _ = self.shared.storage.sync_legacy_mirror_and_save(&mut st);
        })
    }

    fn is_cinema_session_active(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.inner.lock().await.active_session.is_some() })
    }

    fn session_start(
        &self,
        client_id: String,
        session_id: String,
        req: SessionStartRequest,
    ) -> BoxFuture<'_, Result<SessionStartOkPayload, BackendError>> {
        Box::pin(async move {
            let (ws_endpoints, local_outputs, room_name, resource_keys, is_fast_recovery, displaced_session_id) = {
                let mut g = self.inner.lock().await;
                if g.active_sweep.is_some() {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "calibration_in_progress",
                        "Calibration sweep is currently in progress",
                    ));
                }
                let mut is_fast_rec = false;
                let mut displaced_sid: Option<String> = None;
                if let Some(ref existing) = g.active_session {
                    if existing.session_id == session_id {
                        is_fast_rec = true;
                    } else if !req.force_takeover {
                        return Err(BackendError::new(
                            StatusCode::CONFLICT,
                            "session_busy",
                            format!("Room is active with session {}", existing.session_id),
                        ));
                    } else {
                        displaced_sid = Some(existing.session_id.clone());
                    }
                }
                if let Some((_, cal)) = g.active_calibration_playback.take() {
                    cal.cancel();
                }
                (
                    g.ws_endpoints.clone(),
                    g.local_alsa_outputs.clone(),
                    g.room_profile.room_name.clone(),
                    Self::collect_resource_keys(&g),
                    is_fast_rec,
                    displaced_sid,
                )
            };

            if let Some(old_sid) = displaced_session_id {
                self.broadcast(
                    "session.released",
                    Some(old_sid),
                    serde_json::to_value(SessionReleasedPayload {
                        reason: "taken_over".to_string(),
                        retryable: Some(false),
                    })
                    .unwrap_or_else(|_| json!({})),
                );
            }

            if let Err(msg) = self
                .shared
                .claims
                .claim_for_room(&self.room_id, &resource_keys)
            {
                return Err(BackendError::new(
                    StatusCode::CONFLICT,
                    "speaker_busy",
                    msg,
                ));
            }

            // Skip Music Assistant handoff and healthy ALSA teardown during fast in-session recovery.
            let reuse_healthy_outputs = is_fast_recovery
                && ws_endpoints.is_empty()
                && !local_outputs.is_empty()
                && self.local_alsa.all_healthy_for_outputs(&local_outputs).await;

            // Best-effort Music Assistant handoff: pause any active MA players matching this
            // room's speakers before connecting WS outputs so Sendspin slots are yielded cleanly.
            let paused_ma_ids = if is_fast_recovery {
                Vec::new()
            } else {
                let ma_cfg_opt = self.shared.music_assistant.read().await.config.clone();
                if let Some(ref ma_cfg) = ma_cfg_opt {
                    let mut hints: Vec<String> = vec![room_name.clone()];
                    for ws in &ws_endpoints {
                        hints.push(ws.client_id.clone());
                        hints.push(ws.name.clone());
                    }
                    for loc in &local_outputs {
                        hints.push(loc.client_id.clone());
                        hints.push(loc.name.clone());
                    }
                    match pause_matching_ma_players(ma_cfg, &self.shared.ssrf_policy, &hints).await {
                        Ok(ids) => ids,
                        Err(e) => {
                            warn!("Music Assistant pause handoff failed (non-fatal): {}", e);
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                }
            };

            let (connected_ws, connected_alsa) = if reuse_healthy_outputs {
                (
                    Vec::new(),
                    local_outputs.iter().map(|o| o.client_id.clone()).collect(),
                )
            } else {
                self.connect_all_outputs(&ws_endpoints, &local_outputs, &room_name)
                    .await
            };

            let (barrier_seq, ma_state, codec_str) = {
                let mut g = self.inner.lock().await;
                for cid in connected_ws.iter().chain(connected_alsa.iter()) {
                    g.sendspin.mark_online(cid, true);
                }
                if !g.sendspin.critical_front_roles_online() {
                    drop(g);
                    self.disconnect_all_outputs().await;
                    return Err(BackendError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "speaker_offline_critical",
                        "Critical front-stage speakers (FL/FC/FR/MONO) are offline",
                    ));
                }
                if let Some(prev) = g.active_pipeline.take() {
                    prev.stop();
                }
                let next_barrier = g
                    .active_session
                    .as_ref()
                    .map(|s| s.barrier_seq + 1)
                    .unwrap_or(1);
                let codec_str = req
                    .source_codec
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "eac3".to_string());
                let client_hdmi_bitstream_aware = self
                    .shared
                    .client_bitstream_aware
                    .read()
                    .ok()
                    .and_then(|m| m.get(&client_id).copied())
                    .unwrap_or(false);
                g.active_session = Some(ActiveCinemaSession {
                    session_id: session_id.clone(),
                    owner_client_id: client_id,
                    barrier_seq: next_barrier,
                    state: "priming".to_string(),
                    source_codec: codec_str.clone(),
                    audio_stream_index: req.audio_stream_index,
                    stream_url: req.stream_url.clone(),
                    media_source_id: req.media_source_id,
                    jellyfin_token: req.jellyfin_token,
                    target_pts_us: req.target_pts_us,
                    last_heartbeat: Instant::now(),
                    paused_since: None,
                    fallback_broadcast_sent: false,
                    client_hdmi_bitstream_aware,
                    bitstream_codec: None,
                    hdmi_route_reason: None,
                    bitstream_failed_for_session: false,
                    cached_track_probe: None,
                    force_fallback_flag: Arc::new(AtomicBool::new(false)),
                    launched_decode_chain: None,
                    fallback_from_chain: None,
                    t_dac_0_avr_us: 0,
                    pipeline_health: None,
                    audio_interrupted_active: false,
                    audio_interrupted_since: None,
                    audio_interrupted_stage: None,
                    active_delay_budget: None,
                    active_hw_delay_source: None,
                    active_delay_key: None,
                    active_eld_monitor_name: None,
                    session_hw_delay_override: None,
                });
                g.ma_bridge.on_cinema_session_start();
                if !paused_ma_ids.is_empty() {
                    g.ma_bridge.record_remote_ma_paused(paused_ma_ids);
                }
                (next_barrier, g.ma_bridge.state.as_str().to_string(), codec_str)
            };

            info!(
                "session.start room={} session_id={} barrier_seq={} codec={} ws_connected={}/{} alsa_connected={}/{}",
                self.room_id,
                session_id,
                barrier_seq,
                codec_str,
                connected_ws.len(),
                ws_endpoints.len(),
                connected_alsa.len(),
                local_outputs.len()
            );

            self.broadcast(
                "ma.state_changed",
                Some(session_id),
                serde_json::to_value(avr_protocol::MaStateChangedPayload {
                    ma_zone_state: ma_state,
                })
                .unwrap_or_else(|_| json!({})),
            );

            Ok(SessionStartOkPayload {
                accepted: true,
                barrier_seq,
            })
        })
    }

    fn session_heartbeat(
        &self,
        session_id: String,
        payload: SessionHeartbeatPayload,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut g = self.inner.lock().await;
            if let Some(ref mut s) = g.active_session {
                if s.session_id == session_id {
                    s.last_heartbeat = Instant::now();
                    if payload.state == "paused" {
                        s.paused_since.get_or_insert_with(Instant::now);
                    } else {
                        s.paused_since = None;
                    }
                }
            }
        })
    }

    fn session_stop(
        &self,
        session_id: String,
        req: SessionStopRequest,
    ) -> BoxFuture<'_, Result<SessionStopOkPayload, BackendError>> {
        Box::pin(async move {
            let (stopped, paused_ma) = {
                let mut g = self.inner.lock().await;
                if let Some(ref s) = g.active_session {
                    if !session_id.is_empty() && s.session_id != session_id {
                        return Ok(SessionStopOkPayload { stopped: false });
                    }
                }
                if let Some(p) = g.active_pipeline.take() {
                    p.stop();
                }
                if let Some(mut s) = g.active_session.take() {
                    info!(
                        "session.stop room={} session_id={} reason={}",
                        self.room_id, s.session_id, req.reason
                    );
                    s.jellyfin_token = None;
                }
                g.sendspin.stream_clear_all();
                self.live_hub.broadcast_stream_clear();
                self.live_renderer.reset();
                self.visualizer_handle.reset();
                let paused_ma = g.ma_bridge.on_cinema_session_stop();
                (true, paused_ma)
            };
            if stopped {
                self.disconnect_all_outputs().await;
                let ma_cfg_opt = self.shared.music_assistant.read().await.config.clone();
                if let Some(ref ma_cfg) = ma_cfg_opt {
                    if !paused_ma.is_empty() {
                        let _ = resume_ma_players(ma_cfg, &self.shared.ssrf_policy, &paused_ma).await;
                    }
                }
            }
            Ok(SessionStopOkPayload { stopped })
        })
    }

    fn playback_load(
        &self,
        session_id: String,
        req: PlaybackLoadRequest,
    ) -> BoxFuture<'_, Result<PlaybackLoadOkPayload, BackendError>> {
        Box::pin(async move {
            let mut g = self.inner.lock().await;
            let Some(ref mut s) = g.active_session else {
                return Err(BackendError::new(
                    StatusCode::CONFLICT,
                    "session_not_found",
                    "No active theater session",
                ));
            };
            if s.session_id != session_id {
                return Err(BackendError::new(
                    StatusCode::CONFLICT,
                    "session_not_found",
                    "Session ID mismatch",
                ));
            }
            if req.barrier_seq < s.barrier_seq {
                return Err(BackendError::new(
                    StatusCode::CONFLICT,
                    "barrier_stale",
                    "Stale barrier_seq rejected",
                ));
            }
            s.barrier_seq = req.barrier_seq;
            s.target_pts_us = req.target_pts_us;
            s.state = "priming".to_string();
            s.last_heartbeat = Instant::now();
            s.paused_since = None;
            s.fallback_broadcast_sent = false;
            if let Some(url) = req.stream_url {
                s.stream_url = url;
            }
            if req.media_source_id.is_some() {
                s.media_source_id = req.media_source_id;
            }
            if let Some(codec) = req.source_codec {
                s.source_codec = codec;
            }
            s.audio_stream_index = req.audio_stream_index;
            if let Some(tok) = req.jellyfin_token {
                s.jellyfin_token = Some(tok);
            }
            s.bitstream_codec = None;
            s.hdmi_route_reason = None;
            s.bitstream_failed_for_session = false;
            s.cached_track_probe = None;
            s.launched_decode_chain = None;
            s.fallback_from_chain = None;
            s.force_fallback_flag
                .store(false, std::sync::atomic::Ordering::Release);
            if let Some(p) = g.active_pipeline.take() {
                p.stop();
            }
            self.live_renderer.reset();
            self.visualizer_handle.reset();
            g.sendspin.stream_clear_all();
            self.live_hub.broadcast_stream_clear();
            Ok(PlaybackLoadOkPayload {
                barrier_seq: req.barrier_seq,
            })
        })
    }

    fn playback_ready(
        &self,
        session_id: String,
        req: PlaybackReadyRequest,
    ) -> BoxFuture<'_, Result<PlaybackReadyOkPayload, BackendError>> {
        Box::pin(async move {
            struct ReadySnapshot {
                dsp_delay_raw: i64,
                layout: String,
                room_profile: RoomProfileResponse,
                muted: bool,
                eq_bypass: bool,
                hdmi_policy: HdmiOutputPolicy,
                has_active_non_flat_eq: bool,
                ws_count: usize,
                noise_count: usize,
                local_outputs_pairs: Vec<(String, String)>,
                speaker_client_ids: Vec<String>,
                local_alsa_cfg: Option<LocalAlsaOutputConfig>,
                learned_hw_delays: BTreeMap<String, LearnedHardwareDelay>,
                session_hw_delay_override: Option<(String, i64, String)>,
                stream_url: String,
                audio_stream_index: i32,
                source_codec: String,
                jellyfin_token: Option<RedactedSecret>,
                bitstream_failed_prev: bool,
                client_hdmi_bitstream_aware: bool,
                cached_probe: Option<StreamProbeResult>,
            }

            let cec_avail = self.cec_available();
            let disable_eac3_joc = self
                .shared
                .disable_eac3_joc
                .load(std::sync::atomic::Ordering::Relaxed);
            let disable_edits_spec = self
                .shared
                .disable_bitstream_edits
                .read()
                .map(|s| s.clone())
                .unwrap_or_default();

            let snap = {
                let mut g = self.inner.lock().await;
                let inner = &mut *g;
                let dsp_delay_raw = inner.dsp.dsp_group_delay_us();
                let eq_bypass = inner.dsp.eq_bypass();
                let layout = inner.room_profile.layout.clone();
                let room_profile = inner.room_profile.clone();
                let muted = inner.muted;
                let hdmi_policy = inner.hdmi_output_mode;
                let has_active_non_flat_eq = inner.active_eq_profile.has_active_filters();
                let ws_count = inner.ws_endpoints.len();
                let noise_count = inner.noise_client_ids.len();
                let local_outputs_pairs: Vec<(String, String)> = inner
                    .local_alsa_outputs
                    .iter()
                    .map(|l| (l.client_id.clone(), l.device_id.clone()))
                    .collect();
                let speaker_client_ids: Vec<String> = inner
                    .room_profile
                    .speakers
                    .iter()
                    .map(|sp| sp.client_id.clone())
                    .collect();
                let local_alsa_cfg = inner.local_alsa_outputs.first().cloned();
                let learned_hw_delays = inner.learned_hw_delays.clone();

                let Some(ref mut s) = inner.active_session else {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "No active theater session",
                    ));
                };
                if s.session_id != session_id {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "Session ID mismatch",
                    ));
                }
                if req.barrier_seq < s.barrier_seq {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "barrier_stale",
                        "Stale barrier_seq rejected",
                    ));
                }
                s.barrier_seq = req.barrier_seq;
                s.state = "playing".to_string();
                s.last_heartbeat = Instant::now();
                s.paused_since = None;
                s.fallback_broadcast_sent = false;
                s.force_fallback_flag
                    .store(false, std::sync::atomic::Ordering::Release);

                let track_key: TrackProbeKey = (
                    s.stream_url.clone(),
                    s.media_source_id.clone(),
                    s.audio_stream_index,
                );
                let cached_probe = s
                    .cached_track_probe
                    .as_ref()
                    .filter(|(k, _)| *k == track_key)
                    .map(|(_, p)| p.clone());

                let snap_out = ReadySnapshot {
                    dsp_delay_raw,
                    layout,
                    room_profile,
                    muted,
                    eq_bypass,
                    hdmi_policy,
                    has_active_non_flat_eq,
                    ws_count,
                    noise_count,
                    local_outputs_pairs,
                    speaker_client_ids,
                    local_alsa_cfg,
                    learned_hw_delays,
                    session_hw_delay_override: s.session_hw_delay_override.clone(),
                    stream_url: s.stream_url.clone(),
                    audio_stream_index: s.audio_stream_index,
                    source_codec: s.source_codec.clone(),
                    jellyfin_token: s.jellyfin_token.clone(),
                    bitstream_failed_prev: s.bitstream_failed_for_session,
                    client_hdmi_bitstream_aware: s.client_hdmi_bitstream_aware,
                    cached_probe,
                };
                if let Some(prev) = inner.active_pipeline.take() {
                    prev.cancel();
                }
                snap_out
            };

            let single_dev_info = if snap.local_outputs_pairs.len() == 1
                && snap.ws_count == 0
                && snap.noise_count == 0
            {
                let dev_id = &snap.local_outputs_pairs[0].1;
                if let Some(cached) = lookup_cached_device(dev_id) {
                    Some(cached)
                } else {
                    let (_alsa_sup, discovered) = discover_local_alsa_outputs().await;
                    discovered.into_iter().find(|d| d.device_id == *dev_id)
                }
            } else {
                None
            };
            let single_hdmi_room = is_single_hdmi_room(
                snap.speaker_client_ids.iter().map(String::as_str),
                snap.ws_count,
                snap.noise_count,
                &snap.local_outputs_pairs,
                |dev_id| {
                    single_dev_info
                        .as_ref()
                        .is_some_and(|d| d.device_id == dev_id && d.kind == "hdmi")
                },
            );
            let eld_valid = single_dev_info.as_ref().is_some_and(|d| {
                d.eld_monitor_name.is_some()
                    || d.eld_max_lpcm_channels.is_some()
                    || !d.supported_bitstream_codecs.is_empty()
            });
            let eld_supported_codecs = single_dev_info
                .as_ref()
                .map(|d| d.supported_bitstream_codecs.clone())
                .unwrap_or_default();

            let shared_rt_handle = self
                .shared
                .rt_handle
                .read()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(tokio::runtime::Handle::current);

            let mut preopened_source: Option<Box<dyn AudioSourceStream>> = None;
            let mut newly_probed: Option<StreamProbeResult> = None;
            let track_probe: StreamProbeResult = if let Some(cached) = snap.cached_probe {
                cached
            } else if single_hdmi_room
                && snap.hdmi_policy != HdmiOutputPolicy::PcmOnly
                && !snap.bitstream_failed_prev
            {
                let rt_handle = shared_rt_handle.clone();
                let open_cfg = RangeReaderConfig {
                    url: snap.stream_url.clone(),
                    jellyfin_token: snap.jellyfin_token.clone(),
                    skip_threshold_bytes: DEFAULT_RANGE_SKIP_THRESHOLD_BYTES,
                    ssrf_policy: self.shared.ssrf_policy.clone(),
                };
                let codec_hint = snap.source_codec.clone();
                let start_pts = req.actual_pts_us;
                let idx = snap.audio_stream_index;
                let probe_res = tokio::task::spawn_blocking(move || {
                    let mut src = open_audio_source_stream_blocking_with_health(
                        open_cfg,
                        codec_hint,
                        idx,
                        start_pts,
                        rt_handle,
                        None,
                        None,
                    )?;
                    let initial_pkts = src.probe_initial_packets(128, 512 * 1024).map_err(|msg| {
                        crate::ingest::ClassifiedIngestError {
                            stage: "ingest",
                            code: "http_reset",
                            retryable: true,
                            message: msg,
                        }
                    })?;
                    let pkt_bytes: Vec<Vec<u8>> =
                        initial_pkts.into_iter().map(|p| p.data).collect();
                    let base_codec =
                        normalize_stream_codec(src.codec_name(), src.codec_profile());
                    let has_obj = detect_stream_object_audio(
                        &base_codec,
                        src.codec_profile(),
                        &pkt_bytes,
                    );
                    let sr = src.sample_rate_hz();
                    Ok::<_, crate::ingest::ClassifiedIngestError>((
                        src,
                        StreamProbeResult {
                            base_codec,
                            sample_rate_hz: sr,
                            has_object_audio: has_obj,
                        },
                    ))
                })
                .await;
                match probe_res {
                    Ok(Ok((src, probe))) => {
                        preopened_source = Some(src);
                        newly_probed = Some(probe.clone());
                        probe
                    }
                    Ok(Err(e)) => {
                        warn!(
                            "HDMI stream pre-probe failed ({}): {} (retryable={})",
                            snap.stream_url, e, e.retryable
                        );
                        if !e.retryable
                            && matches!(
                                e.code,
                                "http_auth" | "http_not_found" | "ssrf_rejected" | "codec_unsupported"
                            )
                        {
                            return Err(BackendError::new(
                                StatusCode::BAD_GATEWAY,
                                e.code,
                                e.message,
                            ));
                        }
                        StreamProbeResult {
                            base_codec: normalize_stream_codec(&snap.source_codec, -1),
                            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                            has_object_audio: false,
                        }
                    }
                    Err(e) => {
                        warn!("HDMI stream pre-probe join error: {}", e);
                        StreamProbeResult {
                            base_codec: normalize_stream_codec(&snap.source_codec, -1),
                            sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                            has_object_audio: false,
                        }
                    }
                }
            } else {
                StreamProbeResult {
                    base_codec: normalize_stream_codec(&snap.source_codec, -1),
                    sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                    has_object_audio: false,
                }
            };

            let route_input = HdmiRouteInput {
                policy: snap.hdmi_policy,
                bitstream_failed_for_session: snap.bitstream_failed_prev,
                single_hdmi_room,
                has_active_non_flat_eq: snap.has_active_non_flat_eq,
                eq_bypass: snap.eq_bypass,
                muted: snap.muted,
                cec_available: cec_avail,
                client_hdmi_bitstream_aware: snap.client_hdmi_bitstream_aware,
                eld_valid,
                eld_supported_codecs,
                stream: track_probe.clone(),
            };
            let mut decision = decide_hdmi_output_route(&route_input);

            let (max_hw_delay_us, max_air_flight_us) =
                compute_room_timing_delays(&snap.room_profile);
            let local_alsa_handle = if let Some(ref cfg) = snap.local_alsa_cfg {
                self.local_alsa.handle(&cfg.client_id).await
            } else {
                None
            };
            let active_eld_monitor = single_dev_info
                .as_ref()
                .and_then(|d| d.eld_monitor_name.clone());
            let legacy_eld_monitor = snap
                .local_alsa_cfg
                .as_ref()
                .and_then(|c| c.last_eld_monitor_name.clone());
            let delay_output_id = if snap.local_outputs_pairs.len() == 1
                && snap.ws_count == 0
                && snap.noise_count == 0
            {
                snap.local_outputs_pairs[0].0.clone()
            } else {
                "room".to_string()
            };
            let clear_seq = self.live_hub.current_clear_seq();
            let mut effective_hw_delay_us: i64;
            let mut hw_delay_source: String;
            let mut delay_key: String;
            let mut actual_preroll_us = 0i64;
            let mut initial_fallback_from_chain: Option<String> = None;
            let mut initial_fallback_reason: Option<&'static str> = None;
            let mut bitstream_failed_now = false;

            let resolve_delay_for_mode = |mode: &str, codec_fam: &str| -> (i64, String, String) {
                let candidate_key =
                    crate::timing::format_delay_key(&delay_output_id, mode, codec_fam);
                if let Some((ref ov_key, ov_delay, ref ov_src)) = snap.session_hw_delay_override {
                    if *ov_key == candidate_key {
                        return (
                            ov_delay.clamp(0, MAX_HW_DELAY_US),
                            ov_src.clone(),
                            candidate_key,
                        );
                    }
                }
                let legacy_fixed = if delay_output_id == "room" {
                    max_hw_delay_us
                } else {
                    snap.local_alsa_cfg
                        .as_ref()
                        .map(|c| c.fixed_hw_delay_us)
                        .unwrap_or(max_hw_delay_us)
                };
                let legacy_bs_off = snap
                    .local_alsa_cfg
                    .as_ref()
                    .map(|c| c.bitstream_hw_delay_offset_us)
                    .unwrap_or(0);
                resolve_effective_hw_delay(
                    &snap.learned_hw_delays,
                    &delay_output_id,
                    mode,
                    codec_fam,
                    active_eld_monitor.as_deref(),
                    legacy_fixed,
                    legacy_bs_off,
                    legacy_eld_monitor.as_deref(),
                )
            };

            if let HdmiRouteMode::HdmiBitstream(bs_codec) = decision.mode {
                let bs_wire = bs_codec.as_wire_str();
                let codec_fam = canonical_codec_family(bs_wire);
                let (resolved_hw, resolved_src, resolved_key) =
                    resolve_delay_for_mode("hdmi_bitstream", codec_fam);
                effective_hw_delay_us = resolved_hw;
                hw_delay_source = resolved_src;
                delay_key = resolved_key;
                let attempted_chain = format!("{bs_wire} -> iec61937-spdif -> alsa-hdmi");
                if let Some(ref h) = local_alsa_handle {
                    let burst_dur_us = bs_codec.alsa_config().pause_burst_duration_us.max(1_000);
                    match h
                        .prepare_mode(
                            LocalAlsaOutputMode::Bitstream(bs_codec.alsa_config()),
                            clear_seq,
                            Some(self.shared_drift.clone()),
                            0,
                            max_air_flight_us,
                            effective_hw_delay_us,
                        )
                        .await
                    {
                        Ok(was_warm) => {
                            let target_preroll_us = if was_warm {
                                BITSTREAM_PREROLL_WARM_US
                            } else {
                                let cfg_ms = snap
                                    .local_alsa_cfg
                                    .as_ref()
                                    .map(|c| c.bitstream_preroll_ms)
                                    .unwrap_or((BITSTREAM_PREROLL_COLD_US / 1_000) as u32)
                                    .min(500) as i64;
                                if cfg_ms == 0 {
                                    0
                                } else {
                                    (cfg_ms * 1_000).max(BITSTREAM_PREROLL_WARM_US)
                                }
                            };
                            actual_preroll_us = if target_preroll_us <= 0 {
                                0
                            } else {
                                ((target_preroll_us + burst_dur_us - 1) / burst_dur_us)
                                    * burst_dur_us
                            };
                        }
                        Err(e) => {
                            warn!(
                                "HDMI bitstream ALSA PrepareMode failed ({}), falling back to LPCM DSP: {}",
                                bs_wire, e
                            );
                            let deterministic = is_deterministic_alsa_capability_error(&e);
                            let (lpcm_hw, lpcm_src, lpcm_key) =
                                resolve_delay_for_mode("lpcm", "lpcm");
                            if let Err(lpcm_err) = h
                                .prepare_mode(
                                    LocalAlsaOutputMode::Lpcm,
                                    clear_seq,
                                    Some(self.shared_drift.clone()),
                                    snap.dsp_delay_raw,
                                    max_air_flight_us,
                                    lpcm_hw,
                                )
                                .await
                            {
                                return Err(BackendError::new(
                                    StatusCode::SERVICE_UNAVAILABLE,
                                    "alsa_open_failed",
                                    format!("ALSA output unavailable: {lpcm_err}"),
                                ));
                            }
                            decision = HdmiRouteDecision {
                                mode: HdmiRouteMode::LpcmDsp,
                                reason: "alsa_bitstream_open_failed",
                            };
                            initial_fallback_from_chain = Some(attempted_chain);
                            initial_fallback_reason = Some("alsa_bitstream_open_failed");
                            bitstream_failed_now = deterministic;
                            effective_hw_delay_us = lpcm_hw;
                            hw_delay_source = lpcm_src;
                            delay_key = lpcm_key;
                            actual_preroll_us = 0;
                        }
                    }
                } else {
                    warn!("HDMI bitstream selected without an active LocalAlsaHandle; falling back to LPCM DSP");
                    let (lpcm_hw, lpcm_src, lpcm_key) = resolve_delay_for_mode("lpcm", "lpcm");
                    decision = HdmiRouteDecision {
                        mode: HdmiRouteMode::LpcmDsp,
                        reason: "alsa_bitstream_open_failed",
                    };
                    initial_fallback_from_chain = Some(attempted_chain);
                    initial_fallback_reason = Some("alsa_bitstream_open_failed");
                    bitstream_failed_now = true;
                    effective_hw_delay_us = lpcm_hw;
                    hw_delay_source = lpcm_src;
                    delay_key = lpcm_key;
                    actual_preroll_us = 0;
                }
            } else {
                let (lpcm_hw, lpcm_src, lpcm_key) = resolve_delay_for_mode("lpcm", "lpcm");
                effective_hw_delay_us = lpcm_hw;
                hw_delay_source = lpcm_src;
                delay_key = lpcm_key;
                if let Some(ref h) = local_alsa_handle {
                    if let Err(e) = h
                        .prepare_mode(
                            LocalAlsaOutputMode::Lpcm,
                            clear_seq,
                            Some(self.shared_drift.clone()),
                            snap.dsp_delay_raw,
                            max_air_flight_us,
                            effective_hw_delay_us,
                        )
                        .await
                    {
                        warn!("ALSA LPCM PrepareMode failed in playback.ready: {}", e);
                        return Err(BackendError::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "alsa_open_failed",
                            format!("ALSA LPCM prepare failed: {e}"),
                        ));
                    }
                }
            }

            let is_bitstream = matches!(decision.mode, HdmiRouteMode::HdmiBitstream(_));
            let resolved_bs_codec = match decision.mode {
                HdmiRouteMode::HdmiBitstream(c) => Some(c),
                HdmiRouteMode::LpcmDsp => None,
            };

            let (
                codec_str,
                renderer_mode_str,
                active_decode_chain_str,
                t_play_avr_us,
                breakdown,
                delay_budget,
                fallback_broadcast_payload,
            ) = {
                let mut g = self.inner.lock().await;
                let inner = &mut *g;
                let vis_roles: Vec<String> = inner
                    .room_profile
                    .speakers
                    .iter()
                    .map(|sp| sp.role.clone())
                    .collect();
                let room_profile_snapshot = inner.room_profile.clone();
                let eq_profile_snapshot = inner.active_eq_profile.clone();
                let master_vol_snapshot = inner.master_volume;
                let muted_snapshot = inner.muted;
                let eq_bypass_snapshot = inner.dsp.eq_bypass();
                let room_profile_version = inner.room_profile.room_profile_version;

                let Some(ref mut s) = inner.active_session else {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "Theater session stopped during playback.ready",
                    ));
                };
                if s.session_id != session_id {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "Session ID changed during playback.ready",
                    ));
                }
                if s.barrier_seq != req.barrier_seq {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "barrier_stale",
                        "Superseded by newer playback.load / playback.ready barrier_seq",
                    ));
                }
                if let Some(probed) = newly_probed {
                    let track_key: TrackProbeKey = (
                        s.stream_url.clone(),
                        s.media_source_id.clone(),
                        s.audio_stream_index,
                    );
                    s.cached_track_probe = Some((track_key, probed));
                }

                let codec = s.source_codec.clone();
                let is_truehd = codec.eq_ignore_ascii_case("truehd");
                let is_eac3_joc = codec.eq_ignore_ascii_case("eac3-joc") && !disable_eac3_joc;

                let (decode_prime_us, dsp_delay_for_launch) = if is_bitstream {
                    (BITSTREAM_DECODE_PRIME_US, 0i64)
                } else {
                    (LPCM_DECODE_PRIME_US, snap.dsp_delay_raw)
                };

                let now_us = clock_boottime_us();
                let (t_dac_0, t_play_avr_us, breakdown, delay_budget) =
                    compute_unified_causal_launch(
                        now_us,
                        decode_prime_us,
                        dsp_delay_for_launch,
                        effective_hw_delay_us,
                        max_air_flight_us,
                        DEFAULT_SENDSPIN_BUFFER_US,
                        actual_preroll_us,
                        LAUNCH_MARGIN_US,
                    );
                let sendspin_buf_us = breakdown.sendspin_buffer_us;
                s.active_delay_budget = Some(delay_budget.clone());
                s.active_hw_delay_source = Some(hw_delay_source.clone());
                s.active_delay_key = Some(delay_key.clone());
                s.active_eld_monitor_name = active_eld_monitor.clone();
                if let Ok(mut d) = self.shared_drift.lock() {
                    d.reset();
                    d.set_bitstream_mode(is_bitstream);
                    d.record_emitted(t_play_avr_us, req.actual_pts_us);
                }
                self.live_control.set_target_ppm(0.0);
                self.live_renderer.reset();

                self.visualizer_handle.prepare_session(
                    session_id.clone(),
                    room_profile_version,
                    vis_roles,
                );

                let (renderer_mode_str, active_decode_chain_str) =
                    if let Some(bs) = resolved_bs_codec {
                        let wire = bs.as_wire_str();
                        let chain = format!("{wire} -> iec61937-spdif -> alsa-hdmi");
                        s.bitstream_codec = Some(wire.to_string());
                        s.launched_decode_chain = Some(chain.clone());
                        s.fallback_from_chain = Some(chain.clone());
                        self.visualizer_handle.publish_static("hdmi_bitstream");
                        self.live_renderer
                            .update_metrics("hdmi_bitstream", None, false, None);
                        ("hdmi_bitstream".to_string(), chain)
                    } else {
                        let r_mode = if is_truehd {
                            "truehd_vbap"
                        } else if is_eac3_joc {
                            "eac3_joc"
                        } else {
                            "bed"
                        };
                        let r_chain = if is_truehd {
                            "truehd+vbap"
                        } else if is_eac3_joc {
                            "eac3_joc+vbap"
                        } else {
                            "ffmpeg-bed"
                        };
                        s.bitstream_codec = None;
                        s.launched_decode_chain = None;
                        s.fallback_from_chain = None;
                        if bitstream_failed_now {
                            s.bitstream_failed_for_session = true;
                        }
                        (
                            r_mode.to_string(),
                            format!("{} -> {}({}) -> rust-dsp -> sendspin", codec, r_chain, snap.layout),
                        )
                    };
                s.hdmi_route_reason = Some(decision.reason.to_string());

                let fb_payload = if let (Some(from_chain), Some(reason)) =
                    (initial_fallback_from_chain, initial_fallback_reason)
                {
                    s.fallback_broadcast_sent = true;
                    Some(avr_protocol::DecoderFallbackPayload {
                        from_chain,
                        to_chain: active_decode_chain_str.clone(),
                        codec_active: codec.clone(),
                        renderer_mode: renderer_mode_str.clone(),
                        reason: reason.to_string(),
                    })
                } else {
                    None
                };

                let allow_discrete_edits = resolved_bs_codec
                    .map(|bs| parse_allow_discrete_edits(&disable_edits_spec, bs))
                    .unwrap_or(false);

                inner.pipeline_epoch = inner.pipeline_epoch.saturating_add(1);
                let pipeline_epoch = inner.pipeline_epoch;
                let health_tracker = Arc::new(PipelineHealthTracker::new(
                    pipeline_epoch,
                    req.barrier_seq,
                ));
                s.t_dac_0_avr_us = t_dac_0;
                s.pipeline_health = Some(health_tracker.clone());
                s.audio_interrupted_active = false;
                s.audio_interrupted_since = None;
                s.audio_interrupted_stage = None;

                let launch_params = PipelineLaunchParams {
                    room_id: self.room_id.clone(),
                    session_id: session_id.clone(),
                    barrier_seq: req.barrier_seq,
                    pipeline_epoch,
                    stream_url: s.stream_url.clone(),
                    jellyfin_token: s.jellyfin_token.clone(),
                    audio_stream_index: s.audio_stream_index,
                    source_codec: codec.clone(),
                    start_pts_us: req.actual_pts_us,
                    t_dac_0_avr_us: t_dac_0,
                    t_play_avr_us,
                    sendspin_buffer_us: sendspin_buf_us,
                    room_profile: room_profile_snapshot,
                    eq_profile: eq_profile_snapshot,
                    max_safe_volume: DEFAULT_MAX_SAFE_VOLUME,
                    master_volume: master_vol_snapshot,
                    muted: muted_snapshot,
                    eq_bypass: eq_bypass_snapshot,
                    ssrf_policy: self.shared.ssrf_policy.clone(),
                    live_hub: self.live_hub.clone(),
                    live_control: Some(self.live_control.clone()),
                    live_renderer: Some(self.live_renderer.clone()),
                    shared_drift: Some(self.shared_drift.clone()),
                    visualizer_frame: Some(self.visualizer_handle.clone()),
                    disable_eac3_joc,
                    preopened_source,
                    hdmi_route: decision.mode.clone(),
                    effective_bitstream_hw_delay_us: effective_hw_delay_us,
                    actual_preroll_us,
                    max_air_flight_us,
                    allow_discrete_edits,
                    force_fallback_flag: Some(s.force_fallback_flag.clone()),
                    local_alsa_handle,
                    rt_handle: Some(shared_rt_handle),
                    health_tracker: Some(health_tracker),
                    auto_sync_tap: Some(self.auto_sync_tap.clone()),
                };
                self.auto_sync_tap.disarm_and_clear();
                inner.active_pipeline = Some(spawn_session_pipeline(launch_params));
                (
                    codec,
                    renderer_mode_str,
                    active_decode_chain_str,
                    t_play_avr_us,
                    breakdown,
                    delay_budget,
                    fb_payload,
                )
            };

            if let Some(fb) = fallback_broadcast_payload {
                self.broadcast(
                    "decoder.fallback",
                    Some(session_id.clone()),
                    serde_json::to_value(fb).unwrap_or_else(|_| json!({})),
                );
            }

            info!(
                "playback.ready room={} session_id={} barrier_seq={} actual_pts_us={} t_play_avr_us={} codec={} renderer={} reason={} delay_key={} hw_delay_us={} source={} layout={}",
                self.room_id,
                session_id,
                req.barrier_seq,
                req.actual_pts_us,
                t_play_avr_us,
                codec_str,
                renderer_mode_str,
                decision.reason,
                delay_key,
                effective_hw_delay_us,
                hw_delay_source,
                snap.layout
            );

            Ok(PlaybackReadyOkPayload {
                barrier_seq: req.barrier_seq,
                actual_pts_us: req.actual_pts_us,
                t_play_avr_us,
                lead_breakdown_us: breakdown,
                codec_active: codec_str,
                renderer_mode: renderer_mode_str,
                active_decode_chain: active_decode_chain_str,
                delay_budget_us: Some(delay_budget),
                hw_delay_source: Some(hw_delay_source),
                delay_key: Some(delay_key),
            })
        })
    }

    fn playback_pause(
        &self,
        session_id: String,
        req: PlaybackPauseRequest,
    ) -> BoxFuture<'_, Result<PlaybackPauseOkPayload, BackendError>> {
        Box::pin(async move {
            info!(
                "playback.pause room={} session_id={} barrier_seq={} flush={}",
                self.room_id, session_id, req.barrier_seq, req.flush
            );
            let mut g = self.inner.lock().await;
            if let Some(ref mut s) = g.active_session {
                if s.session_id == session_id {
                    s.state = "paused".to_string();
                    s.last_heartbeat = Instant::now();
                    s.paused_since = Some(Instant::now());
                }
            }
            if let Some(p) = g.active_pipeline.take() {
                p.cancel();
            }
            self.live_renderer.reset();
            self.visualizer_handle.reset();
            if req.flush {
                g.sendspin.stream_clear_all();
                self.live_hub.broadcast_stream_clear();
            }
            Ok(PlaybackPauseOkPayload {
                barrier_seq: req.barrier_seq,
                flushed: req.flush,
            })
        })
    }

    fn playback_stall(
        &self,
        session_id: String,
        _req: PlaybackStallRequest,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            let mut g = self.inner.lock().await;
            if let Some(ref mut s) = g.active_session {
                if s.session_id == session_id {
                    s.state = "stalled".to_string();
                    s.last_heartbeat = Instant::now();
                }
            }
            if let Some(p) = g.active_pipeline.take() {
                p.cancel();
            }
            self.live_renderer.reset();
            self.visualizer_handle.reset();
            g.sendspin.stream_clear_all();
            self.live_hub.broadcast_stream_clear();
            Ok(())
        })
    }

    fn playback_video_timing(
        &self,
        session_id: String,
        payload: PlaybackVideoTimingPayload,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let now_us = clock_boottime_us();
            let valid_session = {
                let mut g = self.inner.lock().await;
                let Some(ref mut s) = g.active_session else { return };
                if s.session_id != session_id || payload.barrier_seq != s.barrier_seq {
                    false
                } else {
                    s.last_heartbeat = Instant::now();
                    true
                }
            };
            if !valid_session {
                return;
            }
            let resync = {
                let Ok(mut d) = self.shared_drift.lock() else { return };
                let (drift_us, ppm, emit) = d.on_video_timing(
                    payload.media_pts_us,
                    payload.visible_avr_us,
                    payload.clock_uncertainty_us,
                    now_us,
                    0.5,
                );
                self.live_control.set_target_ppm(ppm);
                if emit {
                    Some((payload.barrier_seq, drift_us))
                } else {
                    None
                }
            };
            if let Some((barrier_seq, drift_us)) = resync {
                self.broadcast(
                    "playback.resync_required",
                    Some(session_id),
                    serde_json::to_value(PlaybackResyncRequiredPayload {
                        barrier_seq,
                        drift_us,
                    })
                    .unwrap_or_else(|_| json!({})),
                );
            }
        })
    }

    fn set_volume(
        &self,
        req: RoomSetVolumeRequest,
    ) -> BoxFuture<'_, Result<RoomSetVolumeOkPayload, BackendError>> {
        Box::pin(async move {
            if let Some(ref step) = req.cec_step {
                self.dispatch_cec_step(step).await?;
                let g = self.inner.lock().await;
                return Ok(RoomSetVolumeOkPayload {
                    master_volume: g.master_volume,
                    muted: g.muted,
                });
            }
            let (vol, muted, eq_bypass, upmix, hdmi_mode_str, muted_changed, record) = {
                let mut g = self.inner.lock().await;
                let prev_muted = g.muted;
                let (v, m) = g.dsp.set_volume(req.volume, req.muted);
                g.master_volume = v;
                g.muted = m;
                self.live_control.set_volume(v, m);
                if m
                    && self.effective_volume_control(&g) == VolumeControlMode::HardwareFixed
                    && self.is_bitstream_active_locked(&g)
                {
                    if let Some(ref s) = g.active_session {
                        s.force_fallback_flag
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                }
                let rec = self.snapshot_record(&g);
                (
                    v,
                    m,
                    g.dsp.eq_bypass(),
                    g.upmix_mode.clone(),
                    g.hdmi_output_mode.as_str().to_string(),
                    m != prev_muted,
                    rec,
                )
            };
            if muted_changed {
                self.persist_room_record(record).await;
            } else {
                self.shared.enqueue_debounced_room_save(record);
            }
            self.broadcast(
                "room.state_changed",
                None,
                serde_json::to_value(RoomStateChangedPayload {
                    master_volume: vol,
                    muted,
                    eq_bypass,
                    upmix_mode: upmix,
                    hdmi_output_mode: hdmi_mode_str,
                })
                .unwrap_or_else(|_| json!({})),
            );
            Ok(RoomSetVolumeOkPayload {
                master_volume: vol,
                muted,
            })
        })
    }

    fn set_eq_bypass(
        &self,
        req: RoomSetEqBypassRequest,
    ) -> BoxFuture<'_, Result<RoomSetEqBypassOkPayload, BackendError>> {
        Box::pin(async move {
            let (delay_us, vol, muted, upmix, hdmi_mode_str, record) = {
                let mut g = self.inner.lock().await;
                let raw_delay = g.dsp.set_eq_bypass(req.bypass);
                self.live_control.set_eq_bypass(req.bypass);
                let d = if self.is_bitstream_active_locked(&g) {
                    0
                } else {
                    raw_delay
                };
                let rec = self.snapshot_record(&g);
                (
                    d,
                    g.master_volume,
                    g.muted,
                    g.upmix_mode.clone(),
                    g.hdmi_output_mode.as_str().to_string(),
                    rec,
                )
            };
            self.persist_room_record(record).await;
            self.broadcast(
                "room.state_changed",
                None,
                serde_json::to_value(RoomStateChangedPayload {
                    master_volume: vol,
                    muted,
                    eq_bypass: req.bypass,
                    upmix_mode: upmix,
                    hdmi_output_mode: hdmi_mode_str,
                })
                .unwrap_or_else(|_| json!({})),
            );
            Ok(RoomSetEqBypassOkPayload {
                eq_bypass: req.bypass,
                dsp_group_delay_us: delay_us,
            })
        })
    }

    fn set_upmix_mode(
        &self,
        req: RoomSetUpmixModeRequest,
    ) -> BoxFuture<'_, Result<RoomSetUpmixModeOkPayload, BackendError>> {
        Box::pin(async move {
            if req.mode != "native"
                && req.mode != "dts_height_upmix"
                && req.mode != "all_channel_stereo"
                && req.mode != "neural_height"
            {
                return Err(BackendError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("Unsupported upmix_mode '{}'", req.mode),
                ));
            }
            let (vol, muted, eq_bypass, hdmi_mode_str, record) = {
                let mut g = self.inner.lock().await;
                g.upmix_mode = req.mode.clone();
                let parsed = UpmixMode::from_str_name(&req.mode);
                g.dsp.set_upmix_mode(parsed);
                self.live_control.set_upmix_mode(parsed);
                let rec = self.snapshot_record(&g);
                (
                    g.master_volume,
                    g.muted,
                    g.dsp.eq_bypass(),
                    g.hdmi_output_mode.as_str().to_string(),
                    rec,
                )
            };
            self.persist_room_record(record).await;
            self.broadcast(
                "room.state_changed",
                None,
                serde_json::to_value(RoomStateChangedPayload {
                    master_volume: vol,
                    muted,
                    eq_bypass,
                    upmix_mode: req.mode.clone(),
                    hdmi_output_mode: hdmi_mode_str,
                })
                .unwrap_or_else(|_| json!({})),
            );
            Ok(RoomSetUpmixModeOkPayload {
                upmix_mode: req.mode,
            })
        })
    }

    fn set_sync_delay(
        &self,
        client_id: String,
        session_id: String,
        req: SetSyncDelayRequest,
    ) -> BoxFuture<'_, Result<SetSyncDelayOkPayload, BackendError>> {
        Box::pin(async move {
            if !(0..=MAX_HW_DELAY_US).contains(&req.delay_us) {
                return Err(BackendError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("delay_us must be in 0..={MAX_HW_DELAY_US}"),
                ));
            }
            let src = req.source.trim().to_ascii_lowercase();
            if src != "auto_sync" && src != "manual" && src != "chirp" {
                return Err(BackendError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("Unsupported sync delay source '{}'", req.source),
                ));
            }
            if let Some(conf) = req.confidence {
                if !conf.is_finite() || conf < 0.0 {
                    return Err(BackendError::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "confidence must be finite and non-negative",
                    ));
                }
            }

            let (delay_key, record_to_save) = {
                let mut g = self.inner.lock().await;
                let single_local_output = g.local_alsa_outputs.len() == 1
                    && g.ws_endpoints.is_empty()
                    && g.noise_client_ids.is_empty();
                let local_client_id = g.local_alsa_outputs.first().map(|o| o.client_id.clone());
                let local_last_eld = g
                    .local_alsa_outputs
                    .first()
                    .and_then(|o| o.last_eld_monitor_name.clone());

                let (key, active_eld, is_lpcm_mode) = {
                    let Some(ref mut s) = g.active_session else {
                        return Err(BackendError::new(
                            StatusCode::CONFLICT,
                            "session_not_found",
                            "No active theater session",
                        ));
                    };
                    if !session_id.is_empty() && s.session_id != session_id {
                        return Err(BackendError::new(
                            StatusCode::CONFLICT,
                            "session_not_found",
                            "Session ID mismatch",
                        ));
                    }
                    if s.owner_client_id != client_id {
                        return Err(BackendError::new(
                            StatusCode::FORBIDDEN,
                            "sync_not_owner",
                            "Only the active session owner can update sync delay",
                        ));
                    }
                    let key = s.active_delay_key.clone().unwrap_or_else(|| {
                        let out_id = if single_local_output {
                            local_client_id.as_deref().unwrap_or("room")
                        } else {
                            "room"
                        };
                        let (mode, fam) = if let Some(ref bs) = s.bitstream_codec {
                            ("hdmi_bitstream", canonical_codec_family(bs))
                        } else {
                            ("lpcm", "lpcm")
                        };
                        crate::timing::format_delay_key(out_id, mode, fam)
                    });
                    let is_lpcm = s.bitstream_codec.is_none();
                    let eld = s.active_eld_monitor_name.clone();
                    if req.persist {
                        s.session_hw_delay_override = None;
                    } else {
                        s.session_hw_delay_override =
                            Some((key.clone(), req.delay_us, src.clone()));
                    }
                    s.active_hw_delay_source = Some(src.clone());
                    s.active_delay_key = Some(key.clone());
                    if let Some(ref mut b) = s.active_delay_budget {
                        b.effective_hw_delay_us = req.delay_us;
                    }
                    (key, eld, is_lpcm)
                };

                let rec = if req.persist {
                    if !g.learned_hw_delays.contains_key(&key)
                        && g.learned_hw_delays.len() >= MAX_LEARNED_HW_DELAYS_PER_ROOM
                    {
                        return Err(BackendError::new(
                            StatusCode::BAD_REQUEST,
                            "invalid_request",
                            format!(
                                "Room learned_hw_delays limit ({MAX_LEARNED_HW_DELAYS_PER_ROOM}) reached"
                            ),
                        ));
                    }
                    let updated_at_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    g.learned_hw_delays.insert(
                        key.clone(),
                        LearnedHardwareDelay {
                            delay_us: req.delay_us,
                            eld_monitor_name: active_eld.clone(),
                            source: src.clone(),
                            confidence: req.confidence,
                            updated_at_ms,
                        },
                    );
                    // Minimal legacy projection: mirror ONLY single-output ALSA LPCM writes into
                    // `fixed_hw_delay_us` when ELD matches (never mirror bitstream into
                    // `bitstream_hw_delay_offset_us`).
                    if single_local_output
                        && is_lpcm_mode
                        && eld_monitor_matches(local_last_eld.as_deref(), active_eld.as_deref())
                    {
                        if let Some(out) = g.local_alsa_outputs.first_mut() {
                            out.fixed_hw_delay_us = req.delay_us;
                            if active_eld.is_some() {
                                out.last_eld_monitor_name = active_eld.clone();
                            }
                            let cid = out.client_id.clone();
                            for sp in &mut g.room_profile.speakers {
                                if sp.client_id == cid {
                                    sp.fixed_hw_delay_us = req.delay_us;
                                }
                            }
                        }
                    }
                    Some(self.snapshot_record(&g))
                } else {
                    None
                };

                (key, rec)
            };

            if let Some(record) = record_to_save {
                self.persist_room_record(record).await;
            }
            Ok(SetSyncDelayOkPayload {
                applied_delay_us: req.delay_us,
                delay_key,
                persisted: req.persist,
            })
        })
    }

    fn delete_sync_delays(
        &self,
        key: Option<String>,
    ) -> BoxFuture<'_, Result<DeleteSyncDelaysResponse, BackendError>> {
        Box::pin(async move {
            let (deleted_count, record) = {
                let mut g = self.inner.lock().await;
                let deleted = if let Some(ref k) = key {
                    if let Some(ref mut s) = g.active_session {
                        if s.session_hw_delay_override
                            .as_ref()
                            .is_some_and(|(ov_k, _, _)| ov_k == k)
                        {
                            s.session_hw_delay_override = None;
                        }
                    }
                    usize::from(g.learned_hw_delays.remove(k).is_some())
                } else {
                    if let Some(ref mut s) = g.active_session {
                        s.session_hw_delay_override = None;
                    }
                    let count = g.learned_hw_delays.len();
                    g.learned_hw_delays.clear();
                    count
                };
                let rec = if deleted > 0 {
                    Some(self.snapshot_record(&g))
                } else {
                    None
                };
                (deleted, rec)
            };
            if let Some(rec) = record {
                self.persist_room_record(rec).await;
            }
            Ok(DeleteSyncDelaysResponse { deleted_count })
        })
    }

    fn arm_sync_reference(
        &self,
        client_id: String,
        session_id: String,
        req: ArmSyncReferenceRequest,
    ) -> BoxFuture<'_, Result<ArmSyncReferenceOkPayload, BackendError>> {
        Box::pin(async move {
            let duration_ms = req.duration_ms.unwrap_or(DEFAULT_ARM_DURATION_MS);
            let now_us = clock_boottime_us();
            let (sid, barrier_seq, mode, codec_family) = {
                let g = self.inner.lock().await;
                let Some(ref s) = g.active_session else {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "No active theater session",
                    ));
                };
                if !session_id.is_empty() && s.session_id != session_id {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "Session ID mismatch",
                    ));
                }
                if s.owner_client_id != client_id {
                    return Err(BackendError::new(
                        StatusCode::FORBIDDEN,
                        "sync_not_owner",
                        "Only the active session owner can arm Auto-Sync reference capture",
                    ));
                }
                if s.state != "playing" {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "sync_discontinuity",
                        "Auto-Sync requires active playing audio",
                    ));
                }
                let mode = if s.bitstream_codec.is_some() {
                    TapCaptureMode::Bitstream
                } else {
                    TapCaptureMode::Lpcm
                };
                let codec_family = if let Some(ref bs) = s.bitstream_codec {
                    canonical_codec_family(bs).to_string()
                } else {
                    "lpcm".to_string()
                };
                (s.session_id.clone(), s.barrier_seq, mode, codec_family)
            };

            let drift_edit_epoch = self
                .shared_drift
                .lock()
                .map(|d| d.drift_edit_epoch())
                .unwrap_or(0);
            let armed_until_avr_us = self.auto_sync_tap.arm(
                now_us,
                duration_ms,
                sid,
                barrier_seq,
                drift_edit_epoch,
                mode,
                codec_family.clone(),
            );
            Ok(ArmSyncReferenceOkPayload {
                armed_until_avr_us,
                barrier_seq,
                mode: mode.as_output_mode_str().to_string(),
                codec_family,
            })
        })
    }

    fn get_sync_reference(
        &self,
        caller_client_id: String,
        session_id: String,
        req: SyncReferenceRequest,
    ) -> BoxFuture<'_, Result<SyncReferenceResponse, BackendError>> {
        Box::pin(async move {
            let _in_flight_guard = self.auto_sync_tap.try_acquire_in_flight().ok_or_else(|| {
                BackendError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "sync_busy",
                    "Auto-Sync reference extraction is already in progress for this room",
                )
                .retryable()
            })?;

            validate_sync_window(req.window_start_avr_us, req.window_end_avr_us).map_err(|e| {
                BackendError::new(StatusCode::BAD_REQUEST, "invalid_sync_window", e.message)
            })?;

            let (current_barrier_seq, applied_hw_delay_us, air_flight_us) = {
                let g = self.inner.lock().await;
                let Some(ref s) = g.active_session else {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "No active theater session",
                    ));
                };
                if s.session_id != session_id {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "Session ID mismatch",
                    ));
                }
                if s.owner_client_id != caller_client_id {
                    return Err(BackendError::new(
                        StatusCode::FORBIDDEN,
                        "sync_not_owner",
                        "Only the active session owner may fetch Auto-Sync reference audio",
                    ));
                }
                let budget = s.active_delay_budget.as_ref();
                let hw_us = budget.map(|b| b.effective_hw_delay_us).unwrap_or(0);
                let air_us = budget.map(|b| b.max_air_flight_us).unwrap_or(0);
                (s.barrier_seq, hw_us, air_us)
            };

            let drift_snapshot = self
                .shared_drift
                .lock()
                .map(|d| d.clone())
                .map_err(|_| {
                    BackendError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        "Drift controller lock poisoned",
                    )
                })?;

            let now_us = clock_boottime_us();
            let tap_snapshot = self
                .auto_sync_tap
                .take_snapshot_and_disarm(
                    now_us,
                    &session_id,
                    req.barrier_seq,
                    current_barrier_seq,
                    drift_snapshot.drift_edit_epoch(),
                )
                .map_err(|e| match e.code {
                    SyncRefErrorCode::NotArmed => {
                        BackendError::new(StatusCode::CONFLICT, "sync_not_armed", e.message)
                    }
                    SyncRefErrorCode::Discontinuity => {
                        BackendError::new(StatusCode::CONFLICT, "sync_discontinuity", e.message)
                    }
                    SyncRefErrorCode::InvalidWindow => {
                        BackendError::new(StatusCode::BAD_REQUEST, "invalid_sync_window", e.message)
                    }
                    SyncRefErrorCode::Busy => {
                        BackendError::new(StatusCode::TOO_MANY_REQUESTS, "sync_busy", e.message)
                            .retryable()
                    }
                    SyncRefErrorCode::DecodeTimeout => BackendError::new(
                        StatusCode::GATEWAY_TIMEOUT,
                        "sync_decode_timeout",
                        e.message,
                    )
                    .retryable(),
                    SyncRefErrorCode::DecodeFailed => BackendError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "sync_discontinuity",
                        e.message,
                    ),
                })?;

            let start_us = req.window_start_avr_us;
            let end_us = req.window_end_avr_us;
            let join_res = tokio::time::timeout(
                Duration::from_secs(SYNC_DECODE_TIMEOUT_SECS),
                tokio::task::spawn_blocking(move || {
                    extract_8k_mono_reference(
                        tap_snapshot,
                        start_us,
                        end_us,
                        applied_hw_delay_us,
                        air_flight_us,
                        &drift_snapshot,
                    )
                }),
            )
            .await;

            let extracted = match join_res {
                Err(_) => {
                    return Err(BackendError::new(
                        StatusCode::GATEWAY_TIMEOUT,
                        "sync_decode_timeout",
                        "Reference audio extraction timed out",
                    )
                    .retryable());
                }
                Ok(Err(join_err)) => {
                    return Err(BackendError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        format!("Reference extraction worker failed: {join_err}"),
                    ));
                }
                Ok(Ok(Err(sync_err))) => {
                    return Err(match sync_err.code {
                        SyncRefErrorCode::InvalidWindow => BackendError::new(
                            StatusCode::BAD_REQUEST,
                            "invalid_sync_window",
                            sync_err.message,
                        ),
                        SyncRefErrorCode::Discontinuity => BackendError::new(
                            StatusCode::CONFLICT,
                            "sync_discontinuity",
                            sync_err.message,
                        ),
                        SyncRefErrorCode::NotArmed => BackendError::new(
                            StatusCode::CONFLICT,
                            "sync_not_armed",
                            sync_err.message,
                        ),
                        SyncRefErrorCode::DecodeTimeout => BackendError::new(
                            StatusCode::GATEWAY_TIMEOUT,
                            "sync_decode_timeout",
                            sync_err.message,
                        )
                        .retryable(),
                        SyncRefErrorCode::Busy => BackendError::new(
                            StatusCode::TOO_MANY_REQUESTS,
                            "sync_busy",
                            sync_err.message,
                        )
                        .retryable(),
                        SyncRefErrorCode::DecodeFailed => BackendError::new(
                            StatusCode::CONFLICT,
                            "sync_discontinuity",
                            sync_err.message,
                        ),
                    });
                }
                Ok(Ok(Ok(ok))) => ok,
            };

            Ok(SyncReferenceResponse {
                pcm_8k_le_i16: extracted.pcm_8k_le_i16,
                ref_start_avr_us: extracted.ref_start_avr_us,
                sample_rate_hz: extracted.sample_rate_hz,
                barrier_seq: extracted.barrier_seq,
                drift_edit_epoch: extracted.drift_edit_epoch,
                applied_hw_delay_us: extracted.applied_hw_delay_us,
                air_flight_us: extracted.air_flight_us,
                output_mode: extracted.output_mode,
                codec_family: extracted.codec_family,
            })
        })
    }

    fn update_room_controls(
        &self,
        req: RoomControlsUpdateRequest,
    ) -> BoxFuture<'_, Result<AvrStatusResponse, BackendError>> {
        Box::pin(async move {
            if let Some(v) = req.master_volume {
                if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                    return Err(BackendError::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_volume",
                        format!("master_volume ({}) must be a finite number in [0.0, 1.0]", v),
                    ));
                }
            }
            if let Some(ref mode) = req.upmix_mode {
                if mode != "native"
                    && mode != "dts_height_upmix"
                    && mode != "all_channel_stereo"
                    && mode != "neural_height"
                {
                    return Err(BackendError::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_upmix_mode",
                        format!("Unsupported upmix_mode '{}'", mode),
                    ));
                }
            }
            if let Some(ref hdmi_mode) = req.hdmi_output_mode {
                if let Err(v) = validate_hdmi_output_mode(hdmi_mode) {
                    return Err(BackendError::new(
                        StatusCode::BAD_REQUEST,
                        v.code,
                        v.message,
                    ));
                }
            }
            if let Some(ref step) = req.cec_step {
                self.dispatch_cec_step(step).await?;
            }

            let has_discrete_change = req.muted.is_some()
                || req.eq_bypass.is_some()
                || req.upmix_mode.is_some()
                || req.hdmi_output_mode.is_some();
            let has_any_change = has_discrete_change || req.master_volume.is_some();

            if has_any_change {
                let (vol, muted, eq_bypass, upmix, hdmi_mode_str, record) = {
                    let mut g = self.inner.lock().await;
                    if req.master_volume.is_some() || req.muted.is_some() {
                        let target_vol = req.master_volume.unwrap_or(g.master_volume);
                        let target_muted = req.muted.unwrap_or(g.muted);
                        let (v, m) = g.dsp.set_volume(target_vol, target_muted);
                        g.master_volume = v;
                        g.muted = m;
                        self.live_control.set_volume(v, m);
                        if m
                            && self.effective_volume_control(&g) == VolumeControlMode::HardwareFixed
                            && self.is_bitstream_active_locked(&g)
                        {
                            if let Some(ref s) = g.active_session {
                                s.force_fallback_flag
                                    .store(true, std::sync::atomic::Ordering::Release);
                            }
                        }
                    }
                    if let Some(bypass) = req.eq_bypass {
                        g.dsp.set_eq_bypass(bypass);
                        self.live_control.set_eq_bypass(bypass);
                    }
                    if let Some(mode) = req.upmix_mode {
                        let parsed = UpmixMode::from_str_name(&mode);
                        g.upmix_mode = mode;
                        g.dsp.set_upmix_mode(parsed);
                        self.live_control.set_upmix_mode(parsed);
                    }
                    if let Some(ref hdmi_mode) = req.hdmi_output_mode {
                        g.hdmi_output_mode = HdmiOutputPolicy::from_str_name(hdmi_mode);
                    }
                    let rec = self.snapshot_record(&g);
                    (
                        g.master_volume,
                        g.muted,
                        g.dsp.eq_bypass(),
                        g.upmix_mode.clone(),
                        g.hdmi_output_mode.as_str().to_string(),
                        rec,
                    )
                };

                if has_discrete_change {
                    self.persist_room_record(record).await;
                } else {
                    self.shared.enqueue_debounced_room_save(record);
                }

                self.broadcast(
                    "room.state_changed",
                    None,
                    serde_json::to_value(RoomStateChangedPayload {
                        master_volume: vol,
                        muted,
                        eq_bypass,
                        upmix_mode: upmix,
                        hdmi_output_mode: hdmi_mode_str,
                    })
                    .unwrap_or_else(|_| json!({})),
                );
            }

            Ok(self.status().await)
        })
    }

    fn play_chime(&self, req: CalibrationChimeRequest) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            let (room_profile, target_role, has_local_alsa, has_network_speakers) = {
                let g = self.inner.lock().await;
                if g.active_session.is_some() {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_busy",
                        "Stop active cinema playback before running speaker chime calibration",
                    ));
                }
                if g.active_sweep.is_some() {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "calibration_in_progress",
                        "Calibration sweep is currently in progress",
                    ));
                }
                let Some(role) = resolve_target_role(&g.room_profile, &req.role, false) else {
                    return Err(BackendError::new(
                        StatusCode::NOT_FOUND,
                        "speaker_not_found",
                        format!("No speaker configured for role '{}'", req.role),
                    ));
                };
                (
                    g.room_profile.clone(),
                    role,
                    !g.local_alsa_outputs.is_empty(),
                    !g.ws_endpoints.is_empty() || !g.noise_client_ids.is_empty(),
                )
            };

            let freshly_connected = self.ensure_outputs_connected_for_calibration().await?;

            let is_lfe_target = target_role.to_ascii_uppercase().starts_with("LFE");
            let samples = if is_lfe_target && req.signal.starts_with("pink_noise") {
                generate_lfe_pink_noise_signal(BUS_SAMPLE_RATE_HZ, req.duration_ms, req.gain_dbfs)
            } else if is_lfe_target {
                generate_lfe_chime_signal(BUS_SAMPLE_RATE_HZ, req.duration_ms, req.gain_dbfs)
            } else if req.signal == "pink_noise_bandlimited" {
                generate_bandlimited_pink_noise_signal(
                    BUS_SAMPLE_RATE_HZ,
                    req.duration_ms,
                    req.gain_dbfs,
                )
            } else if req.signal.starts_with("pink_noise") {
                generate_pink_noise_signal(BUS_SAMPLE_RATE_HZ, req.duration_ms, req.gain_dbfs)
            } else {
                generate_chime_signal(BUS_SAMPLE_RATE_HZ, req.duration_ms, req.gain_dbfs)
            };
            // Cold HDMI soundbars/AVRs require ~2.0 s of active non-zero LPCM clocking to unmute
            // their digital zero-detect noise gate; once warm, play immediately (~60 ms for local).
            let default_lead_in_ms = if freshly_connected && has_local_alsa {
                2_000
            } else {
                0
            };
            let lead_in_ms = req.lead_in_ms.unwrap_or(default_lead_in_ms).min(5_000);
            let lead_in_us = (lead_in_ms as i64) * 1_000;
            let base_lead_us = if has_network_speakers {
                CALIBRATION_LEAD_US
            } else {
                60_000
            };
            let timeline_start_us = clock_boottime_us() + base_lead_us;
            let start_us = timeline_start_us.saturating_add(lead_in_us);
            let end_us = start_us + (req.duration_ms as i64) * 1_000;

            let mut signals = Vec::with_capacity(3);
            if lead_in_ms > 0 && has_local_alsa {
                let dither = generate_hdmi_wakeup_dither(BUS_SAMPLE_RATE_HZ, lead_in_ms);
                let wake_fl = resolve_target_role(&room_profile, "FL", false);
                let wake_fr = resolve_target_role(&room_profile, "FR", false);
                if let Some(fl) = wake_fl {
                    signals.push(TimedRoleSignal {
                        role: fl,
                        start_avr_us: timeline_start_us,
                        samples: dither.clone(),
                    });
                    if let Some(fr) = wake_fr {
                        signals.push(TimedRoleSignal {
                            role: fr,
                            start_avr_us: timeline_start_us,
                            samples: dither,
                        });
                    }
                } else {
                    signals.push(TimedRoleSignal {
                        role: target_role.clone(),
                        start_avr_us: timeline_start_us,
                        samples: dither,
                    });
                }
            }
            signals.push(TimedRoleSignal {
                role: target_role,
                start_avr_us: start_us,
                samples,
            });
            self.spawn_calibration_audio(
                room_profile,
                signals,
                timeline_start_us,
                end_us,
                true,
                true,
            )
            .await;
            Ok(())
        })
    }

    fn play_center_snap(
        &self,
        req: CalibrationCenterSnapPayload,
    ) -> BoxFuture<'_, Result<CalibrationCenterSnapOkPayload, BackendError>> {
        Box::pin(async move {
            let (room_profile, target_role, has_active_session, has_local_alsa) = {
                let g = self.inner.lock().await;
                if self.is_bitstream_active_locked(&g) {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_busy",
                        "Stop active HDMI bitstream playback before running speaker calibration",
                    ));
                }
                let role = resolve_target_role(&g.room_profile, "FC", true)
                    .unwrap_or_else(|| "FC".to_string());
                (
                    g.room_profile.clone(),
                    role,
                    g.active_session.is_some(),
                    !g.local_alsa_outputs.is_empty(),
                )
            };

            let freshly_connected = self.ensure_outputs_connected_for_calibration().await?;
            let timeline_start_us = clock_boottime_us()
                + if freshly_connected {
                    CALIBRATION_LEAD_US
                } else {
                    250_000
                };
            let hdmi_wake_us = if freshly_connected && has_local_alsa {
                1_500_000
            } else {
                0
            };
            let scheduled = timeline_start_us.saturating_add(hdmi_wake_us);
            let end_us = scheduled + (req.duration_ms as i64) * 1_000;
            let samples =
                generate_chime_signal(BUS_SAMPLE_RATE_HZ, req.duration_ms, req.gain_dbfs);

            self.spawn_calibration_audio(
                room_profile,
                vec![TimedRoleSignal {
                    role: target_role,
                    start_avr_us: scheduled,
                    samples,
                }],
                timeline_start_us,
                end_us,
                !has_active_session,
                !has_active_session,
            )
            .await;

            Ok(CalibrationCenterSnapOkPayload {
                scheduled_avr_us: scheduled,
            })
        })
    }

    fn play_lip_sync_chirp(
        &self,
        req: CalibrationLipSyncChirpPayload,
    ) -> BoxFuture<'_, Result<CalibrationLipSyncChirpOkPayload, BackendError>> {
        Box::pin(async move {
            let (room_profile, has_active_session) = {
                let g = self.inner.lock().await;
                if g.active_sweep.is_some() {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "calibration_busy",
                        "Another calibration sweep is already active",
                    ));
                }
                if self.is_bitstream_active_locked(&g) {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_busy",
                        "Stop active HDMI bitstream playback before running lip-sync auto-calibration",
                    ));
                }
                if g.active_session.is_some() && req.bypass_hw_delay {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_active",
                        "Stop active cinema playback before running lip-sync auto-calibration",
                    ));
                }
                (g.room_profile.clone(), g.active_session.is_some())
            };
            self.ensure_outputs_connected_for_calibration().await?;

            let now_us = clock_boottime_us();
            let requested_lead_in_ms = req
                .lead_in_ms
                .or(if req.bypass_hw_delay { Some(1_500) } else { None })
                .unwrap_or(0)
                .min(10_000);
            let silence_lead_us = (requested_lead_in_ms as i64) * 1_000;
            let timeline_base_us = now_us + CALIBRATION_LEAD_US;
            let first_us = req
                .start_avr_us
                .max(timeline_base_us.saturating_add(silence_lead_us));
            let chirp =
                generate_lipsync_chirp_signal(BUS_SAMPLE_RATE_HZ, &req.mode, req.gain_dbfs);
            let target_roles: Vec<String> = req
                .roles
                .iter()
                .filter_map(|r| resolve_target_role(&room_profile, r, true))
                .collect();
            if target_roles.is_empty() {
                return Err(BackendError::new(
                    StatusCode::NOT_FOUND,
                    "speaker_not_found",
                    "No matching speakers configured for lip_sync_chirp",
                ));
            }

            let mut scheduled_avr_us = Vec::with_capacity(req.repeat_count as usize);
            let mut signals = Vec::new();
            let mut timeline_start_us = if silence_lead_us > 0 {
                first_us.saturating_sub(silence_lead_us).max(timeline_base_us)
            } else {
                first_us
            };
            let interval_us = (req.interval_ms as i64) * 1_000;
            for idx in 0..req.repeat_count {
                let t_us = first_us + (idx as i64) * interval_us;
                scheduled_avr_us.push(t_us);
                for role in &target_roles {
                    let hw_comp_us = if req.bypass_hw_delay {
                        0
                    } else {
                        room_profile
                            .speakers
                            .iter()
                            .find(|sp| sp.role.eq_ignore_ascii_case(role))
                            .map(|sp| sp.fixed_hw_delay_us.clamp(0, 500_000))
                            .unwrap_or(0)
                    };
                    let emit_at_us = t_us.saturating_sub(hw_comp_us);
                    timeline_start_us = timeline_start_us.min(emit_at_us);
                    signals.push(TimedRoleSignal {
                        role: role.clone(),
                        start_avr_us: emit_at_us,
                        samples: chirp.clone(),
                    });
                }
            }
            let timeline_end_us = scheduled_avr_us.last().copied().unwrap_or(first_us) + 45_000;
            self.spawn_calibration_audio(
                room_profile,
                signals,
                timeline_start_us,
                timeline_end_us,
                !has_active_session,
                !has_active_session,
            )
            .await;

            Ok(CalibrationLipSyncChirpOkPayload { scheduled_avr_us })
        })
    }

    fn start_sweep(
        &self,
        req: CalibrationSweepStartRequest,
    ) -> BoxFuture<'_, Result<CalibrationSweepStartResponse, BackendError>> {
        Box::pin(async move {
            {
                let g = self.inner.lock().await;
                if g.active_sweep.is_some() {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "calibration_in_progress",
                        "Another calibration sweep is already active",
                    ));
                }
            }
            self.ensure_outputs_connected_for_calibration().await?;

            let (plan, resp, room_profile) = {
                let mut g = self.inner.lock().await;
                if self.is_bitstream_active_locked(&g) {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_busy",
                        "Stop active HDMI bitstream playback before starting room sweep calibration",
                    ));
                }
                if g.active_sweep.is_some() {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "calibration_in_progress",
                        "Another calibration sweep is already active",
                    ));
                }
                let (plan, resp) = build_sweep_plan(&req, clock_boottime_us())
                    .map_err(|(code, msg)| BackendError::new(StatusCode::BAD_REQUEST, code, msg))?;
                g.active_sweep = Some(plan.clone());
                (plan, resp, g.room_profile.clone())
            };

            let sweep_signals = build_sweep_signals(&plan);
            let tend_end_us =
                plan.tend_ref_avr_us + (REF_CHIRP_DURATION_S * 1_000_000.0).round() as i64;
            self.spawn_calibration_audio(
                room_profile,
                sweep_signals,
                plan.t0_ref_avr_us,
                tend_end_us,
                true,
                true,
            )
            .await;

            Ok(resp)
        })
    }

    fn abort_sweep(
        &self,
        sweep_id: String,
    ) -> BoxFuture<'_, Result<CalibrationSweepAbortResponse, BackendError>> {
        Box::pin(async move {
            let (aborted, should_disconnect) = {
                let mut g = self.inner.lock().await;
                let aborted = g
                    .active_sweep
                    .as_ref()
                    .is_some_and(|s| s.sweep_id == sweep_id);
                if aborted {
                    g.active_sweep = None;
                    if let Some((_, cal)) = g.active_calibration_playback.take() {
                        cal.cancel();
                    }
                    g.sendspin.stream_clear_all();
                    self.live_hub.broadcast_stream_clear();
                }
                (aborted, aborted && g.active_session.is_none())
            };
            if should_disconnect {
                self.disconnect_all_outputs().await;
            }
            Ok(CalibrationSweepAbortResponse { aborted })
        })
    }

    fn upload_sweep(
        &self,
        files: UploadedSweepFiles,
    ) -> BoxFuture<'_, Result<CalibrationSweepUploadResponse, BackendError>> {
        Box::pin(async move {
            let (plan, existing_draft) = {
                let mut g = self.inner.lock().await;
                let Some(plan) = g.active_sweep.take() else {
                    return Err(BackendError::new(
                        StatusCode::NOT_FOUND,
                        "sweep_not_found",
                        "No active sweep matching sweep_id",
                    ));
                };
                if plan.sweep_id != files.sweep_id {
                    g.active_sweep = Some(plan);
                    return Err(BackendError::new(
                        StatusCode::NOT_FOUND,
                        "sweep_not_found",
                        "sweep_id mismatch",
                    ));
                }
                let draft = g
                    .tier2_draft
                    .as_ref()
                    .filter(|d| d.calibration_id == plan.calibration_id)
                    .cloned();
                (plan, draft)
            };

            let reader = hound::WavReader::open(&files.wav_path).map_err(|e| {
                BackendError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_wav",
                    format!("Failed to decode uploaded sweep WAV: {e}"),
                )
            })?;
            let spec = reader.spec();
            let samples: Vec<f32> = match spec.sample_format {
                hound::SampleFormat::Float => reader
                    .into_samples::<f32>()
                    .filter_map(Result::ok)
                    .collect(),
                hound::SampleFormat::Int => {
                    let scale = (1_i64 << (spec.bits_per_sample.saturating_sub(1))) as f32;
                    reader
                        .into_samples::<i32>()
                        .filter_map(Result::ok)
                        .map(|s| s as f32 / scale)
                        .collect()
                }
            };

            let (resp, draft) = solve_tier2_sweep(
                &plan,
                &samples,
                files.umik_cal_txt.as_deref(),
                existing_draft.as_ref(),
            )
            .map_err(|(code, msg)| BackendError::new(StatusCode::UNPROCESSABLE_ENTITY, code, msg))?;

            let mut g = self.inner.lock().await;
            g.draft_eq_profile = Some(draft.eq_profile.clone());
            g.tier2_draft = Some(draft);
            Ok(resp)
        })
    }

    fn upload_bundle(
        &self,
        bundle: UploadedBundleFiles,
    ) -> BoxFuture<'_, Result<CalibrationBundleResponse, BackendError>> {
        Box::pin(async move {
            let imported = import_camilladsp_bundle(&bundle.config_yaml, &bundle.fir_wavs)
                .map_err(|(code, msg)| {
                    let status = if code == "payload_too_large" {
                        StatusCode::PAYLOAD_TOO_LARGE
                    } else if code == "calibration_delay_exceeded" {
                        StatusCode::UNPROCESSABLE_ENTITY
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    BackendError::new(status, code, msg)
                })?;
            let mut g = self.inner.lock().await;
            g.draft_eq_profile = Some(imported.profile);
            Ok(imported.response)
        })
    }

    fn apply_calibration(
        &self,
        req: CalibrationApplyRequest,
    ) -> BoxFuture<'_, Result<CalibrationApplyResponse, BackendError>> {
        Box::pin(async move {
            let (resp, record) = {
                let mut g = self.inner.lock().await;
                let Some(draft) = g.draft_eq_profile.take() else {
                    return Err(BackendError::new(
                        StatusCode::NOT_FOUND,
                        "calibration_not_found",
                        "No staged calibration draft to apply",
                    ));
                };
                if draft.calibration_id != req.calibration_id {
                    g.draft_eq_profile = Some(draft);
                    return Err(BackendError::new(
                        StatusCode::NOT_FOUND,
                        "calibration_not_found",
                        "calibration_id does not match staged draft",
                    ));
                }
                let mut prev = std::mem::replace(&mut g.active_eq_profile, draft.clone());
                // Preserve pre-apply authoritative RoomSpeakerConfig trims on the backup EQ profile
                // so revert_calibration restores them cleanly even across server restarts.
                for sp in &g.room_profile.speakers {
                    let key = sp.role.to_ascii_uppercase();
                    prev.channels
                        .entry(key.clone())
                        .or_insert_with(|| crate::dsp::ChannelEqConfig {
                            role: key,
                            biquads: Vec::new(),
                            fir_taps: Vec::new(),
                            trim_db: sp.trim_db,
                            polarity_invert: sp.polarity_invert,
                            room_geom_delay_us: sp.room_geom_delay_us,
                        })
                        .trim_db = sp.trim_db;
                }
                // Copy EQ-derived channel trims into authoritative RoomSpeakerConfig.trim_db.
                let mut profile_changed = false;
                for sp in &mut g.room_profile.speakers {
                    if let Some(ch_eq) = draft.channels.get(&sp.role.to_ascii_uppercase()) {
                        if ch_eq.trim_db.is_finite() {
                            let next_trim = ch_eq.trim_db.clamp(-24.0, 12.0);
                            if (sp.trim_db - next_trim).abs() > 1e-6 {
                                sp.trim_db = next_trim;
                                profile_changed = true;
                            }
                        }
                    }
                }
                if profile_changed {
                    g.room_profile.room_profile_version += 1;
                }
                if let Err(e) = self
                    .shared
                    .storage
                    .save_room_backup_eq_profile(&self.room_id, &prev)
                {
                    warn!("Failed persisting backup EQ profile for {}: {}", self.room_id, e);
                }
                if let Err(e) = self
                    .shared
                    .storage
                    .save_room_active_eq_profile(&self.room_id, &draft)
                {
                    warn!("Failed persisting active EQ profile for {}: {}", self.room_id, e);
                }
                g.backup_eq_profile = Some(prev);
                let room_prof = g.room_profile.clone();
                g.dsp.swap_eq_profile(&room_prof, draft);
                let delay_us = g.dsp.dsp_group_delay_us();
                let rec = if profile_changed {
                    Some(self.snapshot_record(&g))
                } else {
                    None
                };
                (
                    CalibrationApplyResponse {
                        active_calibration_id: g.active_eq_profile.calibration_id.clone(),
                        dsp_group_delay_us: delay_us,
                    },
                    rec,
                )
            };
            if let Some(rec) = record {
                self.persist_room_record(rec).await;
            }
            Ok(resp)
        })
    }

    fn revert_calibration(&self) -> BoxFuture<'_, Result<CalibrationRevertResponse, BackendError>> {
        Box::pin(async move {
            let (resp, record) = {
                let mut g = self.inner.lock().await;
                let prev = g.backup_eq_profile.take().unwrap_or_default();
                let mut profile_changed = false;
                for sp in &mut g.room_profile.speakers {
                    let next_trim = prev
                        .channels
                        .get(&sp.role.to_ascii_uppercase())
                        .map(|c| c.trim_db)
                        .filter(|v| v.is_finite())
                        .unwrap_or(0.0)
                        .clamp(-24.0, 12.0);
                    if (sp.trim_db - next_trim).abs() > 1e-6 {
                        sp.trim_db = next_trim;
                        profile_changed = true;
                    }
                }
                if profile_changed {
                    g.room_profile.room_profile_version += 1;
                }
                g.active_eq_profile = prev.clone();
                if let Err(e) = self
                    .shared
                    .storage
                    .save_room_active_eq_profile(&self.room_id, &prev)
                {
                    warn!("Failed persisting reverted EQ profile for {}: {}", self.room_id, e);
                }
                let room_prof = g.room_profile.clone();
                g.dsp.swap_eq_profile(&room_prof, prev);
                let delay_us = g.dsp.dsp_group_delay_us();
                let rec = if profile_changed {
                    Some(self.snapshot_record(&g))
                } else {
                    None
                };
                (
                    CalibrationRevertResponse {
                        active_calibration_id: g.active_eq_profile.calibration_id.clone(),
                        dsp_group_delay_us: delay_us,
                    },
                    rec,
                )
            };
            if let Some(rec) = record {
                self.persist_room_record(rec).await;
            }
            Ok(resp)
        })
    }

    fn list_speakers(&self) -> BoxFuture<'_, Result<SpeakersListResponse, BackendError>> {
        Box::pin(async move {
            let keys = self.shared.keys.read().await.clone();
            let g = self.inner.lock().await;
            let paired = Self::build_paired_speaker_infos(&g, &keys);
            Ok(SpeakersListResponse {
                layout: g.room_profile.layout.clone(),
                room_profile_version: g.room_profile.room_profile_version,
                paired,
            })
        })
    }

    fn discover_speakers(&self) -> BoxFuture<'_, Result<SpeakersDiscoverResponse, BackendError>> {
        Box::pin(async move {
            let mut discovered =
                discover_lan_sendspin_speakers(1_800, &self.shared.ssrf_policy).await;
            let keys = self.shared.keys.read().await.clone();
            let g = self.inner.lock().await;
            let paired = Self::build_paired_speaker_infos(&g, &keys);
            for d in &mut discovered {
                if let Some(p) = paired.iter().find(|p| {
                    p.client_id.eq_ignore_ascii_case(&d.client_id)
                        || p.ws_url
                            .as_deref()
                            .is_some_and(|u| u.eq_ignore_ascii_case(&d.ws_url))
                }) {
                    d.already_paired = true;
                    d.assigned_roles = p.roles.clone();
                }
            }
            Ok(SpeakersDiscoverResponse { discovered, paired })
        })
    }

    fn pair_speaker(
        &self,
        req: SpeakerPairRequest,
    ) -> BoxFuture<'_, Result<SpeakerPairResponse, BackendError>> {
        Box::pin(async move {
            let ws_url = req.ws_url.trim().to_string();
            if !ws_url.starts_with("mdns://") {
                validate_ws_target_url(&ws_url, &self.shared.ssrf_policy)
                    .await
                    .map_err(|msg| {
                        BackendError::new(StatusCode::BAD_REQUEST, "url_rejected", msg)
                    })?;
            }
            let client_id = req.client_id.trim().to_string();
            let name = req
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&client_id)
                .to_string();
            let roles: Vec<String> = req
                .roles
                .into_iter()
                .map(|r| r.trim().to_ascii_uppercase())
                .filter(|r| !r.is_empty())
                .collect();
            let fixed_hw_delay_us = req
                .fixed_hw_delay_us
                .unwrap_or(DEFAULT_WS_FIXED_HW_DELAY_US);
            let coord_override = req
                .coord_m
                .as_ref()
                .filter(|c| c.len() == 3)
                .map(|c| [c[0], c[1], c[2]]);

            let ep = SendspinWsEndpointConfig {
                client_id: client_id.clone(),
                name: name.clone(),
                ws_url: ws_url.clone(),
                roles: roles.clone(),
                fixed_hw_delay_us,
            };

            // Keep sendspin_keys.json mirrored for default/CLI compatibility
            let keys_snapshot = {
                let mut k_guard = self.shared.keys.write().await;
                k_guard.ws_endpoints.retain(|e| e.client_id != ep.client_id);
                k_guard.ws_endpoints.push(ep.clone());
                let _ = self.shared.storage.save_sendspin_keys(&k_guard);
                k_guard.clone()
            };

            let (paired_info, updated_profile, record) = {
                let mut g = self.inner.lock().await;
                if let Some((_, cal)) = g.active_calibration_playback.take() {
                    cal.cancel();
                }
                g.ws_endpoints.retain(|e| e.client_id != ep.client_id);
                g.ws_endpoints.push(ep.clone());
                update_room_profile_for_endpoint(
                    &mut g.room_profile,
                    &ep.client_id,
                    &ep.roles,
                    "wifi_sendspin_ws",
                    ep.fixed_hw_delay_us,
                    coord_override,
                );
                let names = Self::build_provisioned_names(
                    &keys_snapshot,
                    &g.ws_endpoints,
                    &g.local_alsa_outputs,
                    &g.noise_client_ids,
                );
                let speakers_clone = g.room_profile.speakers.clone();
                g.sendspin.sync_from_room_profile(&speakers_clone, &names);
                let prof_clone = g.room_profile.clone();
                let eq_clone = g.active_eq_profile.clone();
                g.dsp.swap_eq_profile(&prof_clone, eq_clone);
                let paired_info = PairedSpeakerEndpointInfo {
                    client_id: ep.client_id.clone(),
                    name: ep.name.clone(),
                    ws_url: Some(ep.ws_url.clone()),
                    transport_tier: "wifi_sendspin_ws".to_string(),
                    roles: ep.roles.clone(),
                    fixed_hw_delay_us: ep.fixed_hw_delay_us,
                    online: g
                        .sendspin
                        .endpoint(&ep.client_id)
                        .map(|e| e.online)
                        .unwrap_or(false),
                };
                let rec = self.snapshot_record(&g);
                (paired_info, prof_clone, rec)
            };

            self.persist_room_record(record).await;
            if self.inner.lock().await.active_session.is_none() {
                self.disconnect_all_outputs().await;
            }

            info!(
                "Paired WS speaker in room={}: client_id={} roles={:?} layout={}",
                self.room_id, paired_info.client_id, paired_info.roles, updated_profile.layout
            );
            self.broadcast(
                "room.profile_updated",
                None,
                serde_json::to_value(RoomProfileUpdatedPayload {
                    room_profile_version: updated_profile.room_profile_version,
                    layout: updated_profile.layout.clone(),
                })
                .unwrap_or_else(|_| json!({})),
            );
            Ok(SpeakerPairResponse {
                paired: paired_info,
                room_profile: updated_profile,
            })
        })
    }

    fn pair_local_output(
        &self,
        req: LocalOutputPairRequest,
    ) -> BoxFuture<'_, Result<SpeakerPairResponse, BackendError>> {
        Box::pin(async move {
            let device_id = req.device_id.trim().to_string();
            let slug: String = device_id
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let client_id = req
                .client_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("local-alsa-{}-{}", self.room_id, slug));
            let name = req
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("Local ALSA ({device_id})"));
            let roles: Vec<String> = req
                .roles
                .into_iter()
                .map(|r| r.trim().to_ascii_uppercase())
                .filter(|r| !r.is_empty())
                .collect();
            let fixed_hw_delay_us = req
                .fixed_hw_delay_us
                .unwrap_or(DEFAULT_LOCAL_ALSA_HW_DELAY_US);

            let keys_snapshot = self.shared.keys.read().await.clone();
            let (paired_info, updated_profile, record, local_snapshot) = {
                let mut g = self.inner.lock().await;
                if let Some((_, cal)) = g.active_calibration_playback.take() {
                    cal.cancel();
                }
                let prev_loc = g
                    .local_alsa_outputs
                    .iter()
                    .find(|l| l.client_id == client_id || l.device_id == device_id)
                    .cloned();
                let cfg = LocalAlsaOutputConfig {
                    client_id: client_id.clone(),
                    name: name.clone(),
                    device_id: device_id.clone(),
                    roles: roles.clone(),
                    fixed_hw_delay_us,
                    bitstream_hw_delay_offset_us: req
                        .bitstream_hw_delay_offset_us
                        .unwrap_or_else(|| {
                            prev_loc
                                .as_ref()
                                .map(|p| p.bitstream_hw_delay_offset_us)
                                .unwrap_or(0)
                        }),
                    bitstream_preroll_ms: req.bitstream_preroll_ms.unwrap_or_else(|| {
                        prev_loc
                            .as_ref()
                            .map(|p| p.bitstream_preroll_ms)
                            .unwrap_or_else(crate::local_alsa::default_bitstream_preroll_ms)
                    }),
                    cec_device: match req.cec_device.as_deref() {
                        Some(raw) => {
                            let t = raw.trim();
                            if t.is_empty() {
                                None
                            } else {
                                Some(t.to_string())
                            }
                        }
                        None => prev_loc.as_ref().and_then(|p| p.cec_device.clone()),
                    },
                    last_eld_monitor_name: prev_loc.and_then(|p| p.last_eld_monitor_name),
                };
                g.local_alsa_outputs
                    .retain(|l| l.client_id != cfg.client_id && l.device_id != cfg.device_id);
                g.local_alsa_outputs.push(cfg.clone());
                update_room_profile_for_endpoint(
                    &mut g.room_profile,
                    &cfg.client_id,
                    &cfg.roles,
                    "local_alsa_multich",
                    cfg.fixed_hw_delay_us,
                    None,
                );
                let names = Self::build_provisioned_names(
                    &keys_snapshot,
                    &g.ws_endpoints,
                    &g.local_alsa_outputs,
                    &g.noise_client_ids,
                );
                let speakers_clone = g.room_profile.speakers.clone();
                g.sendspin.sync_from_room_profile(&speakers_clone, &names);
                let prof_clone = g.room_profile.clone();
                let eq_clone = g.active_eq_profile.clone();
                g.dsp.swap_eq_profile(&prof_clone, eq_clone);
                let paired_info = PairedSpeakerEndpointInfo {
                    client_id: cfg.client_id.clone(),
                    name: cfg.name.clone(),
                    ws_url: Some(format!("alsa://{}", cfg.device_id)),
                    transport_tier: "local_alsa_multich".to_string(),
                    roles: cfg.roles.clone(),
                    fixed_hw_delay_us: cfg.fixed_hw_delay_us,
                    online: g
                        .sendspin
                        .endpoint(&cfg.client_id)
                        .map(|e| e.online)
                        .unwrap_or(false),
                };
                let rec = self.snapshot_record(&g);
                let local_snap = g.local_alsa_outputs.clone();
                (paired_info, prof_clone, rec, local_snap)
            };

            self.refresh_cec_bridge_with_outputs(&local_snapshot);
            self.persist_room_record(record).await;
            if self.inner.lock().await.active_session.is_none() {
                self.disconnect_all_outputs().await;
            }
            info!(
                "Paired local ALSA output in room={}: client_id={} device={} roles={:?} layout={}",
                self.room_id, paired_info.client_id, device_id, paired_info.roles, updated_profile.layout
            );
            self.broadcast(
                "room.profile_updated",
                None,
                serde_json::to_value(RoomProfileUpdatedPayload {
                    room_profile_version: updated_profile.room_profile_version,
                    layout: updated_profile.layout.clone(),
                })
                .unwrap_or_else(|_| json!({})),
            );
            Ok(SpeakerPairResponse {
                paired: paired_info,
                room_profile: updated_profile,
            })
        })
    }

    fn provision_noise_endpoint(
        &self,
        req: NoiseEndpointProvisionRequest,
    ) -> BoxFuture<'_, Result<NoiseEndpointProvisionResponse, BackendError>> {
        Box::pin(async move {
            let client_id = req.client_id.trim().to_string();
            let name = req
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&client_id)
                .to_string();
            let roles: Vec<String> = req
                .roles
                .into_iter()
                .map(|r| r.trim().to_ascii_uppercase())
                .filter(|r| !r.is_empty())
                .collect();
            let tier = req
                .transport_tier
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("wifi_esp32_noise")
                .to_string();
            let fixed_hw_delay_us = req.fixed_hw_delay_us.unwrap_or(15_000);

            let psk_config = self
                .shared
                .storage
                .generate_endpoint_psk(&client_id, roles.clone(), &tier, fixed_hw_delay_us)
                .map_err(|e| {
                    BackendError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        format!("Failed generating Noise PSK: {e}"),
                    )
                })?;

            let keys_snapshot = {
                let reloaded = self
                    .shared
                    .storage
                    .load_or_init_sendspin_keys()
                    .map_err(|e| {
                        BackendError::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "internal_error",
                            format!("Failed reloading Sendspin keys: {e}"),
                        )
                    })?;
                let mut k_guard = self.shared.keys.write().await;
                *k_guard = reloaded.clone();
                reloaded
            };

            let (paired_info, updated_profile, record) = {
                let mut g = self.inner.lock().await;
                if !g.noise_client_ids.iter().any(|c| c == &client_id) {
                    g.noise_client_ids.push(client_id.clone());
                }
                update_room_profile_for_endpoint(
                    &mut g.room_profile,
                    &client_id,
                    &roles,
                    &tier,
                    fixed_hw_delay_us,
                    None,
                );
                let names = Self::build_provisioned_names(
                    &keys_snapshot,
                    &g.ws_endpoints,
                    &g.local_alsa_outputs,
                    &g.noise_client_ids,
                );
                let speakers_clone = g.room_profile.speakers.clone();
                g.sendspin.sync_from_room_profile(&speakers_clone, &names);
                let prof_clone = g.room_profile.clone();
                let eq_clone = g.active_eq_profile.clone();
                g.dsp.swap_eq_profile(&prof_clone, eq_clone);
                let paired_info = PairedSpeakerEndpointInfo {
                    client_id: client_id.clone(),
                    name,
                    ws_url: None,
                    transport_tier: tier,
                    roles,
                    fixed_hw_delay_us,
                    online: g
                        .sendspin
                        .endpoint(&client_id)
                        .map(|e| e.online)
                        .unwrap_or(false),
                };
                let rec = self.snapshot_record(&g);
                (paired_info, prof_clone, rec)
            };

            self.persist_room_record(record).await;
            if let Ok(mut m) = self.shared.noise_hub_map.write() {
                m.insert(paired_info.client_id.clone(), self.live_hub.clone());
            }
            info!(
                "Provisioned Noise KKpsk2 endpoint in room={}: client_id={} roles={:?} layout={}",
                self.room_id, paired_info.client_id, paired_info.roles, updated_profile.layout
            );
            self.broadcast(
                "room.profile_updated",
                None,
                serde_json::to_value(RoomProfileUpdatedPayload {
                    room_profile_version: updated_profile.room_profile_version,
                    layout: updated_profile.layout.clone(),
                })
                .unwrap_or_else(|_| json!({})),
            );
            Ok(NoiseEndpointProvisionResponse {
                paired: paired_info,
                psk_config,
                room_profile: updated_profile,
            })
        })
    }

    fn unpair_speaker(
        &self,
        client_id: String,
    ) -> BoxFuture<'_, Result<SpeakerUnpairResponse, BackendError>> {
        Box::pin(async move {
            let cid = client_id.trim().to_string();
            if cid.is_empty() {
                return Err(BackendError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "client_id must not be blank",
                ));
            }

            let keys_snapshot = self.shared.keys.read().await.clone();
            let (removed, updated_profile, record, local_snapshot) = {
                let mut g = self.inner.lock().await;
                if let Some((_, cal)) = g.active_calibration_playback.take() {
                    cal.cancel();
                }
                let b_ws = g.ws_endpoints.len();
                let b_loc = g.local_alsa_outputs.len();
                let b_noise = g.noise_client_ids.len();
                let b_spk = g.room_profile.speakers.len();
                g.ws_endpoints.retain(|e| e.client_id != cid);
                g.local_alsa_outputs.retain(|l| l.client_id != cid);
                g.noise_client_ids.retain(|n| n != &cid);
                g.room_profile.speakers.retain(|s| s.client_id != cid);
                let removed = g.ws_endpoints.len() != b_ws
                    || g.local_alsa_outputs.len() != b_loc
                    || g.noise_client_ids.len() != b_noise
                    || g.room_profile.speakers.len() != b_spk;
                if removed {
                    g.room_profile.layout = infer_layout_from_speakers(&g.room_profile.speakers);
                    let has_front = g.room_profile.speakers.iter().any(|s| {
                        s.role.eq_ignore_ascii_case("FL") || s.role.eq_ignore_ascii_case("STEREO_L")
                    }) && g.room_profile.speakers.iter().any(|s| {
                        s.role.eq_ignore_ascii_case("FR") || s.role.eq_ignore_ascii_case("STEREO_R")
                    });
                    if !has_front {
                        g.room_profile.lcr_screen_plane = None;
                    }
                    g.room_profile.room_profile_version += 1;
                    let names = Self::build_provisioned_names(
                        &keys_snapshot,
                        &g.ws_endpoints,
                        &g.local_alsa_outputs,
                        &g.noise_client_ids,
                    );
                    let speakers_clone = g.room_profile.speakers.clone();
                    g.sendspin.sync_from_room_profile(&speakers_clone, &names);
                    let prof_clone = g.room_profile.clone();
                    let eq_clone = g.active_eq_profile.clone();
                    g.dsp.swap_eq_profile(&prof_clone, eq_clone);
                }
                let prof = g.room_profile.clone();
                let rec = self.snapshot_record(&g);
                let local_snap = g.local_alsa_outputs.clone();
                (removed, prof, rec, local_snap)
            };

            if removed {
                self.refresh_cec_bridge_with_outputs(&local_snapshot);
                self.persist_room_record(record).await;
                if let Ok(mut m) = self.shared.noise_hub_map.write() {
                    m.remove(&cid);
                }
                if self.inner.lock().await.active_session.is_none() {
                    self.disconnect_all_outputs().await;
                }
                self.broadcast(
                    "room.profile_updated",
                    None,
                    serde_json::to_value(RoomProfileUpdatedPayload {
                        room_profile_version: updated_profile.room_profile_version,
                        layout: updated_profile.layout.clone(),
                    })
                    .unwrap_or_else(|_| json!({})),
                );
            }

            Ok(SpeakerUnpairResponse {
                removed,
                client_id: cid,
                room_profile: updated_profile,
            })
        })
    }

    fn probe_speaker_chime(
        &self,
        req: SpeakerProbeChimeRequest,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            if let Some(ref cid) = req.client_id {
                if let Some(owner) = self
                    .shared
                    .claims
                    .is_claimed_by_other(&format!("ws:{cid}"), Some(&self.room_id))
                {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "speaker_busy",
                        format!("Speaker '{}' is currently in use by room '{}'", cid, owner),
                    ));
                }
            }
            let room_name = {
                let mut g = self.inner.lock().await;
                if let Some((_, cal)) = g.active_calibration_playback.take() {
                    cal.cancel();
                }
                g.room_profile.room_name.clone()
            };
            if self.inner.lock().await.active_session.is_none() {
                self.disconnect_all_outputs().await;
            }
            let signal = req.signal.as_deref().unwrap_or("chime");
            let gain_dbfs = req.gain_dbfs.unwrap_or(-24.0);
            let duration_ms = req.duration_ms.unwrap_or(800);
            probe_ws_speaker_chime(
                req.ws_url.trim(),
                req.client_id.as_deref(),
                &self.shared.server_id,
                &room_name,
                signal,
                gain_dbfs,
                duration_ms,
                &self.shared.ssrf_policy,
            )
            .await
            .map_err(|msg| {
                let code = if msg.contains("url_rejected") {
                    "url_rejected"
                } else {
                    "speaker_offline_critical"
                };
                let status = if code == "url_rejected" {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                BackendError::new(status, code, msg)
            })
        })
    }

    fn subscribe_visualizer(
        &self,
    ) -> BoxFuture<'_, Option<tokio::sync::watch::Receiver<Option<Arc<String>>>>> {
        let rx = self.visualizer_handle.subscribe();
        Box::pin(async move { rx })
    }
}

/// Server-level multi-room backend managing all rooms hosted by this `spatialfin-avr` process.
pub struct MultiRoomAvrBackend {
    shared: Arc<SharedServerState>,
    rooms: Arc<RwLock<HashMap<String, Arc<RoomBackend>>>>,
    active_room_id: Arc<RwLock<String>>,
    /// Synchronous lookup table (`noise client_id -> SendspinLiveHub`) for the `:8937` Noise listener.
    noise_hub_map: Arc<std::sync::RwLock<HashMap<String, SendspinLiveHub>>>,
}

impl MultiRoomAvrBackend {
    pub fn new(
        storage: AvrStorage,
        persisted: PersistedAvrState,
        keys: Arc<RwLock<PersistedSendspinKeys>>,
        ssrf_policy: SsrfPolicy,
        sendspin_port: u16,
        env_ws_targets: &[SendspinWsEndpointConfig],
    ) -> std::io::Result<Arc<Self>> {
        Self::new_with_ma(
            storage,
            persisted,
            keys,
            ssrf_policy,
            sendspin_port,
            env_ws_targets,
            None,
        )
    }

    pub fn new_with_ma(
        storage: AvrStorage,
        persisted: PersistedAvrState,
        keys: Arc<RwLock<PersistedSendspinKeys>>,
        ssrf_policy: SsrfPolicy,
        sendspin_port: u16,
        env_ws_targets: &[SendspinWsEndpointConfig],
        music_assistant: Option<MusicAssistantClientConfig>,
    ) -> std::io::Result<Arc<Self>> {
        Self::new_with_ma_state(
            storage,
            persisted,
            keys,
            ssrf_policy,
            sendspin_port,
            env_ws_targets,
            RuntimeMusicAssistantState::from_env(music_assistant),
        )
    }

    pub fn new_with_ma_state(
        storage: AvrStorage,
        mut persisted: PersistedAvrState,
        keys: Arc<RwLock<PersistedSendspinKeys>>,
        ssrf_policy: SsrfPolicy,
        sendspin_port: u16,
        env_ws_targets: &[SendspinWsEndpointConfig],
        music_assistant: RuntimeMusicAssistantState,
    ) -> std::io::Result<Arc<Self>> {
        let keys_snapshot = keys
            .try_read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| storage.load_or_init_sendspin_keys().unwrap());
        storage.ensure_rooms_initialized(&mut persisted, &keys_snapshot, env_ws_targets)?;
        let active_id = if persisted.active_room_id.trim().is_empty() {
            persisted
                .rooms
                .first()
                .map(|r| r.room_id.clone())
                .unwrap_or_else(|| DEFAULT_ROOM_ID.to_string())
        } else {
            persisted.active_room_id.clone()
        };

        let total_room_count = persisted.rooms.len();
        let shared = Arc::new(SharedServerState {
            server_id: persisted.server_id.clone(),
            sendspin_port,
            storage,
            persisted_state: Mutex::new(persisted.clone()),
            pending_room_saves: std::sync::Mutex::new(HashMap::new()),
            save_notify: Arc::new(tokio::sync::Notify::new()),
            keys,
            ssrf_policy,
            claims: Arc::new(ResourceClaimRegistry::default()),
            noise_hub_map: Arc::new(std::sync::RwLock::new(HashMap::new())),
            music_assistant: Arc::new(RwLock::new(music_assistant)),
            disable_eac3_joc: AtomicBool::new(false),
            default_cec_device: std::sync::RwLock::new(None),
            disable_bitstream_edits: std::sync::RwLock::new(String::new()),
            client_bitstream_aware: std::sync::RwLock::new(HashMap::new()),
            total_room_count: std::sync::atomic::AtomicUsize::new(total_room_count),
            rt_handle: std::sync::RwLock::new(tokio::runtime::Handle::try_current().ok()),
        });

        let mut room_map = HashMap::new();
        let mut noise_map = HashMap::new();
        for rec in persisted.rooms {
            let rid = rec.room_id.clone();
            let noise_ids = rec.noise_client_ids.clone();
            let rb = RoomBackend::from_record(rec, shared.clone(), &keys_snapshot);
            for cid in noise_ids {
                noise_map.insert(cid, rb.live_hub.clone());
            }
            room_map.insert(rid, rb);
        }
        if let Ok(mut m) = shared.noise_hub_map.write() {
            *m = noise_map;
        }
        let shared_noise_map = shared.noise_hub_map.clone();

        // Spawn single coalescing flusher for debounced volume drags (500 ms window).
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let weak_shared = Arc::downgrade(&shared);
            let notify = shared.save_notify.clone();
            rt.spawn(async move {
                loop {
                    notify.notified().await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let Some(s) = weak_shared.upgrade() else {
                        break;
                    };
                    s.flush_pending_room_saves().await;
                }
            });
        }

        Ok(Arc::new(Self {
            shared,
            rooms: Arc::new(RwLock::new(room_map)),
            active_room_id: Arc::new(RwLock::new(active_id)),
            noise_hub_map: shared_noise_map,
        }))
    }

    pub fn set_disable_eac3_joc(&self, disable: bool) {
        self.shared
            .disable_eac3_joc
            .store(disable, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn set_rt_handle(&self, handle: tokio::runtime::Handle) {
        if let Ok(mut w) = self.shared.rt_handle.write() {
            *w = Some(handle);
        }
    }

    pub async fn apply_hdmi_runtime_config(
        &self,
        cec_device: Option<PathBuf>,
        disable_bitstream_edits: String,
    ) {
        if let Ok(mut w) = self.shared.default_cec_device.write() {
            *w = cec_device;
        }
        if let Ok(mut w) = self.shared.disable_bitstream_edits.write() {
            *w = disable_bitstream_edits;
        }
        self.refresh_all_room_cec_bridges().await;
    }

    async fn refresh_all_room_cec_bridges(&self) {
        let rooms_snapshot: Vec<Arc<RoomBackend>> = {
            let map = self.rooms.read().await;
            map.values().cloned().collect()
        };
        for rb in rooms_snapshot {
            let local_outputs = {
                let g = rb.inner.lock().await;
                g.local_alsa_outputs.clone()
            };
            rb.refresh_cec_bridge_with_outputs(&local_outputs);
        }
    }

    pub async fn default_room(&self) -> Arc<RoomBackend> {
        let active = self.active_room_id.read().await.clone();
        let map = self.rooms.read().await;
        map.get(&active)
            .cloned()
            .or_else(|| map.values().next().cloned())
            .expect("At least one room must always exist")
    }

    pub async fn get_room(&self, room_id: Option<&str>) -> Result<Arc<RoomBackend>, BackendError> {
        let target_id = match room_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => id.to_string(),
            None => self.active_room_id.read().await.clone(),
        };
        let map = self.rooms.read().await;
        map.get(&target_id).cloned().ok_or_else(|| {
            BackendError::new(
                StatusCode::NOT_FOUND,
                "room_not_found",
                format!("No room found with room_id '{}'", target_id),
            )
        })
    }

    pub fn resolve_noise_hub(&self, client_id: &str) -> Option<SendspinLiveHub> {
        self.noise_hub_map
            .read()
            .ok()
            .and_then(|m| m.get(client_id).cloned())
    }

    pub async fn refresh_noise_hub_map(&self) {
        let rooms_snapshot: Vec<Arc<RoomBackend>> = {
            let map = self.rooms.read().await;
            map.values().cloned().collect()
        };
        let mut next = HashMap::new();
        for rb in rooms_snapshot {
            let g = rb.inner.lock().await;
            for cid in &g.noise_client_ids {
                next.insert(cid.clone(), rb.live_hub.clone());
            }
        }
        if let Ok(mut m) = self.noise_hub_map.write() {
            *m = next;
        }
    }

    pub async fn record_noise_heartbeat(&self, client_id: &str, skew_us: i64) {
        let rooms_snapshot: Vec<Arc<RoomBackend>> = {
            let map = self.rooms.read().await;
            map.values().cloned().collect()
        };
        for rb in rooms_snapshot {
            if rb.owns_noise_client(client_id).await {
                rb.record_external_heartbeat(client_id, skew_us).await;
            }
        }
    }

    pub async fn run_watchdog_tick_all(&self) {
        let rooms_snapshot: Vec<Arc<RoomBackend>> = {
            let map = self.rooms.read().await;
            map.values().cloned().collect()
        };
        for rb in rooms_snapshot {
            rb.run_watchdog_tick().await;
        }
    }

    pub async fn shutdown_all(&self) {
        let rooms_snapshot: Vec<Arc<RoomBackend>> = {
            let map = self.rooms.read().await;
            map.values().cloned().collect()
        };
        for rb in rooms_snapshot {
            rb.shutdown_gracefully().await;
        }
        self.shared.flush_pending_room_saves().await;
    }

    pub async fn default_ws_tx(&self) -> broadcast::Sender<WsEnvelope> {
        self.default_room().await.ws_tx.clone()
    }
}

impl ControlPlaneBackend for MultiRoomAvrBackend {
    fn resolve_room_backend(
        &self,
        room_id: Option<String>,
    ) -> BoxFuture<'_, Result<Option<Arc<dyn ControlPlaneBackend>>, BackendError>> {
        Box::pin(async move {
            let rb = self.get_room(room_id.as_deref()).await?;
            let dyn_rb: Arc<dyn ControlPlaneBackend> = rb;
            Ok(Some(dyn_rb))
        })
    }

    fn subscribe_room_ws_events(
        &self,
        room_id: Option<String>,
    ) -> BoxFuture<'_, Result<Option<broadcast::Receiver<WsEnvelope>>, BackendError>> {
        Box::pin(async move {
            let rb = self.get_room(room_id.as_deref()).await?;
            Ok(Some(rb.ws_tx.subscribe()))
        })
    }

    fn subscribe_visualizer(
        &self,
    ) -> BoxFuture<'_, Option<tokio::sync::watch::Receiver<Option<Arc<String>>>>> {
        Box::pin(async move {
            let rb = self.default_room().await;
            rb.visualizer_handle.subscribe()
        })
    }

    fn list_rooms(&self) -> BoxFuture<'_, Result<RoomsListResponse, BackendError>> {
        Box::pin(async move {
            let active_id = self.active_room_id.read().await.clone();
            let rooms_snapshot: Vec<Arc<RoomBackend>> = {
                let map = self.rooms.read().await;
                map.values().cloned().collect()
            };
            let mut summaries = Vec::with_capacity(rooms_snapshot.len());
            for rb in rooms_snapshot {
                let is_def = rb.room_id == active_id;
                summaries.push(rb.summary(is_def).await);
            }
            summaries.sort_by(|a, b| {
                b.is_default
                    .cmp(&a.is_default)
                    .then_with(|| a.room_name.to_ascii_lowercase().cmp(&b.room_name.to_ascii_lowercase()))
            });
            Ok(RoomsListResponse {
                server_id: self.shared.server_id.clone(),
                active_room_id: active_id,
                rooms: summaries,
            })
        })
    }

    fn create_room(
        &self,
        req: CreateRoomRequest,
    ) -> BoxFuture<'_, Result<RoomSummary, BackendError>> {
        Box::pin(async move {
            let clean_name = req.room_name.trim().to_string();
            let slug: String = clean_name
                .to_ascii_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect::<String>()
                .trim_matches('-')
                .chars()
                .take(24)
                .collect();
            let short_id = &uuid::Uuid::new_v4().simple().to_string()[..6];
            let room_id = if slug.is_empty() {
                format!("room-{short_id}")
            } else {
                format!("room-{slug}-{short_id}")
            };

            let record = PersistedRoomRecord {
                room_id: room_id.clone(),
                room_profile: AvrStorage::empty_room_profile(&clean_name),
                ws_endpoints: Vec::new(),
                local_alsa_outputs: Vec::new(),
                noise_client_ids: Vec::new(),
                master_volume: default_room_master_volume(),
                muted: false,
                eq_bypass: false,
                upmix_mode: default_room_upmix_mode(),
                hdmi_output_mode: avr_protocol::default_hdmi_output_mode(),
                learned_hw_delays: BTreeMap::new(),
            };
            let keys_snapshot = self.shared.keys.read().await.clone();
            let rb = RoomBackend::from_record(record.clone(), self.shared.clone(), &keys_snapshot);

            {
                let mut map = self.rooms.write().await;
                map.insert(room_id.clone(), rb.clone());
                self.shared
                    .total_room_count
                    .store(map.len(), std::sync::atomic::Ordering::Relaxed);
            }
            self.refresh_all_room_cec_bridges().await;
            {
                let mut st = self.shared.persisted_state.lock().await;
                let _ = self.shared.merge_pending_into_locked(&mut st);
                st.rooms.push(record);
                if let Err(e) = self.shared.storage.sync_legacy_mirror_and_save(&mut st) {
                    return Err(BackendError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        format!("Failed saving new room: {e}"),
                    ));
                }
            }
            info!("Created room_id={} name='{}'", room_id, clean_name);
            Ok(rb.summary(false).await)
        })
    }

    fn update_room(
        &self,
        room_id: String,
        req: UpdateRoomRequest,
    ) -> BoxFuture<'_, Result<RoomSummary, BackendError>> {
        Box::pin(async move {
            let rb = self.get_room(Some(&room_id)).await?;
            if let Some(new_name) = req.room_name {
                rb.rename(new_name.trim().to_string()).await;
            }
            if req.make_default == Some(true) {
                {
                    let mut active = self.active_room_id.write().await;
                    *active = room_id.clone();
                }
                let mut st = self.shared.persisted_state.lock().await;
                let _ = self.shared.merge_pending_into_locked(&mut st);
                st.active_room_id = room_id.clone();
                let _ = self.shared.storage.sync_legacy_mirror_and_save(&mut st);
            }
            let is_def = *self.active_room_id.read().await == room_id;
            Ok(rb.summary(is_def).await)
        })
    }

    fn delete_room(
        &self,
        room_id: String,
    ) -> BoxFuture<'_, Result<DeleteRoomResponse, BackendError>> {
        Box::pin(async move {
            let rb = self.get_room(Some(&room_id)).await?;
            if rb.is_cinema_session_active().await {
                return Err(BackendError::new(
                    StatusCode::CONFLICT,
                    "session_busy",
                    "Stop active playback in this room before deleting it",
                ));
            }
            let remaining_id = {
                let mut map = self.rooms.write().await;
                if map.len() <= 1 {
                    return Err(BackendError::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "Cannot delete the last remaining room",
                    ));
                }
                map.remove(&room_id);
                self.shared
                    .total_room_count
                    .store(map.len(), std::sync::atomic::Ordering::Relaxed);
                let mut active = self.active_room_id.write().await;
                if *active == room_id {
                    let fallback = map
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_else(|| DEFAULT_ROOM_ID.to_string());
                    *active = fallback;
                }
                active.clone()
            };
            rb.shutdown_gracefully().await;
            self.refresh_all_room_cec_bridges().await;
            {
                let mut st = self.shared.persisted_state.lock().await;
                let _ = self.shared.merge_pending_into_locked(&mut st);
                st.rooms.retain(|r| r.room_id != room_id);
                st.active_room_id = remaining_id.clone();
                let _ = self.shared.storage.sync_legacy_mirror_and_save(&mut st);
            }
            self.refresh_noise_hub_map().await;
            info!("Deleted room_id={} active_room_id={}", room_id, remaining_id);
            Ok(DeleteRoomResponse {
                deleted: true,
                room_id,
                active_room_id: remaining_id,
            })
        })
    }

    fn discover_local_outputs(
        &self,
    ) -> BoxFuture<'_, Result<LocalOutputsDiscoverResponse, BackendError>> {
        Box::pin(async move {
            let (alsa_supported, mut devices) = discover_local_alsa_outputs().await;
            let rooms_snapshot: Vec<Arc<RoomBackend>> = {
                let map = self.rooms.read().await;
                map.values().cloned().collect()
            };
            let mut assignments: HashMap<String, (String, Vec<String>)> = HashMap::new();
            for rb in rooms_snapshot {
                for (dev_id, roles) in rb.local_alsa_assignments().await {
                    assignments.insert(dev_id, (rb.room_id.clone(), roles));
                }
            }
            for dev in &mut devices {
                if let Some((rid, roles)) = assignments.get(&dev.device_id) {
                    dev.assigned_room_id = Some(rid.clone());
                    dev.assigned_roles = roles.clone();
                }
                if self
                    .shared
                    .claims
                    .is_claimed_by_other(&format!("alsa:{}", dev.device_id), None)
                    .is_some()
                {
                    dev.in_use = true;
                }
            }
            Ok(LocalOutputsDiscoverResponse {
                alsa_supported,
                devices,
            })
        })
    }

    fn probe_local_output_chime(
        &self,
        req: LocalOutputProbeChimeRequest,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            let dev_id = req.device_id.trim().to_string();
            if let Some(owner) = self
                .shared
                .claims
                .is_claimed_by_other(&format!("alsa:{dev_id}"), None)
            {
                return Err(BackendError::new(
                    StatusCode::CONFLICT,
                    "speaker_busy",
                    format!("Local output '{}' is currently in use by room '{}'", dev_id, owner),
                ));
            }
            let signal = req.signal.as_deref().unwrap_or("chime");
            let gain = req.gain_dbfs.unwrap_or(-24.0);
            let dur = req.duration_ms.unwrap_or(800);
            probe_local_alsa_chime(&dev_id, signal, gain, dur)
                .await
                .map_err(|msg| BackendError::new(StatusCode::SERVICE_UNAVAILABLE, "output_unavailable", msg))
        })
    }

    // Default single-room delegation for callers without room_id
    fn info(&self) -> BoxFuture<'_, HelloOkPayload> {
        Box::pin(async move { self.default_room().await.info().await })
    }
    fn on_hello(&self, req: HelloRequest) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.default_room().await.on_hello(req).await })
    }
    fn status(&self) -> BoxFuture<'_, AvrStatusResponse> {
        Box::pin(async move { self.default_room().await.status().await })
    }
    fn get_room_profile(&self) -> BoxFuture<'_, (RoomProfileResponse, String)> {
        Box::pin(async move { self.default_room().await.get_room_profile().await })
    }
    fn put_room_profile(
        &self,
        if_match: Option<String>,
        profile: RoomProfileResponse,
    ) -> BoxFuture<'_, Result<(RoomProfileResponse, String), BackendError>> {
        Box::pin(async move {
            self.default_room()
                .await
                .put_room_profile(if_match, profile)
                .await
        })
    }
    fn on_clients_changed(&self, clients: Vec<PairedClientRecord>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut st = self.shared.persisted_state.lock().await;
            let _ = self.shared.merge_pending_into_locked(&mut st);
            st.clients = clients;
            let _ = self.shared.storage.sync_legacy_mirror_and_save(&mut st);
        })
    }
    fn is_cinema_session_active(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.default_room().await.is_cinema_session_active().await })
    }
    fn session_start(
        &self,
        client_id: String,
        session_id: String,
        req: SessionStartRequest,
    ) -> BoxFuture<'_, Result<SessionStartOkPayload, BackendError>> {
        Box::pin(async move {
            self.default_room()
                .await
                .session_start(client_id, session_id, req)
                .await
        })
    }
    fn session_heartbeat(
        &self,
        session_id: String,
        payload: SessionHeartbeatPayload,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.default_room()
                .await
                .session_heartbeat(session_id, payload)
                .await
        })
    }
    fn session_stop(
        &self,
        session_id: String,
        req: SessionStopRequest,
    ) -> BoxFuture<'_, Result<SessionStopOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.session_stop(session_id, req).await })
    }
    fn playback_load(
        &self,
        session_id: String,
        req: PlaybackLoadRequest,
    ) -> BoxFuture<'_, Result<PlaybackLoadOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.playback_load(session_id, req).await })
    }
    fn playback_ready(
        &self,
        session_id: String,
        req: PlaybackReadyRequest,
    ) -> BoxFuture<'_, Result<PlaybackReadyOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.playback_ready(session_id, req).await })
    }
    fn playback_pause(
        &self,
        session_id: String,
        req: PlaybackPauseRequest,
    ) -> BoxFuture<'_, Result<PlaybackPauseOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.playback_pause(session_id, req).await })
    }
    fn playback_stall(
        &self,
        session_id: String,
        req: PlaybackStallRequest,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move { self.default_room().await.playback_stall(session_id, req).await })
    }
    fn playback_video_timing(
        &self,
        session_id: String,
        payload: PlaybackVideoTimingPayload,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.default_room()
                .await
                .playback_video_timing(session_id, payload)
                .await
        })
    }
    fn set_volume(
        &self,
        req: RoomSetVolumeRequest,
    ) -> BoxFuture<'_, Result<RoomSetVolumeOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.set_volume(req).await })
    }
    fn set_eq_bypass(
        &self,
        req: RoomSetEqBypassRequest,
    ) -> BoxFuture<'_, Result<RoomSetEqBypassOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.set_eq_bypass(req).await })
    }
    fn set_upmix_mode(
        &self,
        req: RoomSetUpmixModeRequest,
    ) -> BoxFuture<'_, Result<RoomSetUpmixModeOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.set_upmix_mode(req).await })
    }
    fn play_chime(&self, req: CalibrationChimeRequest) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move { self.default_room().await.play_chime(req).await })
    }
    fn play_center_snap(
        &self,
        req: CalibrationCenterSnapPayload,
    ) -> BoxFuture<'_, Result<CalibrationCenterSnapOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.play_center_snap(req).await })
    }
    fn play_lip_sync_chirp(
        &self,
        req: CalibrationLipSyncChirpPayload,
    ) -> BoxFuture<'_, Result<CalibrationLipSyncChirpOkPayload, BackendError>> {
        Box::pin(async move { self.default_room().await.play_lip_sync_chirp(req).await })
    }
    fn start_sweep(
        &self,
        req: CalibrationSweepStartRequest,
    ) -> BoxFuture<'_, Result<CalibrationSweepStartResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.start_sweep(req).await })
    }
    fn abort_sweep(
        &self,
        sweep_id: String,
    ) -> BoxFuture<'_, Result<CalibrationSweepAbortResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.abort_sweep(sweep_id).await })
    }
    fn upload_sweep(
        &self,
        files: UploadedSweepFiles,
    ) -> BoxFuture<'_, Result<CalibrationSweepUploadResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.upload_sweep(files).await })
    }
    fn upload_bundle(
        &self,
        bundle: UploadedBundleFiles,
    ) -> BoxFuture<'_, Result<CalibrationBundleResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.upload_bundle(bundle).await })
    }
    fn apply_calibration(
        &self,
        req: CalibrationApplyRequest,
    ) -> BoxFuture<'_, Result<CalibrationApplyResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.apply_calibration(req).await })
    }
    fn revert_calibration(&self) -> BoxFuture<'_, Result<CalibrationRevertResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.revert_calibration().await })
    }
    fn list_speakers(&self) -> BoxFuture<'_, Result<SpeakersListResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.list_speakers().await })
    }
    fn discover_speakers(&self) -> BoxFuture<'_, Result<SpeakersDiscoverResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.discover_speakers().await })
    }
    fn pair_speaker(
        &self,
        req: SpeakerPairRequest,
    ) -> BoxFuture<'_, Result<SpeakerPairResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.pair_speaker(req).await })
    }
    fn unpair_speaker(
        &self,
        client_id: String,
    ) -> BoxFuture<'_, Result<SpeakerUnpairResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.unpair_speaker(client_id).await })
    }
    fn probe_speaker_chime(
        &self,
        req: SpeakerProbeChimeRequest,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move { self.default_room().await.probe_speaker_chime(req).await })
    }
    fn pair_local_output(
        &self,
        req: LocalOutputPairRequest,
    ) -> BoxFuture<'_, Result<SpeakerPairResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.pair_local_output(req).await })
    }
    fn provision_noise_endpoint(
        &self,
        req: NoiseEndpointProvisionRequest,
    ) -> BoxFuture<'_, Result<NoiseEndpointProvisionResponse, BackendError>> {
        Box::pin(async move {
            let res = self.default_room().await.provision_noise_endpoint(req).await;
            if res.is_ok() {
                self.refresh_noise_hub_map().await;
            }
            res
        })
    }

    fn update_room_controls(
        &self,
        req: RoomControlsUpdateRequest,
    ) -> BoxFuture<'_, Result<AvrStatusResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.update_room_controls(req).await })
    }

    fn get_music_assistant_settings(
        &self,
    ) -> BoxFuture<'_, Result<MusicAssistantSettingsResponse, BackendError>> {
        Box::pin(async move {
            let guard = self.shared.music_assistant.read().await;
            Ok(match guard.config {
                Some(ref cfg) => MusicAssistantSettingsResponse {
                    configured: true,
                    base_url: cfg.base_url.clone(),
                    has_token: cfg.token.as_ref().is_some_and(|t| !t.is_empty()),
                    auto_resume: cfg.auto_resume,
                    source: guard.source.as_str().to_string(),
                },
                None => MusicAssistantSettingsResponse {
                    configured: false,
                    base_url: String::new(),
                    has_token: false,
                    auto_resume: false,
                    source: guard.source.as_str().to_string(),
                },
            })
        })
    }

    fn put_music_assistant_settings(
        &self,
        req: MusicAssistantSettingsRequest,
    ) -> BoxFuture<'_, Result<MusicAssistantSettingsResponse, BackendError>> {
        Box::pin(async move {
            let provided_token = req
                .token
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            if provided_token.is_some() && req.clear_token {
                return Err(BackendError::new(
                    StatusCode::BAD_REQUEST,
                    "conflicting_token_flags",
                    "Cannot supply both a new token and clear_token=true",
                ));
            }

            let trimmed_url = req.base_url.trim();
            if trimmed_url.is_empty() {
                let persisted = PersistedMusicAssistantConfig {
                    base_url: None,
                    token: None,
                    auto_resume: req.auto_resume,
                    disabled: true,
                };
                self.shared.storage.save_ma_config(&persisted).map_err(|e| {
                    BackendError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        format!("Failed persisting Music Assistant settings: {e}"),
                    )
                })?;
                *self.shared.music_assistant.write().await = RuntimeMusicAssistantState::none();
                return Ok(MusicAssistantSettingsResponse {
                    configured: false,
                    base_url: String::new(),
                    has_token: false,
                    auto_resume: false,
                    source: MaConfigSource::None.as_str().to_string(),
                });
            }

            validate_stream_url_syntax(trimmed_url, &self.shared.ssrf_policy).map_err(|e| {
                BackendError::new(StatusCode::BAD_REQUEST, "ssrf_blocked", e.message)
            })?;
            let new_origin = normalized_ma_origin(trimmed_url).map_err(|msg| {
                BackendError::new(StatusCode::BAD_REQUEST, "ssrf_blocked", msg)
            })?;

            let mut guard = self.shared.music_assistant.write().await;
            let existing_token = guard
                .config
                .as_ref()
                .and_then(|c| c.token.clone())
                .filter(|t| !t.is_empty());
            let existing_origin = guard
                .config
                .as_ref()
                .and_then(|c| normalized_ma_origin(&c.base_url).ok());
            let origin_changed = existing_origin
                .as_ref()
                .is_some_and(|eo| eo != &new_origin);

            if provided_token.is_none()
                && !req.clear_token
                && existing_token.is_some()
                && origin_changed
            {
                return Err(BackendError::new(
                    StatusCode::BAD_REQUEST,
                    "token_required_on_origin_change",
                    "Changing the Music Assistant origin requires supplying a new token or setting clear_token=true",
                ));
            }

            let effective_token = if req.clear_token {
                None
            } else if let Some(tok) = provided_token {
                Some(RedactedSecret::new(tok))
            } else {
                existing_token
            };

            let persisted = PersistedMusicAssistantConfig {
                base_url: Some(trimmed_url.to_string()),
                token: effective_token.as_ref().map(|t| t.expose().to_string()),
                auto_resume: req.auto_resume,
                disabled: false,
            };
            self.shared.storage.save_ma_config(&persisted).map_err(|e| {
                BackendError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    format!("Failed persisting Music Assistant settings: {e}"),
                )
            })?;

            let has_token = effective_token.is_some();
            *guard = RuntimeMusicAssistantState {
                config: Some(MusicAssistantClientConfig {
                    base_url: trimmed_url.to_string(),
                    token: effective_token,
                    auto_resume: req.auto_resume,
                }),
                source: MaConfigSource::File,
            };

            Ok(MusicAssistantSettingsResponse {
                configured: true,
                base_url: trimmed_url.to_string(),
                has_token,
                auto_resume: req.auto_resume,
                source: MaConfigSource::File.as_str().to_string(),
            })
        })
    }

    fn set_sync_delay(
        &self,
        client_id: String,
        session_id: String,
        req: SetSyncDelayRequest,
    ) -> BoxFuture<'_, Result<SetSyncDelayOkPayload, BackendError>> {
        Box::pin(async move {
            self.default_room()
                .await
                .set_sync_delay(client_id, session_id, req)
                .await
        })
    }

    fn delete_sync_delays(
        &self,
        key: Option<String>,
    ) -> BoxFuture<'_, Result<DeleteSyncDelaysResponse, BackendError>> {
        Box::pin(async move { self.default_room().await.delete_sync_delays(key).await })
    }

    fn arm_sync_reference(
        &self,
        client_id: String,
        session_id: String,
        req: ArmSyncReferenceRequest,
    ) -> BoxFuture<'_, Result<ArmSyncReferenceOkPayload, BackendError>> {
        Box::pin(async move {
            self.default_room()
                .await
                .arm_sync_reference(client_id, session_id, req)
                .await
        })
    }

    fn get_sync_reference(
        &self,
        caller_client_id: String,
        session_id: String,
        req: SyncReferenceRequest,
    ) -> BoxFuture<'_, Result<SyncReferenceResponse, BackendError>> {
        Box::pin(async move {
            self.default_room()
                .await
                .get_sync_reference(caller_client_id, session_id, req)
                .await
        })
    }
}
