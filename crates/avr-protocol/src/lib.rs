pub mod auth;
pub mod http;
pub mod mdns;
pub mod sendspin_wire;
pub mod ssrf;
pub mod ws;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use zeroize::Zeroizing;

pub const PROTOCOL_VERSION: u32 = 1;
pub const BUS_SAMPLE_RATE_HZ: u32 = 48_000;
pub const DEFAULT_SENDSPIN_BUFFER_US: i64 = 600_000;
pub const DEFAULT_MAX_SAFE_VOLUME: f64 = 0.9;
pub const DEFAULT_HEARTBEAT_TTL_MS: u64 = 6_000;
pub const DEFAULT_PAUSE_IDLE_RELEASE_MS: u64 = 600_000;
pub const DEFAULT_VIDEO_TIMING_CADENCE_HZ: u32 = 2;
pub const MAX_WS_FRAME_BYTES: usize = 256 * 1024;
pub const MAX_MULTIPART_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_WS_OBSERVERS: usize = 16;
pub const MAX_VISUALIZER_OBSERVERS: usize = 8;
pub const MAX_SPEAKER_SLOTS: usize = 16;
pub const MAX_DSP_GROUP_DELAY_US: i64 = 100_000;
pub const MAX_EQ_GROUP_DELAY_US: i64 = 95_000;
pub const MAX_CALIBRATION_GAIN_DBFS: f64 = -12.0;
pub const MIN_CALIBRATION_GAIN_DBFS: f64 = -30.0;

/// Spec 0 / Spec 1 13 universal software-decoded audio codec tokens.
pub const UNIVERSAL_SOFTWARE_CODECS: &[&str] = &[
    "aac",
    "mp3",
    "opus",
    "vorbis",
    "flac",
    "alac",
    "pcm",
    "pcm_s16le",
    "pcm_s24le",
    "pcm_s32le",
    "pcm_f32le",
    "pcm_mulaw",
    "pcm_alaw",
];

/// Spec 0 / Spec 1 6 surround/passthrough codec tokens.
pub const ALL_PASSTHROUGH_CODECS: &[&str] = &[
    "ac3",
    "eac3",
    "eac3-joc",
    "truehd",
    "dts",
    "dts-hd",
];

/// Canonical 19-token Spec 0 union.
pub fn all_canonical_codec_tokens() -> Vec<&'static str> {
    let mut out = Vec::with_capacity(UNIVERSAL_SOFTWARE_CODECS.len() + ALL_PASSTHROUGH_CODECS.len());
    out.extend_from_slice(ALL_PASSTHROUGH_CODECS);
    out.extend_from_slice(UNIVERSAL_SOFTWARE_CODECS);
    out
}

/// Advertised audio codecs per Spec 0 §4: returns all 19 canonical tokens (including `"eac3-joc"`)
/// when `eac3_joc_enabled == true`, or omits `"eac3-joc"` when `SPATIALFIN_AVR_DISABLE_EAC3_JOC=true`.
pub fn advertised_codecs(eac3_joc_enabled: bool) -> Vec<String> {
    all_canonical_codec_tokens()
        .into_iter()
        .filter(|c| eac3_joc_enabled || *c != "eac3-joc")
        .map(String::from)
        .collect()
}

/// Default advertised codecs (all 19 canonical Spec 0 tokens including `"eac3-joc"`).
pub fn default_advertised_codecs() -> Vec<String> {
    advertised_codecs(true)
}

/// Samples Linux `CLOCK_BOOTTIME` in microseconds (fallback to monotonic on non-Linux).
pub fn clock_boottime_us() -> i64 {
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc_timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // CLOCK_BOOTTIME = 7 on Linux
        const CLOCK_BOOTTIME: i32 = 7;
        let rc = unsafe { clock_gettime(CLOCK_BOOTTIME, &mut ts) };
        if rc == 0 {
            return ts.tv_sec.saturating_mul(1_000_000) + (ts.tv_nsec / 1_000);
        }
    }
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct libc_timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[cfg(target_os = "linux")]
extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut libc_timespec) -> i32;
}

/// Secret wrapper that zeroes heap memory on drop and always formats as `"[REDACTED]"`.
#[derive(Clone)]
pub struct RedactedSecret(Zeroizing<String>);

impl RedactedSecret {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl PartialEq for RedactedSecret {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

impl Eq for RedactedSecret {}

impl Serialize for RedactedSecret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for RedactedSecret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Self::new(s))
    }
}

