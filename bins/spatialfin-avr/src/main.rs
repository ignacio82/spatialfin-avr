use avr_protocol::auth::{AuthManager, PairedClientRecord};
use avr_protocol::http::{
    build_router, BackendError, BoxFuture, ControlPlaneBackend, ControlPlaneState,
    UploadedBundleFiles, UploadedSweepFiles,
};
use avr_protocol::mdns::MdnsAdvertiser;
use avr_protocol::{
    clock_boottime_us, default_advertised_codecs, AvrStatusResponse, CalibrationApplyRequest,
    CalibrationApplyResponse, CalibrationBundleResponse, CalibrationCenterSnapOkPayload,
    CalibrationCenterSnapPayload, CalibrationChimeRequest, CalibrationRevertResponse,
    CalibrationSweepAbortResponse, CalibrationSweepStartRequest, CalibrationSweepStartResponse,
    CalibrationSweepUploadResponse, HelloOkPayload, PlaybackLoadOkPayload, PlaybackLoadRequest,
    PlaybackPauseOkPayload, PlaybackPauseRequest, PlaybackReadyOkPayload, PlaybackReadyRequest,
    PlaybackResyncRequiredPayload, PlaybackStallRequest, PlaybackVideoTimingPayload,
    RedactedSecret, RoomProfileResponse, RoomProfileUpdatedPayload, RoomSetEqBypassOkPayload,
    RoomSetEqBypassRequest, RoomSetUpmixModeOkPayload, RoomSetUpmixModeRequest,
    RoomSetVolumeOkPayload, RoomSetVolumeRequest, RoomStateChangedPayload,
    SessionHeartbeatPayload, SessionReleasedPayload, SessionStartOkPayload, SessionStartRequest,
    SessionStopOkPayload, SessionStopRequest, WsEnvelope, BUS_SAMPLE_RATE_HZ,
    DEFAULT_HEARTBEAT_TTL_MS, DEFAULT_MAX_SAFE_VOLUME, DEFAULT_PAUSE_IDLE_RELEASE_MS,
    DEFAULT_SENDSPIN_BUFFER_US, DEFAULT_VIDEO_TIMING_CADENCE_HZ, MAX_SPEAKER_SLOTS,
    PROTOCOL_VERSION,
};
use axum::http::StatusCode;
use clap::{Parser, Subcommand};
use serde_json::json;
use spatialfin_avr::calibration_tier1::import_camilladsp_bundle;
use spatialfin_avr::calibration_tier2::{
    build_sweep_plan, solve_tier2_sweep, ActiveSweepPlan, CalibrationDraftState,
};
use spatialfin_avr::config::AvrConfig;
use spatialfin_avr::dsp::{
    compute_causal_launch, RoomEqProfile, TheaterDspEngine, VideoDriftController,
};
use spatialfin_avr::ma_bridge::MusicAssistantHandoffAdapter;
use spatialfin_avr::runtime::{
    spawn_session_pipeline, ActivePipelineHandle, LiveRuntimeControl, PipelineLaunchParams,
};
use spatialfin_avr::sendspin::{
    spawn_sendspin_tcp_server, DownstreamEndpoint, EndpointEvent, SendspinDownstreamBridge,
    SendspinLiveHub,
};
use spatialfin_avr::sendspin_ws::{
    SendspinWsEndpointConfig, SendspinWsSessionManager, DEFAULT_WS_FIXED_HW_DELAY_US,
};
use spatialfin_avr::storage::{AvrStorage, PersistedAvrState};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex, RwLock};
use tracing::{info, warn};

#[derive(Parser)]
#[command(name = "spatialfin-avr", version, about = "SpatialFin Standalone Theater Audio AVR Service")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the standalone AVR HTTP/WS control plane, DSP engine, and Sendspin server.
    Serve,
    /// Arm a 120s single-use 6-digit pairing PIN against a running local daemon (or print static mode status).
    PairPin {
        #[arg(long, env = "SPATIALFIN_AVR_TOKEN")]
        token: Option<String>,
    },
    /// Provision a downstream Sendspin 1.0 Noise KKpsk2 endpoint PSK in /data/sendspin_keys.json.
    SendspinPair {
        #[arg(long)]
        client_id: String,
        #[arg(long, value_delimiter = ',')]
        roles: Vec<String>,
        #[arg(long, default_value = "wired_front_multich")]
        tier: String,
        #[arg(long, default_value_t = 12_000)]
        fixed_hw_delay_us: i64,
    },
    /// Pair a standard Sendspin 1.0 WebSocket speaker (e.g. ESPHome Voice PE) in sendspin_keys.json & room_profile.
    SendspinWsPair {
        #[arg(long)]
        client_id: String,
        #[arg(long)]
        url: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_delimiter = ',', default_value = "MONO")]
        roles: Vec<String>,
        #[arg(long, default_value_t = DEFAULT_WS_FIXED_HW_DELAY_US)]
        fixed_hw_delay_us: i64,
    },
    /// Probe http://127.0.0.1:$SPATIALFIN_AVR_PORT/health for Docker HEALTHCHECK.
    Healthcheck,
}

