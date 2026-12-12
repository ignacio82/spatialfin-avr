use crate::auth::{compute_tls_sas, render_qr_svg_base64, AuthError, AuthManager, PairedClientRecord};
use crate::ssrf::SsrfPolicy;
use crate::{
    validate_calibration_center_snap, validate_calibration_chime,
    validate_local_output_pair_request, validate_local_output_probe_chime,
    validate_noise_provision_request, validate_room_name, validate_speaker_pair_request,
    validate_speaker_probe_chime, ArmSyncReferenceOkPayload, ArmSyncReferenceRequest,
    AvrStatusResponse, CalibrationApplyRequest,
    CalibrationApplyResponse, CalibrationBundleResponse, CalibrationCenterSnapOkPayload,
    CalibrationCenterSnapPayload, CalibrationChimeRequest, CalibrationLipSyncChirpOkPayload,
    CalibrationLipSyncChirpPayload, CalibrationRevertResponse, CalibrationSweepAbortResponse,
    CalibrationSweepStartRequest, CalibrationSweepStartResponse, CalibrationSweepUploadMetadata,
    CalibrationSweepUploadResponse, ClientRevokeResponse, CreateRoomRequest, DeleteRoomResponse,
    DeleteSyncDelaysResponse, HealthResponse, HelloOkPayload, HelloRequest, HttpErrorResponse,
    LocalOutputPairRequest, LocalOutputProbeChimeRequest, LocalOutputsDiscoverResponse,
    MusicAssistantSettingsRequest, MusicAssistantSettingsResponse, NoiseEndpointProvisionRequest,
    NoiseEndpointProvisionResponse, PairClaimRequest, PairClaimResponse, PairPinResponse,
    PairedClientsResponse, PlaybackLoadOkPayload, PlaybackLoadRequest, PlaybackPauseOkPayload,
    PlaybackPauseRequest, PlaybackReadyOkPayload, PlaybackReadyRequest, PlaybackStallRequest,
    PlaybackVideoTimingPayload, RoomControlsUpdateRequest, RoomProfileResponse,
    RoomSetEqBypassOkPayload, RoomSetEqBypassRequest, RoomSetUpmixModeOkPayload,
    RoomSetUpmixModeRequest, RoomSetVolumeOkPayload, RoomSetVolumeRequest, RoomSummary,
    RoomsListResponse, SessionHeartbeatPayload, SessionStartOkPayload, SessionStartRequest,
    SessionStopOkPayload, SessionStopRequest, SetSyncDelayOkPayload, SetSyncDelayRequest,
    SpeakerPairRequest, SpeakerPairResponse, SpeakerProbeChimeRequest, SpeakerUnpairResponse,
    SpeakersDiscoverResponse, SpeakersListResponse, SyncReferenceRequest, SyncReferenceResponse,
    UpdateRoomRequest, WsEnvelope, WsTicketResponse,
    MAX_MULTIPART_UPLOAD_BYTES, PROTOCOL_VERSION,
};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use std::time::Duration;
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer, ExposeHeaders};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, Mutex};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct BackendError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub details: Option<serde_json::Value>,
}

impl BackendError {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            retryable: false,
            details: None,
        }
    }

    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }

    pub fn into_http_response(self) -> Response {
        (
            self.status,
            Json(HttpErrorResponse {
                error_code: self.code,
                message: self.message,
                retryable: self.retryable,
                details: self.details,
            }),
        )
            .into_response()
    }
}

#[derive(Debug, Clone)]
pub struct UploadedSweepFiles {
    pub sweep_id: String,
    pub wav_path: PathBuf,
    pub umik_cal_txt: Option<String>,
    pub metadata: CalibrationSweepUploadMetadata,
}

#[derive(Debug, Clone)]
pub struct UploadedBundleFiles {
    pub config_yaml: String,
    pub fir_wavs: Vec<(String, Vec<u8>)>,
}

/// Core server backend implemented by `bins/spatialfin-avr` (or mocks in unit tests).
pub trait ControlPlaneBackend: Send + Sync {
    fn info(&self) -> BoxFuture<'_, HelloOkPayload>;
    fn on_hello(&self, _req: HelloRequest) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn status(&self) -> BoxFuture<'_, AvrStatusResponse>;
    fn get_room_profile(&self) -> BoxFuture<'_, (RoomProfileResponse, String)>;
    fn put_room_profile(
        &self,
        if_match: Option<String>,
        profile: RoomProfileResponse,
    ) -> BoxFuture<'_, Result<(RoomProfileResponse, String), BackendError>>;

    fn on_clients_changed(&self, clients: Vec<PairedClientRecord>) -> BoxFuture<'_, ()>;
    fn is_cinema_session_active(&self) -> BoxFuture<'_, bool>;