/// Spec 0 WS Envelope (never `deny_unknown_fields` for additive forward-compat).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsEnvelope {
    pub v: u32,
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub ts_us: i64,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloRequest {
    pub client_id: String,
    pub client_name: String,
    pub form_factor: String,
    pub app_version: String,
    pub min_protocol_version: u32,
    pub max_protocol_version: u32,
    #[serde(default)]
    pub hdmi_bitstream_aware: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloOkPayload {
    pub protocol_version: u32,
    pub server_id: String,
    pub server_name: String,
    pub software_version: String,
    pub layout: String,
    pub bus_sample_rate_hz: u32,
    pub sendspin_buffer_us: i64,
    pub max_safe_volume: f64,
    pub heartbeat_ttl_ms: u64,
    pub pause_idle_release_ms: u64,
    pub video_timing_cadence_hz: u32,
    pub supported_audio_codecs: Vec<String>,
    #[serde(default)]
    pub capabilities: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClockPingRequest {
    pub t1_client_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClockPingOkPayload {
    pub t1_client_us: i64,
    pub t2_avr_rx_us: i64,
    pub t3_avr_tx_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStartRequest {
    pub source_type: String,
    pub stream_url: String,
    pub stream_layout: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_source_id: Option<String>,
    pub audio_stream_index: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_codec: Option<String>,
    pub target_pts_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jellyfin_token: Option<RedactedSecret>,
    #[serde(default)]
    pub force_takeover: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStartOkPayload {
    pub accepted: bool,
    pub barrier_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHeartbeatPayload {
    pub barrier_seq: u64,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStopRequest {
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStopOkPayload {
    pub stopped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReleasedPayload {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackAudioInterruptedPayload {
    pub barrier_seq: u64,
    pub stage: String,
    pub code: String,
    pub retryable: bool,
    pub recovering: bool,
    pub recovery_budget_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackAudioRecoveredPayload {
    pub barrier_seq: u64,
    pub stage: String,
    pub elapsed_ms: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineRecoveryCounters {
    #[serde(default)]
    pub http_retries: u64,
    #[serde(default)]
    pub decode_skips: u64,
    #[serde(default)]
    pub alsa_xruns: u64,
    #[serde(default)]
    pub alsa_reopens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomFaultEvent {
    pub ts_us: i64,
    pub barrier_seq: u64,
    pub stage: String,
    pub code: String,
    pub retryable: bool,
    #[serde(default)]
    pub recovered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackLoadRequest {
    pub barrier_seq: u64,
    pub audio_stream_index: i32,
    pub target_pts_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jellyfin_token: Option<RedactedSecret>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackLoadOkPayload {
    pub barrier_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackReadyRequest {
    pub barrier_seq: u64,
    pub actual_pts_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeadBreakdownUs {
    pub decode_prime_us: i64,
    pub dsp_group_delay_us: i64,
    pub max_air_flight_us: i64,
    pub sendspin_buffer_us: i64,
    pub max_uncompensated_hw_us: i64,
    pub launch_margin_us: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LearnedHardwareDelay {
    pub delay_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eld_monitor_name: Option<String>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDelayBudget {
    pub decode_prime_us: i64,
    pub dsp_group_delay_us: i64,
    pub effective_hw_delay_us: i64,
    pub max_air_flight_us: i64,
    pub sendspin_buffer_us: i64,
    pub actual_preroll_us: i64,
    pub launch_margin_us: i64,
    pub total_lead_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetSyncDelayRequest {
    pub delay_us: i64,
    pub persist: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetSyncDelayOkPayload {
    pub applied_delay_us: i64,
    pub delay_key: String,
    pub persisted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteSyncDelaysResponse {
    pub deleted_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArmSyncReferenceRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArmSyncReferenceOkPayload {
    pub armed_until_avr_us: i64,
    pub barrier_seq: u64,
    pub mode: String,
    pub codec_family: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReferenceRequest {
    pub window_start_avr_us: i64,
    pub window_end_avr_us: i64,
    pub barrier_seq: u64,
}

#[derive(Debug, Clone)]
pub struct SyncReferenceResponse {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackReadyOkPayload {
    pub barrier_seq: u64,
    pub actual_pts_us: i64,
    pub t_play_avr_us: i64,
    pub lead_breakdown_us: LeadBreakdownUs,
    pub codec_active: String,
    pub renderer_mode: String,
    pub active_decode_chain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_budget_us: Option<SyncDelayBudget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hw_delay_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackPauseRequest {
    pub barrier_seq: u64,
    pub flush: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackPauseOkPayload {
    pub barrier_seq: u64,
    pub flushed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackStallRequest {
    pub barrier_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackVideoTimingPayload {
    pub barrier_seq: u64,
    pub media_pts_us: i64,
    pub visible_avr_us: i64,
    pub clock_uncertainty_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackResyncRequiredPayload {
    pub barrier_seq: u64,
    pub drift_us: i64,
}

pub fn default_hdmi_output_mode() -> String {
    "auto".to_string()
}

pub fn default_volume_control() -> String {
    "software".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSetVolumeRequest {
    #[serde(default)]
    pub volume: f64,
    #[serde(default)]
    pub muted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cec_step: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSetVolumeOkPayload {
    pub master_volume: f64,
    pub muted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSetEqBypassRequest {
    pub bypass: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSetEqBypassOkPayload {
    pub eq_bypass: bool,
    pub dsp_group_delay_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSetUpmixModeRequest {
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSetUpmixModeOkPayload {
    pub upmix_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomStateChangedPayload {
    pub master_volume: f64,
    pub muted: bool,
    pub eq_bypass: bool,
    pub upmix_mode: String,
    #[serde(default = "default_hdmi_output_mode")]
    pub hdmi_output_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LcrScreenPlane {
    pub center_m: Vec<f64>,
    pub width_m: f64,
    pub height_m: f64,
    pub normal_vec: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSpeakerConfig {
    pub role: String,
    pub client_id: String,
    pub channel_index: u32,
    pub transport_tier: String,
    pub coord_m: Vec<f64>,
    pub fixed_hw_delay_us: i64,
    pub room_geom_delay_us: i64,
    pub trim_db: f64,
    pub polarity_invert: bool,
    pub crossover_hz: u32,
    pub crossover_slope_db_oct: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomProfileResponse {
    pub schema_version: u32,
    pub room_profile_version: u32,
    pub room_name: String,
    pub layout: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lcr_screen_plane: Option<LcrScreenPlane>,
    pub speakers: Vec<RoomSpeakerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomProfileUpdatedPayload {
    pub room_profile_version: u32,
    pub layout: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationChimeRequest {
    pub role: String,
    pub signal: String,
    pub gain_dbfs: f64,
    pub duration_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_in_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationCenterSnapPayload {
    pub duration_ms: u32,
    pub gain_dbfs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationCenterSnapOkPayload {
    pub scheduled_avr_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationLipSyncChirpPayload {
    pub roles: Vec<String>,
    pub mode: String,
    pub start_avr_us: i64,
    pub repeat_count: u32,
    pub interval_ms: u32,
    pub gain_dbfs: f64,
    #[serde(default)]
    pub bypass_hw_delay: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_in_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationLipSyncChirpOkPayload {
    pub scheduled_avr_us: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationSweepStartRequest {
    pub roles: Vec<String>,
    pub ref_role: String,
    pub sweep_duration_s: f64,
    pub gain_dbfs: f64,
    pub sample_rate_hz: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationSweepChannelSchedule {
    pub role: String,
    pub start_avr_us: i64,
    pub end_avr_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationSweepStartResponse {
    pub sweep_id: String,
    pub calibration_id: String,
    pub t0_ref_avr_us: i64,
    pub channel_schedule: Vec<CalibrationSweepChannelSchedule>,
    pub tend_ref_avr_us: i64,
    pub sample_rate_hz: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationSweepAbortResponse {
    pub aborted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationSweepUploadMetadata {
    pub mic_angle_deg: u32,
    pub mic_serial: String,
    pub capture_platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationChannelResult {
    pub role: String,
    pub snr_db: f64,
    pub clipped: bool,
    pub total_delay_us: i64,
    pub polarity_invert: bool,
    pub trim_db: f64,
    pub needs_remeasure: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationSweepUploadResponse {
    pub calibration_id: String,
    pub ready_to_apply: bool,
    pub clock_ratio_ppm: f64,
    pub dsp_group_delay_us: i64,
    pub channels: Vec<CalibrationChannelResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationBundleResponse {
    pub calibration_id: String,
    pub ready_to_apply: bool,
    pub dsp_group_delay_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationApplyRequest {
    pub calibration_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationApplyResponse {
    pub active_calibration_id: String,
    pub dsp_group_delay_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationRevertResponse {
    pub active_calibration_id: String,
    pub dsp_group_delay_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerTelemetry {
    pub role: String,
    pub client_id: String,
    pub channel_index: u32,
    pub online: bool,
    pub degraded_crossfade: bool,
    pub clock_skew_us: i64,
    pub underruns: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_rssi_dbm: Option<i32>,
    pub codec: String,
    pub bits_per_sample: u32,
    pub sample_rate_hz: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySessionPayload {
    pub state: String,
    pub codec_active: String,
    pub renderer_mode: String,
    pub active_decode_chain: String,
    pub fallback_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_oamd_objects: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitstream_codec: Option<String>,
    #[serde(default = "default_volume_control")]
    pub volume_control: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdmi_route_reason: Option<String>,
    pub drift_us: i64,
    pub resampler_ppm: f64,
    pub dsp_group_delay_us: i64,
    pub master_volume: f64,
    pub muted: bool,
    pub eq_bypass: bool,
    pub upmix_mode: String,
    pub ma_zone_state: String,
    pub speakers: Vec<SpeakerTelemetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_health: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fault_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fault_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_counters: Option<PipelineRecoveryCounters>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_budget_us: Option<SyncDelayBudget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hw_delay_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualizerObjectTelemetry {
    pub id: u8,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub gain_db: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualizerSpeakerTelemetry {
    pub role: String,
    pub rms_dbfs: f32,
    pub peak_dbfs: f32,
    pub clipped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryVisualizerPayload {
    pub renderer_mode: String,
    pub room_profile_version: u32,
    pub drift_us: i64,
    pub resampler_ppm: f64,
    #[serde(default)]
    pub objects: Vec<VisualizerObjectTelemetry>,
    #[serde(default)]
    pub speakers: Vec<VisualizerSpeakerTelemetry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectedEndpointStatus {
    pub client_id: String,
    pub name: String,
    pub channel_count: u32,
    pub transport_tier: String,
    pub online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredSendspinSpeaker {
    pub client_id: String,
    pub name: String,
    pub ws_url: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub service_type: String,
    pub already_paired: bool,
    pub assigned_roles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedSpeakerEndpointInfo {
    pub client_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
    pub transport_tier: String,
    pub roles: Vec<String>,
    pub fixed_hw_delay_us: i64,
    pub online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakersListResponse {
    pub layout: String,
    pub room_profile_version: u32,
    pub paired: Vec<PairedSpeakerEndpointInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakersDiscoverResponse {
    pub discovered: Vec<DiscoveredSendspinSpeaker>,
    pub paired: Vec<PairedSpeakerEndpointInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerPairRequest {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub ws_url: String,
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_hw_delay_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coord_m: Option<Vec<f64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerPairResponse {
    pub paired: PairedSpeakerEndpointInfo,
    pub room_profile: RoomProfileResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerUnpairResponse {
    pub removed: bool,
    pub client_id: String,
    pub room_profile: RoomProfileResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerProbeChimeRequest {
    pub ws_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain_dbfs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSummary {
    pub room_id: String,
    pub room_name: String,
    pub layout: String,
    pub speaker_count: usize,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_id: Option<String>,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub output_kinds: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomsListResponse {
    pub server_id: String,
    pub active_room_id: String,
    pub rooms: Vec<RoomSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRoomRequest {
    pub room_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateRoomRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make_default: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteRoomResponse {
    pub deleted: bool,
    pub room_id: String,
    pub active_room_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalAudioOutputDevice {
    pub device_id: String,
    pub name: String,
    pub card_index: i32,
    pub device_index: i32,
    pub min_channels: u32,
    pub max_channels: u32,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_room_id: Option<String>,
    #[serde(default)]
    pub assigned_roles: Vec<String>,
    #[serde(default)]
    pub supported_formats: Vec<String>,
    #[serde(default)]
    pub supported_channel_counts: Vec<u32>,
    #[serde(default)]
    pub in_use: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eld_monitor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eld_max_lpcm_channels: Option<u32>,
    #[serde(default)]
    pub supported_bitstream_codecs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalOutputsDiscoverResponse {
    pub alsa_supported: bool,
    pub devices: Vec<LocalAudioOutputDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalOutputPairRequest {
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_hw_delay_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitstream_hw_delay_offset_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitstream_preroll_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cec_device: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalOutputProbeChimeRequest {
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain_dbfs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoiseEndpointProvisionRequest {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_hw_delay_us: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoiseEndpointProvisionResponse {
    pub paired: PairedSpeakerEndpointInfo,
    pub psk_config: sendspin_wire::SinkPskFileConfig,
    pub room_profile: RoomProfileResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvrStatusResponse {
    #[serde(default)]
    pub session_id: Option<String>,
    pub state: String,
    #[serde(default)]
    pub codec_active: Option<String>,
    #[serde(default)]
    pub renderer_mode: Option<String>,
    #[serde(default)]
    pub active_decode_chain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_oamd_objects: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default = "default_hdmi_output_mode")]
    pub hdmi_output_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitstream_codec: Option<String>,
    #[serde(default = "default_volume_control")]
    pub volume_control: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdmi_route_reason: Option<String>,
    pub drift_us: i64,
    pub resampler_ppm: f64,
    pub dsp_group_delay_us: i64,
    pub master_volume: f64,
    pub muted: bool,
    pub eq_bypass: bool,
    pub upmix_mode: String,
    pub ma_zone_state: String,
    pub speakers: Vec<SpeakerTelemetry>,
    pub connected_endpoints: Vec<ConnectedEndpointStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_health: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_counters: Option<PipelineRecoveryCounters>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_faults: Vec<RoomFaultEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_budget_us: Option<SyncDelayBudget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hw_delay_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_key: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub learned_hw_delays: BTreeMap<String, LearnedHardwareDelay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_degraded: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub uptime_s: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerDegradedPayload {
    pub role: String,
    pub client_id: String,
    pub rerouted_to_roles: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerRestoredPayload {
    pub role: String,
    pub client_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecoderFallbackPayload {
    pub from_chain: String,
    pub to_chain: String,
    pub codec_active: String,
    pub renderer_mode: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaStateChangedPayload {
    pub ma_zone_state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairPinResponse {
    pub pin: String,
    pub qr_uri: String,
    pub expires_at_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_svg_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_spki_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_sas: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsTicketResponse {
    pub ticket: String,
    pub expires_in_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClientSummary {
    pub client_id: String,
    pub name: String,
    pub created_s: u64,
    pub is_current: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedClientsResponse {
    pub clients: Vec<PairedClientSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomControlsUpdateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub master_volume: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eq_bypass: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upmix_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdmi_output_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cec_step: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MusicAssistantSettingsResponse {
    pub configured: bool,
    pub base_url: String,
    pub has_token: bool,
    pub auto_resume: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MusicAssistantSettingsRequest {
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default)]
    pub clear_token: bool,
    #[serde(default)]
    pub auto_resume: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairClaimRequest {
    pub pin: String,
    pub client_id: String,
    pub client_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairClaimResponse {
    pub avr_token: String,
    pub server_id: String,
    pub client_id: String,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientRevokeResponse {
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcErrorPayload {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpErrorResponse {
    pub error_code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolValidationError {
    pub code: &'static str,
    pub message: String,
}

impl ProtocolValidationError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub fn validate_hello_request(req: &HelloRequest) -> Result<(), ProtocolValidationError> {
    if req.min_protocol_version > PROTOCOL_VERSION || req.max_protocol_version < PROTOCOL_VERSION {
        return Err(ProtocolValidationError::new(
            "protocol_version_unsupported",
            format!(
                "Client protocol range {}..={} does not support v={}",
                req.min_protocol_version, req.max_protocol_version, PROTOCOL_VERSION
            ),
        ));
    }
    if req.client_id.trim().is_empty() {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "client_id must not be blank",
        ));
    }
    Ok(())
}

pub fn validate_jellyfin_token(token: Option<&RedactedSecret>) -> Result<(), ProtocolValidationError> {
    if let Some(secret) = token {
        let raw = secret.expose();
        if raw.contains('\r') || raw.contains('\n') || raw.contains('\0') {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "jellyfin_token must not contain CR, LF, or NUL bytes",
            ));
        }
    }
    Ok(())
}

pub fn validate_session_start(
    req: &SessionStartRequest,
    ssrf_policy: &ssrf::SsrfPolicy,
) -> Result<(), ProtocolValidationError> {
    if !req.source_type.eq_ignore_ascii_case("jellyfin") {
        return Err(ProtocolValidationError::new(
            "source_ineligible",
            format!("Unsupported source_type '{}'; only 'jellyfin' is eligible", req.source_type),
        ));
    }
    validate_jellyfin_token(req.jellyfin_token.as_ref())?;
    ssrf::validate_stream_url_syntax(&req.stream_url, ssrf_policy)?;
    Ok(())
}

pub fn validate_playback_load(
    req: &PlaybackLoadRequest,
    ssrf_policy: &ssrf::SsrfPolicy,
) -> Result<(), ProtocolValidationError> {
    validate_jellyfin_token(req.jellyfin_token.as_ref())?;
    if let Some(url) = req.stream_url.as_deref() {
        ssrf::validate_stream_url_syntax(url, ssrf_policy)?;
    }
    Ok(())
}

pub fn validate_calibration_chime(req: &CalibrationChimeRequest) -> Result<(), ProtocolValidationError> {
    if !req.gain_dbfs.is_finite()
        || req.gain_dbfs > MAX_CALIBRATION_GAIN_DBFS
        || req.gain_dbfs < -60.0
    {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            format!("gain_dbfs ({}) exceeds safe limit <= -12.0 dBFS", req.gain_dbfs),
        ));
    }
    if req.signal != "chime"
        && req.signal != "pink_noise"
        && req.signal != "pink_noise_burst"
        && req.signal != "pink_noise_bandlimited"
    {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            format!("Unsupported calibration signal '{}'", req.signal),
        ));
    }
    if req.duration_ms == 0 || req.duration_ms > 10_000 {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "duration_ms must be between 1 and 10000 ms",
        ));
    }
    if let Some(lead_in_ms) = req.lead_in_ms {
        if lead_in_ms > 5_000 {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "lead_in_ms must be between 0 and 5000 ms",
            ));
        }
    }
    Ok(())
}

pub fn validate_calibration_center_snap(
    req: &CalibrationCenterSnapPayload,
) -> Result<(), ProtocolValidationError> {
    if !req.gain_dbfs.is_finite()
        || req.gain_dbfs > MAX_CALIBRATION_GAIN_DBFS
        || req.gain_dbfs < -60.0
    {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            format!(
                "gain_dbfs ({}) exceeds safe limit <= -12.0 dBFS",
                req.gain_dbfs
            ),
        ));
    }
    if req.duration_ms == 0 || req.duration_ms > 5_000 {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "duration_ms must be between 1 and 5000 ms",
        ));
    }
    Ok(())
}

pub fn validate_calibration_lip_sync_chirp(
    req: &CalibrationLipSyncChirpPayload,
) -> Result<(), ProtocolValidationError> {
    if req.roles.is_empty() {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "roles must not be empty",
        ));
    }
    if !req.gain_dbfs.is_finite()
        || req.gain_dbfs > MAX_CALIBRATION_GAIN_DBFS
        || req.gain_dbfs < -60.0
    {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            format!(
                "gain_dbfs ({}) exceeds safe limit <= -12.0 dBFS",
                req.gain_dbfs
            ),
        ));
    }
    if req.repeat_count == 0 || req.repeat_count > 10 {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "repeat_count must be between 1 and 10",
        ));
    }
    if req.interval_ms < 100 || req.interval_ms > 5_000 {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "interval_ms must be between 100 and 5000 ms",
        ));
    }
    Ok(())
}

pub fn validate_calibration_bundle_delay(dsp_group_delay_us: i64) -> Result<(), ProtocolValidationError> {
    if !(0..=MAX_DSP_GROUP_DELAY_US).contains(&dsp_group_delay_us) {
        return Err(ProtocolValidationError::new(
            "calibration_delay_exceeded",
            format!(
                "dsp_group_delay_us ({}) exceeds maximum {} µs",
                dsp_group_delay_us, MAX_DSP_GROUP_DELAY_US
            ),
        ));
    }
    Ok(())
}

pub const VALID_SPEAKER_ROLES: &[&str] = &[
    "MONO", "STEREO_L", "STEREO_R", "FL", "FR", "FC", "LFE1", "LFE2", "SL", "SR", "BL", "BR",
    "TFL", "TFR", "TBL", "TBR",
];

pub fn validate_speaker_pair_request(req: &SpeakerPairRequest) -> Result<(), ProtocolValidationError> {
    let cid = req.client_id.trim();
    if cid.is_empty()
        || cid.len() > 128
        || cid.contains('/')
        || cid.contains('\\')
        || cid.contains("..")
        || cid.chars().any(|c| c.is_control())
    {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "client_id must be 1..=128 safe non-control characters without path separators",
        ));
    }
    let url = req.ws_url.trim();
    if url.is_empty() || url.contains('\r') || url.contains('\n') || url.contains('\0') {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "ws_url must be a non-empty ws://, wss://, or mdns:// URI",
        ));
    }
    if req.roles.is_empty() || req.roles.len() > 8 {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "roles must contain between 1 and 8 speaker roles",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for role in &req.roles {
        let norm = role.trim().to_ascii_uppercase();
        if !VALID_SPEAKER_ROLES.contains(&norm.as_str()) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                format!("Unsupported speaker role '{}'", role),
            ));
        }
        if !seen.insert(norm) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                format!("Duplicate speaker role '{}' in pair request", role),
            ));
        }
    }
    if let Some(delay) = req.fixed_hw_delay_us {
        if !(0..=250_000).contains(&delay) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "fixed_hw_delay_us must be between 0 and 250000 us",
            ));
        }
    }
    if let Some(ref coord) = req.coord_m {
        if coord.len() != 3 || coord.iter().any(|v| !v.is_finite() || v.abs() > 50.0) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "coord_m must be 3 finite coordinates in [-50.0, 50.0] meters",
            ));
        }
    }
    Ok(())
}

pub fn validate_speaker_probe_chime(
    req: &SpeakerProbeChimeRequest,
) -> Result<(), ProtocolValidationError> {
    let url = req.ws_url.trim();
    if url.is_empty() || url.contains('\r') || url.contains('\n') || url.contains('\0') {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "ws_url must be a non-empty ws://, wss://, or mdns:// URI",
        ));
    }
    if let Some(ref sig) = req.signal {
        if sig != "chime" && sig != "pink_noise" && sig != "pink_noise_burst" {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                format!("Unsupported probe signal '{}'", sig),
            ));
        }
    }
    if let Some(gain) = req.gain_dbfs {
        if !gain.is_finite() || !(-60.0..=MAX_CALIBRATION_GAIN_DBFS).contains(&gain) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                format!("gain_dbfs ({}) exceeds safe limit <= -12.0 dBFS", gain),
            ));
        }
    }
    if let Some(dur) = req.duration_ms {
        if dur == 0 || dur > 5_000 {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "duration_ms must be between 1 and 5000 ms",
            ));
        }
    }
    Ok(())
}

pub fn validate_room_name(name: &str) -> Result<(), ProtocolValidationError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 80 || trimmed.chars().any(|c| c.is_control()) {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "room_name must be 1..=80 non-control characters",
        ));
    }
    Ok(())
}

pub fn validate_roles_list(roles: &[String]) -> Result<(), ProtocolValidationError> {
    if roles.is_empty() || roles.len() > 12 {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "roles must contain between 1 and 12 speaker roles",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for role in roles {
        let norm = role.trim().to_ascii_uppercase();
        if !VALID_SPEAKER_ROLES.contains(&norm.as_str()) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                format!("Unsupported speaker role '{}'", role),
            ));
        }
        if !seen.insert(norm) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                format!("Duplicate speaker role '{}'", role),
            ));
        }
    }
    Ok(())
}

pub const VALID_HDMI_OUTPUT_MODES: &[&str] = &["auto", "pcm_only", "prefer_bitstream"];
pub const VALID_CEC_STEPS: &[&str] = &["volume_up", "volume_down", "mute_toggle"];

pub fn validate_hdmi_output_mode(mode: &str) -> Result<String, ProtocolValidationError> {
    let norm = mode.trim().to_ascii_lowercase();
    if VALID_HDMI_OUTPUT_MODES.contains(&norm.as_str()) {
        Ok(norm)
    } else {
        Err(ProtocolValidationError::new(
            "invalid_request",
            format!(
                "Unsupported hdmi_output_mode '{}'; expected auto, pcm_only, or prefer_bitstream",
                mode
            ),
        ))
    }
}

pub fn validate_cec_step(step: &str) -> Result<String, ProtocolValidationError> {
    let norm = step.trim().to_ascii_lowercase();
    if VALID_CEC_STEPS.contains(&norm.as_str()) {
        Ok(norm)
    } else {
        Err(ProtocolValidationError::new(
            "invalid_request",
            format!(
                "Unsupported cec_step '{}'; expected volume_up, volume_down, or mute_toggle",
                step
            ),
        ))
    }
}

pub fn validate_local_output_pair_request(
    req: &LocalOutputPairRequest,
) -> Result<(), ProtocolValidationError> {
    let dev = req.device_id.trim();
    if dev.is_empty()
        || dev.len() > 128
        || dev.contains("..")
        || dev.chars().any(|c| c.is_control())
    {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "device_id must be a non-empty ALSA PCM device identifier (e.g. plughw:0,3)",
        ));
    }
    validate_roles_list(&req.roles)?;
    if let Some(delay) = req.fixed_hw_delay_us {
        if !(0..=250_000).contains(&delay) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "fixed_hw_delay_us must be between 0 and 250000 us",
            ));
        }
    }
    if let Some(offset) = req.bitstream_hw_delay_offset_us {
        if !(-250_000..=500_000).contains(&offset) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "bitstream_hw_delay_offset_us must be between -250000 and 500000 us",
            ));
        }
    }
    if let Some(preroll) = req.bitstream_preroll_ms {
        if preroll > 5_000 {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "bitstream_preroll_ms must be between 0 and 5000 ms",
            ));
        }
    }
    if let Some(ref cec) = req.cec_device {
        let trimmed = cec.trim();
        if trimmed.is_empty()
            || trimmed.len() > 128
            || trimmed.contains("..")
            || trimmed.chars().any(|c| c.is_control())
        {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "cec_device must be a non-empty safe device path (e.g. /dev/cec0)",
            ));
        }
    }
    Ok(())
}

pub fn validate_local_output_probe_chime(
    req: &LocalOutputProbeChimeRequest,
) -> Result<(), ProtocolValidationError> {
    let dev = req.device_id.trim();
    if dev.is_empty() || dev.len() > 128 || dev.chars().any(|c| c.is_control()) {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "device_id must be a valid ALSA device identifier",
        ));
    }
    if let Some(ref sig) = req.signal {
        if sig != "chime" && sig != "pink_noise" && sig != "pink_noise_burst" {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                format!("Unsupported probe signal '{}'", sig),
            ));
        }
    }
    if let Some(gain) = req.gain_dbfs {
        if !gain.is_finite() || !(-60.0..=MAX_CALIBRATION_GAIN_DBFS).contains(&gain) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                format!("gain_dbfs ({}) exceeds safe limit <= -12.0 dBFS", gain),
            ));
        }
    }
    if let Some(dur) = req.duration_ms {
        if dur == 0 || dur > 5_000 {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "duration_ms must be between 1 and 5000 ms",
            ));
        }
    }
    Ok(())
}

pub fn validate_noise_provision_request(
    req: &NoiseEndpointProvisionRequest,
) -> Result<(), ProtocolValidationError> {
    let cid = req.client_id.trim();
    if cid.is_empty()
        || cid.len() > 128
        || cid.contains('/')
        || cid.contains('\\')
        || cid.contains("..")
        || cid.chars().any(|c| c.is_control())
    {
        return Err(ProtocolValidationError::new(
            "invalid_request",
            "client_id must be 1..=128 safe non-control characters without path separators",
        ));
    }
    validate_roles_list(&req.roles)?;
    if let Some(delay) = req.fixed_hw_delay_us {
        if !(0..=250_000).contains(&delay) {
            return Err(ProtocolValidationError::new(
                "invalid_request",
                "fixed_hw_delay_us must be between 0 and 250000 us",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_hdmi_output_mode_accepts_canonical_and_rejects_unknown() {
        assert_eq!(validate_hdmi_output_mode("auto").unwrap(), "auto");
        assert_eq!(validate_hdmi_output_mode(" pcm_only ").unwrap(), "pcm_only");
        assert_eq!(
            validate_hdmi_output_mode("PREFER_BITSTREAM").unwrap(),
            "prefer_bitstream"
        );
        let err = validate_hdmi_output_mode("dolby_only").unwrap_err();
        assert_eq!(err.code, "invalid_request");
    }

    #[test]
    fn validate_cec_step_accepts_canonical_and_rejects_unknown() {
        assert_eq!(validate_cec_step("volume_up").unwrap(), "volume_up");
        assert_eq!(validate_cec_step("Volume_Down").unwrap(), "volume_down");
        assert_eq!(validate_cec_step(" mute_toggle ").unwrap(), "mute_toggle");
        let err = validate_cec_step("volume_max").unwrap_err();
        assert_eq!(err.code, "invalid_request");
    }

    #[test]
    fn room_set_volume_request_defaults_when_only_cec_step_is_provided() {
        let req: RoomSetVolumeRequest =
            serde_json::from_str(r#"{"cec_step":"volume_up"}"#).unwrap();
        assert_eq!(req.volume, 0.0);
        assert!(!req.muted);
        assert_eq!(req.cec_step.as_deref(), Some("volume_up"));
    }
}