struct ActiveCinemaSession {
    session_id: String,
    _owner_client_id: String,
    barrier_seq: u64,
    state: String,
    source_codec: String,
    audio_stream_index: i32,
    stream_url: String,
    jellyfin_token: Option<RedactedSecret>,
    target_pts_us: i64,
    last_heartbeat: Instant,
    paused_since: Option<Instant>,
}

struct DaemonInner {
    persisted: PersistedAvrState,
    dsp: TheaterDspEngine,
    sendspin: SendspinDownstreamBridge,
    ws_endpoints: Vec<SendspinWsEndpointConfig>,
    ma_bridge: MusicAssistantHandoffAdapter,
    active_session: Option<ActiveCinemaSession>,
    active_pipeline: Option<ActivePipelineHandle>,
    active_eq_profile: RoomEqProfile,
    backup_eq_profile: Option<RoomEqProfile>,
    draft_eq_profile: Option<RoomEqProfile>,
    active_sweep: Option<ActiveSweepPlan>,
    tier2_draft: Option<CalibrationDraftState>,
    master_volume: f64,
    muted: bool,
    upmix_mode: String,
}

struct AvrDaemonBackend {
    storage: AvrStorage,
    ssrf_policy: avr_protocol::ssrf::SsrfPolicy,
    live_hub: SendspinLiveHub,
    ws_manager: SendspinWsSessionManager,
    live_control: Arc<LiveRuntimeControl>,
    shared_drift: Arc<std::sync::Mutex<VideoDriftController>>,
    inner: Arc<Mutex<DaemonInner>>,
    ws_tx: broadcast::Sender<WsEnvelope>,
}

impl AvrDaemonBackend {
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

    async fn shutdown_gracefully(&self) {
        let released_sid = {
            let mut g = self.inner.lock().await;
            if let Some(p) = g.active_pipeline.take() {
                p.stop();
            }
            let sid = g.active_session.take().map(|mut s| {
                // Explicit secret zeroization before drop
                s.jellyfin_token = None;
                s.session_id
            });
            g.sendspin.stream_clear_all();
            self.live_hub.broadcast_stream_clear();
            g.ma_bridge.on_cinema_session_stop();
            sid
        };
        self.ws_manager.disconnect_all().await;
        if let Some(sid) = released_sid {
            self.broadcast(
                "session.released",
                Some(sid),
                serde_json::to_value(SessionReleasedPayload {
                    reason: "server_shutdown".to_string(),
                })
                .unwrap_or_else(|_| json!({})),
            );
        }
    }

    async fn run_watchdog_tick(&self) {
        let now = Instant::now();
        let mut released: Option<(String, &'static str)> = None;
        let endpoint_events: Vec<EndpointEvent>;
        let mut telemetry_to_send: Option<(String, avr_protocol::TelemetrySessionPayload)> = None;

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
                    released = Some((s.session_id.clone(), "heartbeat_timeout"));
                } else if s.paused_since.is_some_and(|p| {
                    now.saturating_duration_since(p)
                        > Duration::from_millis(DEFAULT_PAUSE_IDLE_RELEASE_MS)
                }) {
                    released = Some((s.session_id.clone(), "pause_idle_timeout"));
                }
            }