    // WS session/playback RPC hooks
    fn session_start(
        &self,
        client_id: String,
        session_id: String,
        req: SessionStartRequest,
    ) -> BoxFuture<'_, Result<SessionStartOkPayload, BackendError>>;
    fn session_heartbeat(
        &self,
        session_id: String,
        payload: SessionHeartbeatPayload,
    ) -> BoxFuture<'_, ()>;
    fn session_stop(
        &self,
        session_id: String,
        req: SessionStopRequest,
    ) -> BoxFuture<'_, Result<SessionStopOkPayload, BackendError>>;
    fn playback_load(
        &self,
        session_id: String,
        req: PlaybackLoadRequest,
    ) -> BoxFuture<'_, Result<PlaybackLoadOkPayload, BackendError>>;
    fn playback_ready(
        &self,
        session_id: String,
        req: PlaybackReadyRequest,
    ) -> BoxFuture<'_, Result<PlaybackReadyOkPayload, BackendError>>;
    fn playback_pause(
        &self,
        session_id: String,
        req: PlaybackPauseRequest,
    ) -> BoxFuture<'_, Result<PlaybackPauseOkPayload, BackendError>>;
    fn playback_stall(
        &self,
        session_id: String,
        req: PlaybackStallRequest,
    ) -> BoxFuture<'_, Result<(), BackendError>>;
    fn playback_video_timing(
        &self,
        session_id: String,
        payload: PlaybackVideoTimingPayload,
    ) -> BoxFuture<'_, ()>;

    // Room controls
    fn set_volume(
        &self,
        req: RoomSetVolumeRequest,
    ) -> BoxFuture<'_, Result<RoomSetVolumeOkPayload, BackendError>>;
    fn set_eq_bypass(
        &self,
        req: RoomSetEqBypassRequest,
    ) -> BoxFuture<'_, Result<RoomSetEqBypassOkPayload, BackendError>>;
    fn set_upmix_mode(
        &self,
        req: RoomSetUpmixModeRequest,
    ) -> BoxFuture<'_, Result<RoomSetUpmixModeOkPayload, BackendError>>;

    // Calibration controls
    fn play_chime(&self, req: CalibrationChimeRequest) -> BoxFuture<'_, Result<(), BackendError>>;
    fn play_center_snap(
        &self,
        req: CalibrationCenterSnapPayload,
    ) -> BoxFuture<'_, Result<CalibrationCenterSnapOkPayload, BackendError>>;
    fn play_lip_sync_chirp(
        &self,
        _req: CalibrationLipSyncChirpPayload,
    ) -> BoxFuture<'_, Result<CalibrationLipSyncChirpOkPayload, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "calibration.lip_sync_chirp not implemented",
            ))
        })
    }
    fn start_sweep(
        &self,
        req: CalibrationSweepStartRequest,
    ) -> BoxFuture<'_, Result<CalibrationSweepStartResponse, BackendError>>;
    fn abort_sweep(
        &self,
        sweep_id: String,
    ) -> BoxFuture<'_, Result<CalibrationSweepAbortResponse, BackendError>>;
    fn upload_sweep(
        &self,
        files: UploadedSweepFiles,
    ) -> BoxFuture<'_, Result<CalibrationSweepUploadResponse, BackendError>>;
    fn upload_bundle(
        &self,
        bundle: UploadedBundleFiles,
    ) -> BoxFuture<'_, Result<CalibrationBundleResponse, BackendError>>;
    fn apply_calibration(
        &self,
        req: CalibrationApplyRequest,
    ) -> BoxFuture<'_, Result<CalibrationApplyResponse, BackendError>>;
    fn revert_calibration(&self) -> BoxFuture<'_, Result<CalibrationRevertResponse, BackendError>>;

    // Speaker discovery & pairing controls (Milestone 3)
    fn list_speakers(&self) -> BoxFuture<'_, Result<SpeakersListResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "GET /api/v1/speakers not implemented",
            ))
        })
    }
    fn discover_speakers(&self) -> BoxFuture<'_, Result<SpeakersDiscoverResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "GET /api/v1/speakers/discover not implemented",
            ))
        })
    }
    fn pair_speaker(
        &self,
        _req: SpeakerPairRequest,
    ) -> BoxFuture<'_, Result<SpeakerPairResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "POST /api/v1/speakers/pair not implemented",
            ))
        })
    }
    fn unpair_speaker(
        &self,
        _client_id: String,
    ) -> BoxFuture<'_, Result<SpeakerUnpairResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "DELETE /api/v1/speakers/{client_id} not implemented",
            ))
        })
    }
    fn probe_speaker_chime(
        &self,
        _req: SpeakerProbeChimeRequest,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "POST /api/v1/speakers/probe-chime not implemented",
            ))
        })
    }

    // Multi-room registry & room-scoped dispatch
    fn resolve_room_backend(
        &self,
        _room_id: Option<String>,
    ) -> BoxFuture<'_, Result<Option<Arc<dyn ControlPlaneBackend>>, BackendError>> {
        Box::pin(async { Ok(None) })
    }
    fn subscribe_room_ws_events(
        &self,
        _room_id: Option<String>,
    ) -> BoxFuture<'_, Result<Option<broadcast::Receiver<WsEnvelope>>, BackendError>> {
        Box::pin(async { Ok(None) })
    }
    fn subscribe_visualizer(
        &self,
    ) -> BoxFuture<'_, Option<tokio::sync::watch::Receiver<Option<Arc<String>>>>> {
        Box::pin(async { None })
    }
    fn list_rooms(&self) -> BoxFuture<'_, Result<RoomsListResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "GET /api/v1/rooms not implemented",
            ))
        })
    }
    fn create_room(
        &self,
        _req: CreateRoomRequest,
    ) -> BoxFuture<'_, Result<RoomSummary, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "POST /api/v1/rooms not implemented",
            ))
        })
    }
    fn update_room(
        &self,
        _room_id: String,
        _req: UpdateRoomRequest,
    ) -> BoxFuture<'_, Result<RoomSummary, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "PATCH /api/v1/rooms/{room_id} not implemented",
            ))
        })
    }
    fn delete_room(
        &self,
        _room_id: String,
    ) -> BoxFuture<'_, Result<DeleteRoomResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "DELETE /api/v1/rooms/{room_id} not implemented",
            ))
        })
    }

    // Local PC audio outputs (ALSA/HDMI) & ESP32/Noise TCP provisioning
    fn discover_local_outputs(
        &self,
    ) -> BoxFuture<'_, Result<LocalOutputsDiscoverResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "GET /api/v1/outputs/local not implemented",
            ))
        })
    }
    fn pair_local_output(
        &self,
        _req: LocalOutputPairRequest,
    ) -> BoxFuture<'_, Result<SpeakerPairResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "POST /api/v1/outputs/local/pair not implemented",
            ))
        })
    }
    fn probe_local_output_chime(
        &self,
        _req: LocalOutputProbeChimeRequest,
    ) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "POST /api/v1/outputs/local/probe-chime not implemented",
            ))
        })
    }
    fn provision_noise_endpoint(
        &self,
        _req: NoiseEndpointProvisionRequest,
    ) -> BoxFuture<'_, Result<NoiseEndpointProvisionResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "POST /api/v1/outputs/noise/provision not implemented",
            ))
        })
    }

    // Phase A: Live non-session room controls & runtime Music Assistant settings
    fn update_room_controls(
        &self,
        _req: RoomControlsUpdateRequest,
    ) -> BoxFuture<'_, Result<AvrStatusResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "POST /api/v1/room/controls not implemented",
            ))
        })
    }
    fn get_music_assistant_settings(
        &self,
    ) -> BoxFuture<'_, Result<MusicAssistantSettingsResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "GET /api/v1/settings/music-assistant not implemented",
            ))
        })
    }
    fn put_music_assistant_settings(
        &self,
        _req: MusicAssistantSettingsRequest,
    ) -> BoxFuture<'_, Result<MusicAssistantSettingsResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "PUT /api/v1/settings/music-assistant not implemented",
            ))
        })
    }

    // Phase 2: Per-output/mode/codec learned hardware sync delays
    fn set_sync_delay(
        &self,
        _client_id: String,
        _session_id: String,
        _req: SetSyncDelayRequest,
    ) -> BoxFuture<'_, Result<SetSyncDelayOkPayload, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "room.set_sync_delay not implemented",
            ))
        })
    }
    fn delete_sync_delays(
        &self,
        _key: Option<String>,
    ) -> BoxFuture<'_, Result<DeleteSyncDelaysResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "DELETE /api/v1/room/sync-delays not implemented",
            ))
        })
    }

    // Phase 3: Tone-free in-player live Auto-Sync
    fn arm_sync_reference(
        &self,
        _client_id: String,
        _session_id: String,
        _req: ArmSyncReferenceRequest,
    ) -> BoxFuture<'_, Result<ArmSyncReferenceOkPayload, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "room.arm_sync_reference not implemented",
            ))
        })
    }
    fn get_sync_reference(
        &self,
        _caller_client_id: String,
        _session_id: String,
        _req: SyncReferenceRequest,
    ) -> BoxFuture<'_, Result<SyncReferenceResponse, BackendError>> {
        Box::pin(async {
            Err(BackendError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "POST /api/v1/sessions/{session_id}/sync-reference not implemented",
            ))
        })
    }
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct PairPinQuery {
    #[serde(default)]
    pub include_qr_svg: bool,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct RevokeClientQuery {
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct RoomQuery {
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default)]
    pub visualizer: bool,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct SyncDelaysDeleteQuery {
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
}

pub fn extract_room_id(headers: &HeaderMap, query: &RoomQuery) -> Option<String> {
    query
        .room_id
        .as_deref()
        .or_else(|| {
            headers
                .get("X-Avr-Room-Id")
                .and_then(|v| v.to_str().ok())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

pub async fn resolve_backend_for_room(
    state: &ControlPlaneState,
    room_id: Option<String>,
) -> Result<Arc<dyn ControlPlaneBackend>, Response> {
    match state.backend.resolve_room_backend(room_id).await {
        Ok(Some(scoped)) => Ok(scoped),
        Ok(None) => Ok(state.backend.clone()),
        Err(err) => Err(err.into_http_response()),
    }
}

pub struct ControlPlaneState {
    pub started_at: Instant,
    pub advertised_host: String,
    pub advertised_port: u16,
    pub use_tls: bool,
    pub tls_spki_sha256: Option<String>,
    pub cors_origins: Vec<String>,
    pub temp_dir: PathBuf,
    pub local_admin_secret: Option<String>,
    pub ssrf_policy: SsrfPolicy,
    pub auth: Mutex<AuthManager>,
    pub backend: Arc<dyn ControlPlaneBackend>,
    pub ws_events_tx: broadcast::Sender<WsEnvelope>,
    pub ws_observer_count: std::sync::atomic::AtomicUsize,
    pub ws_visualizer_observer_count: std::sync::atomic::AtomicUsize,
}

/// Parses and validates a comma-separated `SPATIALFIN_AVR_CORS_ORIGINS` allowlist.
/// Fails closed on wildcards (`*`), malformed origins, or non-http(s) schemes.
pub fn validate_cors_origins(raw: &str) -> Result<Vec<String>, String> {
    let mut normalized = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "*" || trimmed.contains('*') {
            return Err("Wildcard '*' is not allowed in SPATIALFIN_AVR_CORS_ORIGINS".to_string());
        }
        let parsed = url::Url::parse(trimmed)
            .map_err(|e| format!("Invalid CORS origin '{}': {}", trimmed, e))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(format!(
                "CORS origin '{}' must use http or https scheme",
                trimmed
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(format!("CORS origin '{}' must not contain credentials", trimmed));
        }
        if parsed.query().is_some()
            || parsed.fragment().is_some()
            || (!parsed.path().is_empty() && parsed.path() != "/")
        {
            return Err(format!(
                "CORS origin '{}' must be an exact origin without path/query/fragment",
                trimmed
            ));
        }
        let Some(host) = parsed.host_str() else {
            return Err(format!("CORS origin '{}' is missing a host", trimmed));
        };
        let origin = match parsed.port() {
            Some(port) => format!("{}://{}:{}", parsed.scheme(), host, port),
            None => format!("{}://{}", parsed.scheme(), host),
        };
        if !normalized.contains(&origin) {
            normalized.push(origin);
        }
    }
    Ok(normalized)
}

const WEB_UI_HTML: &str = include_str!("web_ui.html");

pub fn build_router(state: Arc<ControlPlaneState>) -> Router {
    let cors_origins = state.cors_origins.clone();
    let router = Router::new()
        .route("/", get(web_ui_handler))
        .route("/ui", get(web_ui_handler))
        .route("/health", get(health_handler))
        .route("/api/v1/info", get(info_handler))
        .route("/api/v1/pair/pin", post(pair_pin_handler))
        .route("/api/v1/pair/claim", post(pair_claim_handler))
        .route("/api/v1/ws/ticket", post(ws_ticket_handler))
        .route("/api/v1/clients", get(list_clients_handler))
        .route("/api/v1/clients/{client_id}", delete(revoke_client_handler))
        .route("/api/v1/status", get(status_handler))
        .route("/api/v1/room/controls", post(room_controls_handler))
        .route("/api/v1/room/sync-delays", delete(delete_sync_delays_handler))
        .route(
            "/api/v1/sessions/{session_id}/sync-reference",
            post(sync_reference_handler),
        )
        .route("/api/v1/room/profile", get(get_room_profile_handler).put(put_room_profile_handler))
        .route(
            "/api/v1/settings/music-assistant",
            get(get_music_assistant_settings_handler).put(put_music_assistant_settings_handler),
        )
        .route("/api/v1/calibration/chime", post(calibration_chime_handler))
        .route("/api/v1/calibration/center-snap", post(calibration_center_snap_handler))
        .route("/api/v1/calibration/sweeps", post(calibration_sweep_start_handler))
        .route("/api/v1/calibration/sweeps/{sweep_id}", delete(calibration_sweep_abort_handler))
        .route(
            "/api/v1/calibration/sweeps/{sweep_id}/upload",
            post(calibration_sweep_upload_handler)
                .layer(DefaultBodyLimit::max(MAX_MULTIPART_UPLOAD_BYTES as usize + 1024 * 1024)),
        )
        .route(
            "/api/v1/calibration/bundles",
            post(calibration_bundle_upload_handler)
                .layer(DefaultBodyLimit::max(MAX_MULTIPART_UPLOAD_BYTES as usize + 1024 * 1024)),
        )
        .route("/api/v1/calibration/apply", post(calibration_apply_handler))
        .route("/api/v1/calibration/revert", post(calibration_revert_handler))
        .route("/api/v1/speakers", get(list_speakers_handler))
        .route("/api/v1/speakers/discover", get(discover_speakers_handler))
        .route("/api/v1/speakers/pair", post(pair_speaker_handler))
        .route("/api/v1/speakers/probe-chime", post(probe_speaker_chime_handler))
        .route("/api/v1/speakers/{client_id}", delete(unpair_speaker_handler))
        .route("/api/v1/rooms", get(list_rooms_handler).post(create_room_handler))
        .route(
            "/api/v1/rooms/{room_id}",
            patch(update_room_handler).delete(delete_room_handler),
        )
        .route("/api/v1/outputs/local", get(discover_local_outputs_handler))
        .route("/api/v1/outputs/local/pair", post(pair_local_output_handler))
        .route(
            "/api/v1/outputs/local/probe-chime",
            post(probe_local_output_chime_handler),
        )
        .route(
            "/api/v1/outputs/noise/provision",
            post(provision_noise_endpoint_handler),
        )
        .route("/ws/v1/control", get(crate::ws::ws_upgrade_handler))
        .with_state(state);

    if cors_origins.is_empty() {
        return router;
    }

    let origin_header_values: Vec<HeaderValue> = cors_origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    let cors_layer = CorsLayer::new()
        .allow_origin(AllowOrigin::list(origin_header_values))
        .allow_methods(AllowMethods::list([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ]))
        .allow_headers(AllowHeaders::list([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::IF_MATCH,
            HeaderName::from_static("x-avr-room-id"),
            HeaderName::from_static("x-avr-local-admin"),
        ]))
        .expose_headers(ExposeHeaders::list([
            header::ETAG,
            HeaderName::from_static("x-ref-start-avr-us"),
            HeaderName::from_static("x-ref-sample-rate-hz"),
            HeaderName::from_static("x-barrier-seq"),
            HeaderName::from_static("x-drift-edit-epoch"),
            HeaderName::from_static("x-applied-hw-delay-us"),
            HeaderName::from_static("x-air-flight-us"),
            HeaderName::from_static("x-output-mode"),
            HeaderName::from_static("x-codec-family"),
        ]))
        .max_age(Duration::from_secs(600));

    let allowed_arc = Arc::new(cors_origins);
    router
        .layer(cors_layer)
        .layer(middleware::from_fn_with_state(
            allowed_arc,
            pna_preflight_middleware,
        ))
}

async fn pna_preflight_middleware(
    State(allowed_origins): State<Arc<Vec<String>>>,
    req: Request,
    next: Next,
) -> Response {
    let req_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .map(String::from);
    let wants_pna = req
        .headers()
        .get("access-control-request-private-network")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let is_options = req.method() == Method::OPTIONS;

    let mut resp = next.run(req).await;
    if is_options && wants_pna {
        if let Some(origin) = req_origin {
            if allowed_origins.iter().any(|o| o.eq_ignore_ascii_case(&origin)) {
                resp.headers_mut().insert(
                    HeaderName::from_static("access-control-allow-private-network"),
                    HeaderValue::from_static("true"),
                );
                resp.headers_mut().append(
                    header::VARY,
                    HeaderValue::from_static("Access-Control-Request-Private-Network"),
                );
            }
        }
    }
    resp
}

pub async fn authorize_headers(
    state: &ControlPlaneState,
    headers: &HeaderMap,
) -> Result<String, Response> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or("");
    let auth = state.auth.lock().await;
    auth.verify_bearer(token).ok_or_else(|| {
        BackendError::new(
            StatusCode::UNAUTHORIZED,
            "auth_invalid",
            "Missing or invalid Bearer token",
        )
        .into_http_response()
    })
}

fn sanitize_csp_host(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::HOST)?.to_str().ok()?.trim();
    if raw.is_empty() || raw.len() > 253 {
        return None;
    }
    if raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        Some(raw.to_string())
    } else {
        None
    }
}

async fn web_ui_handler(headers: HeaderMap) -> Response {
    let connect_src = match sanitize_csp_host(&headers) {
        Some(host) => format!("'self' ws://{host} wss://{host}"),
        None => "'self'".to_string(),
    };
    let csp = format!(
        "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src 'self' data:; connect-src {connect_src}; frame-ancestors 'none'"
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY")),
            (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_str(&csp).unwrap_or_else(|_| {
                    HeaderValue::from_static(
                        "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'",
                    )
                }),
            ),
        ],
        WEB_UI_HTML,
    )
        .into_response()
}