            if let Some((ref sid, reason)) = released {
                warn!("Watchdog releasing session_id={} reason={}", sid, reason);
                if let Some(p) = g.active_pipeline.take() {
                    p.stop();
                }
                if let Some(mut s) = g.active_session.take() {
                    s.jellyfin_token = None;
                }
                g.sendspin.stream_clear_all();
                self.live_hub.broadcast_stream_clear();
                g.ma_bridge.on_cinema_session_stop();
            } else if let Some(ref s) = g.active_session {
                let is_truehd = s.source_codec.eq_ignore_ascii_case("truehd");
                let (drift_us, ppm) = self
                    .shared_drift
                    .lock()
                    .map(|d| (d.last_drift_us(), d.current_ppm()))
                    .unwrap_or((0, 0.0));
                telemetry_to_send = Some((
                    s.session_id.clone(),
                    avr_protocol::TelemetrySessionPayload {
                        state: s.state.clone(),
                        codec_active: s.source_codec.clone(),
                        renderer_mode: if is_truehd { "truehd_vbap" } else { "bed" }.to_string(),
                        active_decode_chain: format!(
                            "{} -> {}({}) -> rust-dsp -> sendspin",
                            s.source_codec,
                            if is_truehd { "truehd+vbap" } else { "ffmpeg-bed" },
                            g.persisted.room_profile.layout
                        ),
                        fallback_active: false,
                        fallback_reason: None,
                        drift_us,
                        resampler_ppm: ppm,
                        dsp_group_delay_us: g.dsp.dsp_group_delay_us(),
                        master_volume: g.master_volume,
                        muted: g.muted,
                        eq_bypass: g.dsp.eq_bypass(),
                        upmix_mode: g.upmix_mode.clone(),
                        ma_zone_state: g.ma_bridge.state.as_str().to_string(),
                        speakers: g.sendspin.speaker_telemetry(),
                    },
                ));
            }
        }

        for ev in endpoint_events {
            match ev {
                EndpointEvent::Degraded {
                    role,
                    client_id,
                    reason,
                } => {
                    let rerouted = spatialfin_avr::dsp::static_neighbor_targets(&role)
                        .iter()
                        .filter_map(|&idx| spatialfin_avr::spatial::LOGICAL_ROLE_NAMES.get(idx))
                        .map(|s| s.to_string())
                        .collect();
                    self.broadcast(
                        "speaker.degraded",
                        None,
                        serde_json::to_value(avr_protocol::SpeakerDegradedPayload {
                            role,
                            client_id,
                            rerouted_to_roles: rerouted,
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

        if let Some((sid, reason)) = released {
            self.ws_manager.disconnect_all().await;
            self.broadcast(
                "session.released",
                Some(sid),
                serde_json::to_value(SessionReleasedPayload {
                    reason: reason.to_string(),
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

impl ControlPlaneBackend for AvrDaemonBackend {
    fn info(&self) -> BoxFuture<'_, HelloOkPayload> {
        Box::pin(async move {
            let g = self.inner.lock().await;
            let mut caps = BTreeMap::new();
            caps.insert("truehd_atmos_vbap".to_string(), json!(true));
            caps.insert("dts_height_upmix".to_string(), json!(false));
            caps.insert("tier1_camilladsp_import".to_string(), json!(true));
            caps.insert("tier2_umik1_solver".to_string(), json!(true));
            HelloOkPayload {
                protocol_version: PROTOCOL_VERSION,
                server_id: g.persisted.server_id.clone(),
                server_name: g.persisted.room_profile.room_name.clone(),
                software_version: env!("CARGO_PKG_VERSION").to_string(),
                layout: g.persisted.room_profile.layout.clone(),
                bus_sample_rate_hz: BUS_SAMPLE_RATE_HZ,
                sendspin_buffer_us: DEFAULT_SENDSPIN_BUFFER_US,
                max_safe_volume: DEFAULT_MAX_SAFE_VOLUME,
                heartbeat_ttl_ms: DEFAULT_HEARTBEAT_TTL_MS,
                pause_idle_release_ms: DEFAULT_PAUSE_IDLE_RELEASE_MS,
                video_timing_cadence_hz: DEFAULT_VIDEO_TIMING_CADENCE_HZ,
                supported_audio_codecs: default_advertised_codecs(),
                capabilities: caps,
            }
        })
    }

    fn status(&self) -> BoxFuture<'_, AvrStatusResponse> {
        Box::pin(async move {
            let g = self.inner.lock().await;
            let (session_id, state, codec_active, renderer_mode, decode_chain) =
                if let Some(ref s) = g.active_session {
                    let is_truehd = s.source_codec.eq_ignore_ascii_case("truehd");
                    (
                        Some(s.session_id.clone()),
                        s.state.clone(),
                        Some(s.source_codec.clone()),
                        Some(if is_truehd { "truehd_vbap" } else { "bed" }.to_string()),
                        Some(format!(
                            "{} -> {}({}) -> rust-dsp -> sendspin",
                            s.source_codec,
                            if is_truehd { "truehd+vbap" } else { "ffmpeg-bed" },
                            g.persisted.room_profile.layout
                        )),
                    )
                } else {
                    (None, "idle".to_string(), None, None, None)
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
                drift_us,
                resampler_ppm: ppm,
                dsp_group_delay_us: g.dsp.dsp_group_delay_us(),
                master_volume: g.master_volume,
                muted: g.muted,
                eq_bypass: g.dsp.eq_bypass(),
                upmix_mode: g.upmix_mode.clone(),
                ma_zone_state: g.ma_bridge.state.as_str().to_string(),
                speakers: g.sendspin.speaker_telemetry(),
                connected_endpoints: g.sendspin.connected_endpoints(),
            }
        })
    }

    fn get_room_profile(&self) -> BoxFuture<'_, (RoomProfileResponse, String)> {
        Box::pin(async move {
            let g = self.inner.lock().await;
            let etag = format!("\"v{}\"", g.persisted.room_profile.room_profile_version);
            (g.persisted.room_profile.clone(), etag)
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
            let (updated, etag) = {
                let mut g = self.inner.lock().await;
                let expected_etag = format!("\"v{}\"", g.persisted.room_profile.room_profile_version);
                if let Some(ref im) = if_match {
                    if im.trim() != expected_etag && im.trim() != "*" {
                        return Err(BackendError::new(
                            StatusCode::CONFLICT,
                            "version_conflict",
                            format!("If-Match {} did not match current {}", im, expected_etag),
                        ));
                    }
                }
                profile.room_profile_version = g.persisted.room_profile.room_profile_version + 1;
                g.persisted.room_profile = profile.clone();
                let eq_clone = g.active_eq_profile.clone();
                g.dsp.swap_eq_profile(&profile, eq_clone);
                let _ = self.storage.save_state(&g.persisted);
                let new_etag = format!("\"v{}\"", profile.room_profile_version);
                (profile, new_etag)
            };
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
            let mut g = self.inner.lock().await;
            g.persisted.clients = clients;
            let _ = self.storage.save_state(&g.persisted);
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
            let (ws_endpoints, server_id, room_name) = {
                let g = self.inner.lock().await;
                if g.active_sweep.is_some() {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "calibration_in_progress",
                        "Calibration sweep is currently in progress",
                    ));
                }
                if let Some(ref existing) = g.active_session {
                    if existing.session_id != session_id && !req.force_takeover {
                        return Err(BackendError::new(
                            StatusCode::CONFLICT,
                            "session_busy",
                            format!("Room is active with session {}", existing.session_id),
                        ));
                    }
                }
                (
                    g.ws_endpoints.clone(),
                    g.persisted.server_id.clone(),
                    g.persisted.room_profile.room_name.clone(),
                )
            };

            let connected_ws = if !ws_endpoints.is_empty() {
                let inner_hb = self.inner.clone();
                let rt_handle = tokio::runtime::Handle::current();
                self.ws_manager
                    .connect_all(
                        &ws_endpoints,
                        &server_id,
                        &room_name,
                        &self.ssrf_policy,
                        &self.live_hub,
                        Arc::new(move |cid, skew_us, _underruns| {
                            let inner_ref = inner_hb.clone();
                            rt_handle.spawn(async move {
                                let mut g = inner_ref.lock().await;
                                g.sendspin.record_heartbeat(&cid, skew_us, Instant::now());
                            });
                        }),
                    )
                    .await
            } else {
                Vec::new()
            };

            let mut g = self.inner.lock().await;
            for cid in &connected_ws {
                g.sendspin.mark_online(cid, true);
            }
            if g.active_sweep.is_some() {
                drop(g);
                self.ws_manager.disconnect_all().await;
                return Err(BackendError::new(
                    StatusCode::CONFLICT,
                    "calibration_in_progress",
                    "Calibration sweep is currently in progress",
                ));
            }
            if !g.sendspin.critical_front_roles_online() {
                drop(g);
                self.ws_manager.disconnect_all().await;
                return Err(BackendError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "speaker_offline_critical",
                    "Configured speakers are offline",
                ));
            }
            if let Some(ref existing) = g.active_session {
                if existing.session_id != session_id && !req.force_takeover {
                    let existing_id = existing.session_id.clone();
                    drop(g);
                    self.ws_manager.disconnect_all().await;
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_busy",
                        format!("Room is active with session {}", existing_id),
                    ));
                }
            }

            if g.ma_bridge.on_cinema_session_start() {
                g.sendspin.stream_clear_all();
            }
            if let Ok(mut d) = self.shared_drift.lock() {
                d.reset();
            }
            self.live_control.set_target_ppm(0.0);
            let codec = req.source_codec.unwrap_or_else(|| "flac".to_string());
            info!(
                "session.start accepted session_id={} client_id={} codec={} audio_stream={} target_pts_us={} force_takeover={} ws_peers={}",
                session_id,
                client_id,
                codec,
                req.audio_stream_index,
                req.target_pts_us,
                req.force_takeover,
                connected_ws.len()
            );
            g.active_session = Some(ActiveCinemaSession {
                session_id,
                _owner_client_id: client_id,
                barrier_seq: 1,
                state: "starting".to_string(),
                source_codec: codec,
                audio_stream_index: req.audio_stream_index,
                stream_url: req.stream_url,
                jellyfin_token: req.jellyfin_token,
                target_pts_us: req.target_pts_us,
                last_heartbeat: Instant::now(),
                paused_since: None,
            });
            Ok(SessionStartOkPayload {
                accepted: true,
                barrier_seq: 1,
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
        _req: SessionStopRequest,
    ) -> BoxFuture<'_, Result<SessionStopOkPayload, BackendError>> {
        Box::pin(async move {
            let stopped = {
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
                    info!("session.stop session_id={} reason={}", s.session_id, _req.reason);
                    s.jellyfin_token = None;
                }
                g.sendspin.stream_clear_all();
                self.live_hub.broadcast_stream_clear();
                g.ma_bridge.on_cinema_session_stop();
                true
            };
            if stopped {
                self.ws_manager.disconnect_all().await;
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
            if let Some(url) = req.stream_url {
                s.stream_url = url;
            }
            if let Some(codec) = req.source_codec {
                s.source_codec = codec;
            }
            s.audio_stream_index = req.audio_stream_index;
            if let Some(tok) = req.jellyfin_token {
                s.jellyfin_token = Some(tok);
            }
            if let Some(p) = g.active_pipeline.take() {
                p.stop();
            }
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
            let mut g = self.inner.lock().await;
            let dsp_delay_us = g.dsp.dsp_group_delay_us();
            let layout = g.persisted.room_profile.layout.clone();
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
            s.state = "playing".to_string();
            s.last_heartbeat = Instant::now();
            s.paused_since = None;
            let codec = s.source_codec.clone();
            let is_truehd = codec.eq_ignore_ascii_case("truehd");

            if let Some(prev) = g.active_pipeline.take() {
                prev.cancel();
            }
            let now_us = clock_boottime_us();
            let (t_dac_0, t_play_avr_us, breakdown) = compute_causal_launch(
                now_us,
                40_000,
                dsp_delay_us,
                9_000,
                DEFAULT_SENDSPIN_BUFFER_US,
                0,
                40_000,
            );
            if let Ok(mut d) = self.shared_drift.lock() {
                d.reset();
                d.record_emitted(t_play_avr_us, req.actual_pts_us);
            }
            self.live_control.set_target_ppm(0.0);

            // Launch dedicated OS ingest -> spatial -> drift -> DSP -> Sendspin thread
            let launch_params = {
                let Some(ref s) = g.active_session else {
                    return Err(BackendError::new(
                        StatusCode::CONFLICT,
                        "session_not_found",
                        "No active theater session",
                    ));
                };
                PipelineLaunchParams {
                    stream_url: s.stream_url.clone(),
                    jellyfin_token: s.jellyfin_token.clone(),
                    audio_stream_index: s.audio_stream_index,
                    source_codec: codec.clone(),
                    start_pts_us: req.actual_pts_us,
                    t_dac_0_avr_us: t_dac_0,
                    t_play_avr_us,
                    sendspin_buffer_us: DEFAULT_SENDSPIN_BUFFER_US,
                    room_profile: g.persisted.room_profile.clone(),
                    eq_profile: g.active_eq_profile.clone(),
                    max_safe_volume: DEFAULT_MAX_SAFE_VOLUME,
                    master_volume: g.master_volume,
                    muted: g.muted,
                    eq_bypass: g.dsp.eq_bypass(),
                    ssrf_policy: self.ssrf_policy.clone(),
                    live_hub: self.live_hub.clone(),
                    live_control: Some(self.live_control.clone()),
                    shared_drift: Some(self.shared_drift.clone()),
                }
            };
            g.active_pipeline = Some(spawn_session_pipeline(launch_params));
            info!(
                "playback.ready session_id={} barrier_seq={} actual_pts_us={} t_play_avr_us={} codec={} layout={}",
                session_id, req.barrier_seq, req.actual_pts_us, t_play_avr_us, codec, layout
            );

            Ok(PlaybackReadyOkPayload {
                barrier_seq: req.barrier_seq,
                actual_pts_us: req.actual_pts_us,
                t_play_avr_us,
                lead_breakdown_us: breakdown,
                codec_active: codec.clone(),
                renderer_mode: if is_truehd { "truehd_vbap" } else { "bed" }.to_string(),
                active_decode_chain: format!(
                    "{} -> {}({}) -> rust-dsp -> sendspin",
                    codec,
                    if is_truehd { "truehd+vbap" } else { "ffmpeg-bed" },
                    layout
                ),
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
                "playback.pause session_id={} barrier_seq={} flush={}",
                session_id, req.barrier_seq, req.flush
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
            let (vol, muted, eq_bypass, upmix) = {
                let mut g = self.inner.lock().await;
                let (v, m) = g.dsp.set_volume(req.volume, req.muted);
                g.master_volume = v;
                g.muted = m;
                self.live_control.set_volume(v, m);
                (v, m, g.dsp.eq_bypass(), g.upmix_mode.clone())
            };
            self.broadcast(
                "room.state_changed",
                None,
                serde_json::to_value(RoomStateChangedPayload {
                    master_volume: vol,
                    muted,
                    eq_bypass,
                    upmix_mode: upmix,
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
            let (delay_us, vol, muted, upmix) = {
                let mut g = self.inner.lock().await;
                let d = g.dsp.set_eq_bypass(req.bypass);
                self.live_control.set_eq_bypass(req.bypass);
                (d, g.master_volume, g.muted, g.upmix_mode.clone())
            };
            self.broadcast(
                "room.state_changed",
                None,
                serde_json::to_value(RoomStateChangedPayload {
                    master_volume: vol,
                    muted,
                    eq_bypass: req.bypass,
                    upmix_mode: upmix,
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
            let (vol, muted, eq_bypass) = {
                let mut g = self.inner.lock().await;
                g.upmix_mode = req.mode.clone();
                (g.master_volume, g.muted, g.dsp.eq_bypass())
            };
            self.broadcast(
                "room.state_changed",
                None,
                serde_json::to_value(RoomStateChangedPayload {
                    master_volume: vol,
                    muted,
                    eq_bypass,
                    upmix_mode: req.mode.clone(),
                })
                .unwrap_or_else(|_| json!({})),
            );
            Ok(RoomSetUpmixModeOkPayload {
                upmix_mode: req.mode,
            })
        })
    }

    fn play_chime(&self, req: CalibrationChimeRequest) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            info!(
                "Playing calibration {} on role={} at {} dBFS for {} ms",
                req.signal, req.role, req.gain_dbfs, req.duration_ms
            );
            Ok(())
        })
    }

    fn play_center_snap(
        &self,
        req: CalibrationCenterSnapPayload,
    ) -> BoxFuture<'_, Result<CalibrationCenterSnapOkPayload, BackendError>> {
        Box::pin(async move {
            let scheduled = clock_boottime_us() + 150_000;
            info!(
                "Scheduled FC center-snap chime ({} ms @ {} dBFS) at {} µs",
                req.duration_ms, req.gain_dbfs, scheduled
            );
            Ok(CalibrationCenterSnapOkPayload {
                scheduled_avr_us: scheduled,
            })
        })
    }

    fn start_sweep(
        &self,
        req: CalibrationSweepStartRequest,
    ) -> BoxFuture<'_, Result<CalibrationSweepStartResponse, BackendError>> {
        Box::pin(async move {
            let mut g = self.inner.lock().await;
            if g.active_sweep.is_some() {
                return Err(BackendError::new(
                    StatusCode::CONFLICT,
                    "calibration_in_progress",
                    "Another calibration sweep is already active",
                ));
            }
            let (plan, resp) = build_sweep_plan(&req, clock_boottime_us())
                .map_err(|(code, msg)| BackendError::new(StatusCode::BAD_REQUEST, code, msg))?;
            g.active_sweep = Some(plan);
            Ok(resp)
        })
    }

    fn abort_sweep(
        &self,
        sweep_id: String,
    ) -> BoxFuture<'_, Result<CalibrationSweepAbortResponse, BackendError>> {
        Box::pin(async move {
            let mut g = self.inner.lock().await;
            let aborted = g
                .active_sweep
                .as_ref()
                .is_some_and(|s| s.sweep_id == sweep_id);
            if aborted {
                g.active_sweep = None;
                g.sendspin.stream_clear_all();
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

            // Read staged 24-bit/float WAV from disk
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
            let prev = std::mem::replace(&mut g.active_eq_profile, draft.clone());
            g.backup_eq_profile = Some(prev);
            let room_prof = g.persisted.room_profile.clone();
            g.dsp.swap_eq_profile(&room_prof, draft);
            let delay_us = g.dsp.dsp_group_delay_us();
            Ok(CalibrationApplyResponse {
                active_calibration_id: g.active_eq_profile.calibration_id.clone(),
                dsp_group_delay_us: delay_us,
            })
        })
    }

    fn revert_calibration(&self) -> BoxFuture<'_, Result<CalibrationRevertResponse, BackendError>> {
        Box::pin(async move {
            let mut g = self.inner.lock().await;
            let prev = g.backup_eq_profile.take().unwrap_or_default();
            g.active_eq_profile = prev.clone();
            let room_prof = g.persisted.room_profile.clone();
            g.dsp.swap_eq_profile(&room_prof, prev);
            let delay_us = g.dsp.dsp_group_delay_us();
            Ok(CalibrationRevertResponse {
                active_calibration_id: g.active_eq_profile.calibration_id.clone(),
                dsp_group_delay_us: delay_us,
            })
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "spatialfin_avr=info,avr_protocol=info".into()),
        )
        .json()
        .init();

    let cli = Cli::parse();
    let cfg = AvrConfig::from_env();

    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Healthcheck => {
            let url = format!("http://127.0.0.1:{}/health", cfg.port);
            let resp = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(3))
                .build()?
                .get(&url)
                .send()
                .await?;
            if resp.status().is_success() {
                std::process::exit(0);
            }
            std::process::exit(1);
        }
        Commands::SendspinPair {
            client_id,
            roles,
            tier,
            fixed_hw_delay_us,
        } => {
            let storage = AvrStorage::open(cfg.data_dir.clone())?;
            let rec = storage.generate_endpoint_psk(&client_id, roles, &tier, fixed_hw_delay_us)?;
            println!("{}", serde_json::to_string_pretty(&rec)?);
            return Ok(());
        }
        Commands::SendspinWsPair {
            client_id,
            url,
            name,
            roles,
            fixed_hw_delay_us,
        } => {
            let storage = AvrStorage::open(cfg.data_dir.clone())?;
            let ep = SendspinWsEndpointConfig {
                name: name.unwrap_or_else(|| client_id.clone()),
                client_id,
                ws_url: url,
                roles: roles
                    .into_iter()
                    .map(|r| r.trim().to_ascii_uppercase())
                    .filter(|r| !r.is_empty())
                    .collect(),
                fixed_hw_delay_us,
            };
            let (state, _keys) = storage.upsert_ws_endpoint(&cfg.room_name, ep.clone())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "paired_ws_endpoint": ep,
                    "layout": state.room_profile.layout,
                    "room_profile_version": state.room_profile.room_profile_version,
                    "speakers": state.room_profile.speakers,
                }))?
            );
            return Ok(());
        }
        Commands::PairPin { token } => {
            let url = format!("http://127.0.0.1:{}/api/v1/pair/pin", cfg.port);
            let mut req = reqwest::Client::new().post(&url);
            if let Some(tok) = token {
                req = req.header("Authorization", format!("Bearer {}", tok));
            } else if let Ok(admin_secret) = std::fs::read_to_string(cfg.data_dir.join("admin_secret")) {
                let trimmed = admin_secret.trim();
                if !trimmed.is_empty() {
                    req = req.header("X-Avr-Local-Admin", trimmed);
                }
            }
            let resp = req.send().await?;
            let body = resp.text().await?;
            println!("{}", body);
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
                if let Some(qr_uri) = parsed.get("qr_uri").and_then(|v| v.as_str()) {
                    if let Ok(code) = qrcode::QrCode::new(qr_uri.as_bytes()) {
                        let rendered = code
                            .render::<qrcode::render::unicode::Dense1x2>()
                            .dark_color(qrcode::render::unicode::Dense1x2::Light)
                            .light_color(qrcode::render::unicode::Dense1x2::Dark)
                            .quiet_zone(true)
                            .build();
                        let pin_str = parsed.get("pin").and_then(|v| v.as_str()).unwrap_or("");
                        eprintln!("\nScan in SpatialFin → Cast → Theater Audio (PIN: {}):\n{}\n", pin_str, rendered);
                    }
                }
            }
            return Ok(());
        }
        Commands::Serve => {}
    }

    let storage = AvrStorage::open(cfg.data_dir.clone())?;
    let persisted = storage.load_or_init_state(&cfg.room_name)?;
    let keys = Arc::new(RwLock::new(storage.load_or_init_sendspin_keys()?));

    let auth = AuthManager::new(
        persisted.server_id.clone(),
        cfg.static_token.as_deref(),
        persisted.clients.clone(),
    )
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

    let mut sendspin = SendspinDownstreamBridge::new(cfg.sendspin_port);
    let ws_endpoints: Vec<SendspinWsEndpointConfig> = {
        let keys_guard = keys.read().await;
        let mut combined_ws = keys_guard.ws_endpoints.clone();
        for env_ep in &cfg.sendspin_ws_targets {
            if !combined_ws.iter().any(|w| w.client_id == env_ep.client_id) {
                combined_ws.push(env_ep.clone());
            }
        }
        let provisioned_ids: std::collections::HashSet<&str> = keys_guard
            .endpoints
            .iter()
            .map(|e| e.client_id.as_str())
            .chain(combined_ws.iter().map(|w| w.client_id.as_str()))
            .collect();
        let mut grouped: BTreeMap<String, (String, Vec<(String, u32)>)> = BTreeMap::new();
        for sp in &persisted.room_profile.speakers {
            if !provisioned_ids.contains(sp.client_id.as_str()) {
                continue;
            }
            let entry = grouped
                .entry(sp.client_id.clone())
                .or_insert_with(|| (sp.transport_tier.clone(), Vec::new()));
            entry.1.push((sp.role.clone(), sp.channel_index));
        }
        for (client_id, (tier, roles)) in grouped {
            let mut ep = DownstreamEndpoint::new(client_id.clone(), client_id, tier, roles);
            ep.online = false;
            sendspin.register_endpoint(ep);
        }
        combined_ws
    };

    let active_eq = RoomEqProfile::default();
    let dsp = TheaterDspEngine::new(
        &persisted.room_profile,
        active_eq.clone(),
        DEFAULT_MAX_SAFE_VOLUME,
    );
    let ma_bridge = MusicAssistantHandoffAdapter::new(persisted.room_profile.room_name.clone());
    let live_hub = SendspinLiveHub::new();
    let live_control = Arc::new(LiveRuntimeControl::new(0.75, false, false));
    let shared_drift = Arc::new(std::sync::Mutex::new(VideoDriftController::default()));

    let (ws_tx, _) = broadcast::channel::<WsEnvelope>(256);
    let backend = Arc::new(AvrDaemonBackend {
        storage,
        ssrf_policy: cfg.ssrf_policy(),
        live_hub: live_hub.clone(),
        ws_manager: SendspinWsSessionManager::new(),
        live_control,
        shared_drift,
        inner: Arc::new(Mutex::new(DaemonInner {
            persisted: persisted.clone(),
            dsp,
            sendspin,
            ws_endpoints,
            ma_bridge,
            active_session: None,
            active_pipeline: None,
            active_eq_profile: active_eq,
            backup_eq_profile: None,
            draft_eq_profile: None,
            active_sweep: None,
            tier2_draft: None,
            master_volume: 0.75,
            muted: false,
            upmix_mode: "native".to_string(),
        })),
        ws_tx: ws_tx.clone(),
    });

    // Bind live Sendspin 1.0 Noise KKpsk2 downstream TCP server (:8937)
    let sendspin_bind = SocketAddr::from(([0, 0, 0, 0], cfg.sendspin_port));
    let sendspin_task = match tokio::net::TcpListener::bind(sendspin_bind).await {
        Ok(sp_listener) => {
            let backend_hb = backend.clone();
            let rt_handle = tokio::runtime::Handle::current();
            Some(spawn_sendspin_tcp_server(
                sp_listener,
                keys.clone(),
                live_hub.clone(),
                Arc::new(move |cid, skew_us, _underruns| {
                    let b = backend_hb.clone();
                    rt_handle.spawn(async move {
                        let mut g = b.inner.lock().await;
                        g.sendspin.record_heartbeat(&cid, skew_us, Instant::now());
                    });
                }),
            ))
        }
        Err(e) => {
            warn!("Failed to bind Sendspin TCP port {} (non-fatal): {}", cfg.sendspin_port, e);
            None
        }
    };

    // 1 Hz background watchdog (heartbeat_ttl_ms, pause_idle_release_ms, speaker disconnects, telemetry.session)
    let backend_wd = backend.clone();
    let watchdog_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            backend_wd.run_watchdog_tick().await;
        }
    });

    let mut mdns = MdnsAdvertiser::start(
        &persisted.server_id,
        &persisted.room_profile.room_name,
        &persisted.room_profile.layout,
        cfg.port,
        cfg.static_token.is_some(),
        env!("CARGO_PKG_VERSION"),
        Some(cfg.advertised_host.as_str()).filter(|s| !s.trim().is_empty()),
        cfg.use_tls,
    );

    let admin_secret = format!("adm-{}", uuid::Uuid::new_v4().simple());
    let _ = spatialfin_avr::storage::atomic_write_0600(
        &cfg.data_dir.join("admin_secret"),
        admin_secret.as_bytes(),
    );

    let state = Arc::new(ControlPlaneState {
        started_at: Instant::now(),
        advertised_host: cfg.advertised_host.clone(),
        advertised_port: cfg.port,
        use_tls: cfg.use_tls,
        temp_dir: cfg.data_dir.join("tmp"),
        local_admin_secret: Some(admin_secret),
        ssrf_policy: cfg.ssrf_policy(),
        auth: Mutex::new(auth),
        backend: backend.clone(),
        ws_events_tx: ws_tx,
        ws_observer_count: AtomicUsize::new(0),
    });

    let app = build_router(state);
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    info!(
        "spatialfin-avr listening on {} (server_id={}, sendspin_port={})",
        bind_addr, persisted.server_id, cfg.sendspin_port
    );

    let backend_for_sig = backend.clone();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        warn!("Shutdown signal received — releasing active theater session and flushing speakers");
        backend_for_sig.shutdown_gracefully().await;
    })
    .await?;

    watchdog_task.abort();
    if let Some(t) = sendspin_task {
        t.abort();
    }
    mdns.shutdown();
    Ok(())
}