async fn health_handler(State(state): State<Arc<ControlPlaneState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        uptime_s: state.started_at.elapsed().as_secs(),
    })
}

async fn info_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    Json(backend.info().await).into_response()
}

async fn pair_pin_handler(
    State(state): State<Arc<ControlPlaneState>>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
    Query(query): Query<PairPinQuery>,
) -> Response {
    let peer_is_loopback = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().is_loopback())
        .unwrap_or(false);
    let local_admin_ok = peer_is_loopback
        && state.local_admin_secret.as_deref().is_some_and(|expected| {
            headers
                .get("X-Avr-Local-Admin")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|got| !expected.is_empty() && got == expected)
        });
    if !local_admin_ok {
        if let Err(resp) = authorize_headers(&state, &headers).await {
            return resp;
        }
    }
    let mut auth = state.auth.lock().await;
    let spki = if state.use_tls {
        state.tls_spki_sha256.clone()
    } else {
        None
    };
    match auth.arm_pin_with_tls(
        &state.advertised_host,
        state.advertised_port,
        state.use_tls,
        spki.as_deref(),
    ) {
        Ok((pin, qr_uri, expires_at_s)) => {
            let qr_svg_b64 = if query.include_qr_svg {
                render_qr_svg_base64(&qr_uri)
            } else {
                None
            };
            let tls_sas = spki.as_deref().and_then(compute_tls_sas);
            Json(PairPinResponse {
                pin,
                qr_uri,
                expires_at_s,
                qr_svg_b64,
                tls_spki_sha256: spki,
                tls_sas,
            })
            .into_response()
        }
        Err(AuthError::PairingDisabled) => BackendError::new(
            StatusCode::FORBIDDEN,
            "pairing_disabled",
            "Pairing is disabled while static SPATIALFIN_AVR_TOKEN is configured",
        )
        .into_http_response(),
        Err(_) => BackendError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Failed to arm pairing PIN",
        )
        .into_http_response(),
    }
}

async fn ws_ticket_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
) -> Response {
    let client_id = match authorize_headers(&state, &headers).await {
        Ok(cid) => cid,
        Err(resp) => return resp,
    };
    let mut auth = state.auth.lock().await;
    let (ticket, expires_in_s) = auth.issue_ws_ticket(&client_id);
    Json(WsTicketResponse {
        ticket,
        expires_in_s,
    })
    .into_response()
}

async fn pair_claim_handler(
    State(state): State<Arc<ControlPlaneState>>,
    extensions: axum::http::Extensions,
    Json(req): Json<PairClaimRequest>,
) -> Response {
    let peer_ip = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
        .unwrap_or_else(|| IpAddr::from([127, 0, 0, 1]));

    let (token, server_id, clients_snapshot) = {
        let mut auth = state.auth.lock().await;
        match auth.claim_pin(peer_ip, &req.pin, &req.client_id, &req.client_name) {
            Ok((tok, _rec)) => (tok, auth.server_id().to_string(), auth.paired_clients()),
            Err(AuthError::PairingDisabled) => {
                return BackendError::new(
                    StatusCode::FORBIDDEN,
                    "pairing_disabled",
                    "Pairing is disabled while static SPATIALFIN_AVR_TOKEN is configured",
                )
                .into_http_response();
            }
            Err(AuthError::RateLimited { retry_after_s }) => {
                let mut resp = BackendError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limited",
                    "Too many failed pairing attempts",
                )
                .retryable()
                .into_http_response();
                if let Ok(val) = HeaderValue::from_str(&retry_after_s.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, val);
                }
                return resp;
            }
            Err(AuthError::PinExpired) => {
                return BackendError::new(
                    StatusCode::UNAUTHORIZED,
                    "pin_expired",
                    "Pairing PIN has expired; arm a new PIN on the AVR host",
                )
                .retryable()
                .into_http_response();
            }
            Err(AuthError::PinInvalid) | Err(AuthError::Unauthorized) => {
                return BackendError::new(
                    StatusCode::UNAUTHORIZED,
                    "pin_invalid",
                    "Invalid pairing PIN",
                )
                .into_http_response();
            }
        }
    };

    state.backend.on_clients_changed(clients_snapshot).await;
    Json(PairClaimResponse {
        avr_token: token,
        server_id,
        client_id: req.client_id,
        protocol_version: PROTOCOL_VERSION,
    })
    .into_response()
}

async fn list_clients_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
) -> Response {
    let caller_id = match authorize_headers(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let auth = state.auth.lock().await;
    let clients = auth.paired_client_summaries(Some(&caller_id));
    Json(PairedClientsResponse { clients }).into_response()
}

async fn revoke_client_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Path(client_id): Path<String>,
    Query(query): Query<RevokeClientQuery>,
) -> Response {
    let caller_id = match authorize_headers(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if client_id == "static-admin" {
        return BackendError::new(
            StatusCode::FORBIDDEN,
            "cannot_revoke_static_admin",
            "Cannot revoke the static SPATIALFIN_AVR_TOKEN administrator",
        )
        .into_http_response();
    }
    if caller_id == client_id && !query.force {
        return BackendError::new(
            StatusCode::CONFLICT,
            "cannot_revoke_self",
            "Pass ?force=true to revoke the currently authenticated client",
        )
        .into_http_response();
    }
    let (revoked, snapshot) = {
        let mut auth = state.auth.lock().await;
        let ok = auth.revoke_client(&client_id);
        (ok, auth.paired_clients())
    };
    if revoked {
        state.backend.on_clients_changed(snapshot).await;
    }
    Json(ClientRevokeResponse { revoked }).into_response()
}

async fn room_controls_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<RoomControlsUpdateRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match backend.update_room_controls(req).await {
        Ok(status) => Json(status).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn get_music_assistant_settings_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    match state.backend.get_music_assistant_settings().await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn put_music_assistant_settings_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Json(req): Json<MusicAssistantSettingsRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    match state.backend.put_music_assistant_settings(req).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn status_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    Json(backend.status().await).into_response()
}

async fn delete_sync_delays_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<SyncDelaysDeleteQuery>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let room_id = query
        .room_id
        .as_deref()
        .or_else(|| headers.get("X-Avr-Room-Id").and_then(|v| v.to_str().ok()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let backend = match resolve_backend_for_room(&state, room_id).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let key = query
        .key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    match backend.delete_sync_delays(key).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn sync_reference_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(query): Query<RoomQuery>,
    Json(req): Json<SyncReferenceRequest>,
) -> Response {
    let caller_id = match authorize_headers(&state, &headers).await {
        Ok(cid) => cid,
        Err(resp) => return resp,
    };
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match backend.get_sync_reference(caller_id, session_id, req).await {
        Ok(slice) => {
            let mut resp = (StatusCode::OK, slice.pcm_8k_le_i16).into_response();
            let h = resp.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            if let Ok(v) = HeaderValue::from_str(&slice.ref_start_avr_us.to_string()) {
                h.insert(HeaderName::from_static("x-ref-start-avr-us"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&slice.sample_rate_hz.to_string()) {
                h.insert(HeaderName::from_static("x-ref-sample-rate-hz"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&slice.barrier_seq.to_string()) {
                h.insert(HeaderName::from_static("x-barrier-seq"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&slice.drift_edit_epoch.to_string()) {
                h.insert(HeaderName::from_static("x-drift-edit-epoch"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&slice.applied_hw_delay_us.to_string()) {
                h.insert(HeaderName::from_static("x-applied-hw-delay-us"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&slice.air_flight_us.to_string()) {
                h.insert(HeaderName::from_static("x-air-flight-us"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&slice.output_mode) {
                h.insert(HeaderName::from_static("x-output-mode"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&slice.codec_family) {
                h.insert(HeaderName::from_static("x-codec-family"), v);
            }
            resp
        }
        Err(err) => err.into_http_response(),
    }
}

async fn get_room_profile_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let (profile, etag) = backend.get_room_profile().await;
    let mut resp = Json(profile).into_response();
    if let Ok(val) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, val);
    }
    resp
}

async fn put_room_profile_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(profile): Json<RoomProfileResponse>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let if_match = headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    match backend.put_room_profile(if_match, profile).await {
        Ok((updated, etag)) => {
            let mut resp = Json(updated).into_response();
            if let Ok(val) = HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(header::ETAG, val);
            }
            resp
        }
        Err(err) => err.into_http_response(),
    }
}

async fn calibration_chime_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<CalibrationChimeRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before running calibration chimes",
        )
        .into_http_response();
    }
    if let Err(v) = validate_calibration_chime(&req) {
        return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message).into_http_response();
    }
    match backend.play_chime(req).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn calibration_center_snap_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<CalibrationCenterSnapPayload>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Err(v) = validate_calibration_center_snap(&req) {
        return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message).into_http_response();
    }
    match backend.play_center_snap(req).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn calibration_sweep_start_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<CalibrationSweepStartRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before starting calibration sweeps",
        )
        .into_http_response();
    }
    match backend.start_sweep(req).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn calibration_sweep_abort_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Path(sweep_id): Path<String>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match backend.abort_sweep(sweep_id).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn calibration_sweep_upload_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Path(sweep_id): Path<String>,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before uploading calibration sweeps",
        )
        .into_http_response();
    }

    let _ = tokio::fs::create_dir_all(&state.temp_dir).await;
    let wav_path = state
        .temp_dir
        .join(format!("upload_{}_{}.wav", sweep_id, uuid::Uuid::new_v4()));
    let mut got_wav = false;
    let mut umik_cal_txt: Option<String> = None;
    let mut metadata: Option<CalibrationSweepUploadMetadata> = None;
    let mut total_bytes: u64 = 0;

    while let Ok(Some(mut field)) = multipart.next_field().await {
        let field_name = field.name().unwrap_or("").to_string();
        match field_name.as_str() {
            "recording_wav" => {
                let mut file = match tokio::fs::File::create(&wav_path).await {
                    Ok(f) => f,
                    Err(e) => {
                        return BackendError::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "io_error",
                            format!("Failed creating sweep staging file: {e}"),
                        )
                        .into_http_response();
                    }
                };
                while let Ok(Some(chunk)) = field.chunk().await {
                    total_bytes += chunk.len() as u64;
                    if total_bytes > MAX_MULTIPART_UPLOAD_BYTES {
                        let _ = tokio::fs::remove_file(&wav_path).await;
                        return BackendError::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "payload_too_large",
                            "Calibration sweep upload exceeded 64 MiB cap",
                        )
                        .into_http_response();
                    }
                    if let Err(e) = file.write_all(&chunk).await {
                        let _ = tokio::fs::remove_file(&wav_path).await;
                        return BackendError::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "io_error",
                            format!("Write failure: {e}"),
                        )
                        .into_http_response();
                    }
                }
                let _ = file.flush().await;
                got_wav = true;
            }
            "umik_cal_txt" => {
                if let Ok(txt) = field.text().await {
                    umik_cal_txt = Some(txt);
                }
            }
            "metadata_json" => {
                if let Ok(raw) = field.text().await {
                    metadata = serde_json::from_str(&raw).ok();
                }
            }
            _ => {}
        }
    }

    if !got_wav {
        let _ = tokio::fs::remove_file(&wav_path).await;
        return BackendError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing recording_wav multipart field",
        )
        .into_http_response();
    }

    let meta = metadata.unwrap_or(CalibrationSweepUploadMetadata {
        mic_angle_deg: 90,
        mic_serial: "unknown".to_string(),
        capture_platform: "unknown".to_string(),
    });
    let result = backend
        .upload_sweep(UploadedSweepFiles {
            sweep_id,
            wav_path: wav_path.clone(),
            umik_cal_txt,
            metadata: meta,
        })
        .await;
    let _ = tokio::fs::remove_file(&wav_path).await;

    match result {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn calibration_bundle_upload_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before uploading calibration bundles",
        )
        .into_http_response();
    }

    let mut config_yaml: Option<String> = None;
    let mut fir_wavs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total_bytes: u64 = 0;

    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        let file_name = field.file_name().map(String::from);
        let bytes = match field.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return BackendError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!("Malformed multipart payload: {e}"),
                )
                .into_http_response();
            }
        };
        total_bytes += bytes.len() as u64;
        if total_bytes > MAX_MULTIPART_UPLOAD_BYTES {
            return BackendError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "Calibration bundle upload exceeded 64 MiB cap",
            )
            .into_http_response();
        }
        if name == "config_yaml" {
            config_yaml = String::from_utf8(bytes.to_vec()).ok();
        } else if name == "fir_wavs" || name == "fir_wavs[]" {
            let fname = file_name.unwrap_or_else(|| format!("fir_{}.wav", fir_wavs.len()));
            fir_wavs.push((fname, bytes.to_vec()));
        }
    }

    let Some(yaml) = config_yaml else {
        return BackendError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing config_yaml multipart field",
        )
        .into_http_response();
    };

    match backend
        .upload_bundle(UploadedBundleFiles {
            config_yaml: yaml,
            fir_wavs,
        })
        .await
    {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn calibration_apply_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<CalibrationApplyRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before applying calibration",
        )
        .into_http_response();
    }
    match backend.apply_calibration(req).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn calibration_revert_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before reverting calibration",
        )
        .into_http_response();
    }
    match backend.revert_calibration().await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn list_speakers_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match backend.list_speakers().await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn discover_speakers_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match backend.discover_speakers().await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn pair_speaker_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<SpeakerPairRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before modifying paired speakers",
        )
        .into_http_response();
    }
    if let Err(v) = validate_speaker_pair_request(&req) {
        return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message).into_http_response();
    }
    match backend.pair_speaker(req).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn unpair_speaker_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Path(client_id): Path<String>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before removing paired speakers",
        )
        .into_http_response();
    }
    match backend.unpair_speaker(client_id).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn probe_speaker_chime_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<SpeakerProbeChimeRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before probing speakers",
        )
        .into_http_response();
    }
    if let Err(v) = validate_speaker_probe_chime(&req) {
        return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message).into_http_response();
    }
    match backend.probe_speaker_chime(req).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn list_rooms_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    match state.backend.list_rooms().await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn create_room_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Json(req): Json<CreateRoomRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    if let Err(v) = validate_room_name(&req.room_name) {
        return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message).into_http_response();
    }
    match state.backend.create_room(req).await {
        Ok(ok) => (StatusCode::CREATED, Json(ok)).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn update_room_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Json(req): Json<UpdateRoomRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    if let Some(ref name) = req.room_name {
        if let Err(v) = validate_room_name(name) {
            return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message)
                .into_http_response();
        }
    }
    match state.backend.update_room(room_id, req).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn delete_room_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    match state.backend.delete_room(room_id).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn discover_local_outputs_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    match state.backend.discover_local_outputs().await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn pair_local_output_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<LocalOutputPairRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before modifying local outputs",
        )
        .into_http_response();
    }
    if let Err(v) = validate_local_output_pair_request(&req) {
        return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message).into_http_response();
    }
    match backend.pair_local_output(req).await {
        Ok(ok) => Json(ok).into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn probe_local_output_chime_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Json(req): Json<LocalOutputProbeChimeRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    if let Err(v) = validate_local_output_probe_chime(&req) {
        return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message).into_http_response();
    }
    match state.backend.probe_local_output_chime(req).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => err.into_http_response(),
    }
}

async fn provision_noise_endpoint_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    Json(req): Json<NoiseEndpointProvisionRequest>,
) -> Response {
    if let Err(resp) = authorize_headers(&state, &headers).await {
        return resp;
    }
    let backend = match resolve_backend_for_room(&state, extract_room_id(&headers, &query)).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if backend.is_cinema_session_active().await {
        return BackendError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "Stop active cinema playback before provisioning Noise endpoints",
        )
        .into_http_response();
    }
    if let Err(v) = validate_noise_provision_request(&req) {
        return BackendError::new(StatusCode::BAD_REQUEST, v.code, v.message).into_http_response();
    }
    match backend.provision_noise_endpoint(req).await {
        Ok(ok) => (StatusCode::CREATED, Json(ok)).into_response(),
        Err(err) => err.into_http_response(),
    }
}
