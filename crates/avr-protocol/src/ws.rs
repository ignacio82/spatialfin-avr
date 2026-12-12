use crate::http::{
    authorize_headers, extract_room_id, resolve_backend_for_room, BackendError,
    ControlPlaneBackend, ControlPlaneState, RoomQuery,
};
use crate::{
    clock_boottime_us, validate_calibration_center_snap, validate_calibration_lip_sync_chirp,
    validate_hello_request, validate_playback_load, validate_session_start,
    ArmSyncReferenceRequest, CalibrationCenterSnapPayload, CalibrationLipSyncChirpPayload, ClockPingOkPayload,
    ClockPingRequest, HelloRequest,
    PlaybackLoadRequest, PlaybackPauseRequest, PlaybackReadyRequest, PlaybackStallRequest,
    PlaybackVideoTimingPayload, RoomSetEqBypassRequest, RoomSetUpmixModeRequest,
    RoomSetVolumeRequest, RpcErrorPayload, SessionHeartbeatPayload, SessionStartRequest,
    SessionStopRequest, SetSyncDelayRequest, WsEnvelope, MAX_VISUALIZER_OBSERVERS,
    MAX_WS_FRAME_BYTES, MAX_WS_OBSERVERS, PROTOCOL_VERSION,
};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

const WS_SUBPROTOCOL_V1: &str = "spatialfin-avr.v1";

struct WsObserverGuard {
    state: Arc<ControlPlaneState>,
    is_visualizer: bool,
}

impl Drop for WsObserverGuard {
    fn drop(&mut self) {
        if self.is_visualizer {
            self.state
                .ws_visualizer_observer_count
                .fetch_sub(1, Ordering::SeqCst);
        } else {
            self.state.ws_observer_count.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn validate_ws_origin(state: &ControlPlaneState, headers: &HeaderMap) -> Result<(), Box<Response>> {
    let Some(origin_raw) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        // Non-browser native clients (Android / Rust) omit Origin.
        return Ok(());
    };
    let origin = origin_raw.trim();
    if origin.is_empty() {
        return Err(Box::new(
            BackendError::new(
                StatusCode::FORBIDDEN,
                "origin_not_allowed",
                "Empty WebSocket Origin header rejected",
            )
            .into_http_response(),
        ));
    }
    let parsed = match url::Url::parse(origin) {
        Ok(u) if u.scheme() == "http" || u.scheme() == "https" => u,
        _ => {
            return Err(Box::new(
                BackendError::new(
                    StatusCode::FORBIDDEN,
                    "origin_not_allowed",
                    "Malformed WebSocket Origin header",
                )
                .into_http_response(),
            ));
        }
    };
    let Some(origin_host) = parsed.host_str() else {
        return Err(Box::new(
            BackendError::new(
                StatusCode::FORBIDDEN,
                "origin_not_allowed",
                "WebSocket Origin missing host",
            )
            .into_http_response(),
        ));
    };
    let normalized_origin = match parsed.port() {
        Some(p) => format!("{}://{}:{}", parsed.scheme(), origin_host, p),
        None => format!("{}://{}", parsed.scheme(), origin_host),
    };

    // 1. Allow explicit CORS origin allowlist entries.
    if state
        .cors_origins
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&normalized_origin))
    {
        return Ok(());
    }

    // 2. Allow same-origin connections matching the HTTP Host header (e.g. embedded Web UI).
    if let Some(host_hdr) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        let origin_host_port = match parsed.port() {
            Some(p) => format!("{}:{}", origin_host, p),
            None => origin_host.to_string(),
        };
        if host_hdr.trim().eq_ignore_ascii_case(&origin_host_port) {
            return Ok(());
        }
    }

    // 3. Allow same-origin matching configured advertised host/port.
    let expected_scheme = if state.use_tls { "https" } else { "http" };
    let advertised_origin = format!(
        "{}://{}:{}",
        expected_scheme, state.advertised_host, state.advertised_port
    );
    if normalized_origin.eq_ignore_ascii_case(&advertised_origin) {
        return Ok(());
    }

    Err(Box::new(
        BackendError::new(
            StatusCode::FORBIDDEN,
            "origin_not_allowed",
            format!("WebSocket Origin '{}' is not permitted", normalized_origin),
        )
        .into_http_response(),
    ))
}

fn extract_ws_protocol_ticket(headers: &HeaderMap) -> (Option<String>, bool) {
    let mut ticket = None;
    let mut offered_v1 = false;
    for value in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        if let Ok(raw) = value.to_str() {
            for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if token == WS_SUBPROTOCOL_V1 {
                    offered_v1 = true;
                } else if let Some(t) = token.strip_prefix("ticket.") {
                    if !t.is_empty() {
                        ticket = Some(t.to_string());
                    }
                }
            }
        }
    }
    (ticket, offered_v1)
}

pub async fn ws_upgrade_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = validate_ws_origin(&state, &headers) {
        return *resp;
    }

    let (ws_ticket, offered_v1) = extract_ws_protocol_ticket(&headers);
    let client_id = if headers.contains_key(header::AUTHORIZATION) {
        match authorize_headers(&state, &headers).await {
            Ok(cid) => cid,
            Err(resp) => return resp,
        }
    } else if let Some(ticket) = ws_ticket {
        let mut auth = state.auth.lock().await;
        match auth.consume_ws_ticket(&ticket) {
            Some(cid) => cid,
            None => {
                return BackendError::new(
                    StatusCode::UNAUTHORIZED,
                    "auth_invalid",
                    "Missing, expired, or already-used WebSocket ticket",
                )
                .into_http_response();
            }
        }
    } else {
        return BackendError::new(
            StatusCode::UNAUTHORIZED,
            "auth_invalid",
            "Missing Bearer token or WebSocket ticket",
        )
        .into_http_response();
    };

    let is_visualizer = query.visualizer;
    let room_id = extract_room_id(&headers, &query);
    let room_backend = match resolve_backend_for_room(&state, room_id.clone()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let events_rx = match state.backend.subscribe_room_ws_events(room_id.clone()).await {
        Ok(Some(rx)) => rx,
        Ok(None) => state.ws_events_tx.subscribe(),
        Err(err) => return err.into_http_response(),
    };
    let visualizer_rx = if is_visualizer {
        room_backend.subscribe_visualizer().await
    } else {
        None
    };

    let guard = if is_visualizer {
        let prev = state
            .ws_visualizer_observer_count
            .fetch_add(1, Ordering::SeqCst);
        if prev >= MAX_VISUALIZER_OBSERVERS {
            state
                .ws_visualizer_observer_count
                .fetch_sub(1, Ordering::SeqCst);
            return BackendError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_many_connections",
                format!(
                    "Maximum {} concurrent visualizer WebSocket observers reached",
                    MAX_VISUALIZER_OBSERVERS
                ),
            )
            .into_http_response();
        }
        WsObserverGuard {
            state: state.clone(),
            is_visualizer: true,
        }
    } else {
        let prev = state.ws_observer_count.fetch_add(1, Ordering::SeqCst);
        if prev >= MAX_WS_OBSERVERS {
            state.ws_observer_count.fetch_sub(1, Ordering::SeqCst);
            return BackendError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_many_connections",
                format!(
                    "Maximum {} concurrent WebSocket observers reached",
                    MAX_WS_OBSERVERS
                ),
            )
            .into_http_response();
        }
        WsObserverGuard {
            state: state.clone(),
            is_visualizer: false,
        }
    };

    let ws = if offered_v1 {
        ws.protocols([WS_SUBPROTOCOL_V1])
    } else {
        ws
    };

    ws.max_message_size(MAX_WS_FRAME_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| {
            handle_ws_connection(
                state,
                room_backend,
                events_rx,
                visualizer_rx,
                is_visualizer,
                guard,
                client_id,
                room_id,
                socket,
            )
        })
}

async fn recv_visualizer_frame(
    rx: &mut Option<watch::Receiver<Option<Arc<String>>>>,
) -> Result<Option<Arc<String>>, ()> {
    match rx {
        Some(r) => match r.changed().await {
            Ok(()) => Ok(r.borrow_and_update().clone()),
            Err(_) => Err(()),
        },
        None => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_connection(
    state: Arc<ControlPlaneState>,
    backend: Arc<dyn ControlPlaneBackend>,
    mut events_rx: broadcast::Receiver<WsEnvelope>,
    mut visualizer_rx: Option<watch::Receiver<Option<Arc<String>>>>,
    is_visualizer: bool,
    _guard: WsObserverGuard,
    authenticated_client_id: String,
    room_id: Option<String>,
    socket: WebSocket,
) {
    info!(
        "Theater WS connected client_id={} room_id={:?} visualizer={}",
        authenticated_client_id, room_id, is_visualizer
    );
    let (mut ws_tx, mut ws_rx) = socket.split();

    loop {
        tokio::select! {
            vis = recv_visualizer_frame(&mut visualizer_rx) => {
                match vis {
                    Ok(Some(text)) => {
                        if ws_tx.send(Message::Text(text.as_str().into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(()) => {
                        let _ = ws_tx.send(Message::Close(Some(CloseFrame {
                            code: 1001,
                            reason: "Room closed".into(),
                        }))).await;
                        break;
                    }
                }
            }
            push = events_rx.recv() => {
                match push {
                    Ok(env) => {
                        if let Ok(text) = serde_json::to_string(&env) {
                            if ws_tx.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!("WS observer {} lagged by {} broadcast frames", authenticated_client_id, skipped);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                let Some(frame_res) = incoming else { break };
                let msg = match frame_res {
                    Ok(m) => m,
                    Err(e) => {
                        warn!("WS frame error for {}: {}", authenticated_client_id, e);
                        let _ = ws_tx.send(Message::Close(Some(CloseFrame {
                            code: 1009,
                            reason: "Message too big or malformed".into(),
                        }))).await;
                        break;
                    }
                };
                match msg {
                    Message::Text(txt) => {
                        if txt.len() > MAX_WS_FRAME_BYTES {
                            let _ = ws_tx.send(Message::Close(Some(CloseFrame {
                                code: 1009,
                                reason: "Frame exceeded 256 KiB cap".into(),
                            }))).await;
                            break;
                        }
                        if is_visualizer {
                            let parsed_id = serde_json::from_str::<serde_json::Value>(&txt)
                                .ok()
                                .and_then(|v| {
                                    v.get("id").and_then(|id| id.as_str()).map(str::to_string)
                                });
                            let err_env = rpc_err(
                                parsed_id,
                                None,
                                "forbidden_observer_mode",
                                "Visualizer WebSocket connections are read-only",
                                false,
                            );
                            if let Ok(out) = serde_json::to_string(&err_env) {
                                if ws_tx.send(Message::Text(out.into())).await.is_err() {
                                    break;
                                }
                            }
                            continue;
                        }
                        if let Some(reply) = dispatch_text_frame(&state, backend.as_ref(), &authenticated_client_id, &txt).await {
                            if let Ok(out) = serde_json::to_string(&reply) {
                                if ws_tx.send(Message::Text(out.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Message::Binary(bin) => {
                        if bin.len() > MAX_WS_FRAME_BYTES {
                            let _ = ws_tx.send(Message::Close(Some(CloseFrame {
                                code: 1009,
                                reason: "Binary frame exceeded 256 KiB cap".into(),
                            }))).await;
                            break;
                        }
                    }
                    Message::Ping(p) => {
                        let _ = ws_tx.send(Message::Pong(p)).await;
                    }
                    Message::Close(_) => break,
                    Message::Pong(_) => {}
                }
            }
        }
    }

    info!(
        "Theater WS disconnected client_id={} room_id={:?} visualizer={}",
        authenticated_client_id, room_id, is_visualizer
    );
}

fn rpc_ok(id: Option<String>, session_id: Option<String>, payload: Value) -> WsEnvelope {
    WsEnvelope {
        v: PROTOCOL_VERSION,
        msg_type: "rpc.ok".to_string(),
        id,
        session_id,
        ts_us: clock_boottime_us(),
        payload,
    }
}

fn rpc_err(
    id: Option<String>,
    session_id: Option<String>,
    code: impl Into<String>,
    message: impl Into<String>,
    retryable: bool,
) -> WsEnvelope {
    let code_str = code.into();
    let msg_str = message.into();
    warn!(
        "Theater WS rpc.error code={} session_id={:?} retryable={} message={}",
        code_str, session_id, retryable, msg_str
    );
    WsEnvelope {
        v: PROTOCOL_VERSION,
        msg_type: "rpc.error".to_string(),
        id,
        session_id,
        ts_us: clock_boottime_us(),
        payload: serde_json::to_value(RpcErrorPayload {
            code: code_str,
            message: msg_str,
            retryable,
            details: None,
        })
        .unwrap_or_else(|_| json!({})),
    }
}

fn map_backend_res<T: serde::Serialize>(
    id: Option<String>,
    session_id: Option<String>,
    res: Result<T, BackendError>,
) -> WsEnvelope {
    match res {
        Ok(payload) => rpc_ok(
            id,
            session_id,
            serde_json::to_value(payload).unwrap_or_else(|_| json!({})),
        ),
        Err(err) => rpc_err(id, session_id, err.code, err.message, err.retryable),
    }
}

async fn dispatch_text_frame(
    state: &ControlPlaneState,
    backend: &dyn ControlPlaneBackend,
    client_id: &str,
    raw: &str,
) -> Option<WsEnvelope> {
    let t2_rx_us = clock_boottime_us();
    let env: WsEnvelope = match serde_json::from_str(raw) {
        Ok(e) => e,
        Err(e) => {
            return Some(rpc_err(
                None,
                None,
                "invalid_request",
                format!("Malformed envelope: {e}"),
                false,
            ));
        }
    };

    if env.v != PROTOCOL_VERSION {
        return Some(rpc_err(
            env.id,
            env.session_id,
            "protocol_version_unsupported",
            format!("Unsupported envelope version {}", env.v),
            false,
        ));
    }

    match env.msg_type.as_str() {
        "hello" => {
            let req: HelloRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid hello payload: {e}"),
                        false,
                    ));
                }
            };
            if let Err(v) = validate_hello_request(&req) {
                return Some(rpc_err(env.id, env.session_id, v.code, v.message, false));
            }
            backend.on_hello(req).await;
            let info = backend.info().await;
            Some(rpc_ok(
                env.id,
                env.session_id,
                serde_json::to_value(info).unwrap_or_else(|_| json!({})),
            ))
        }
        "clock.ping" => {
            let req: ClockPingRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid clock.ping payload: {e}"),
                        false,
                    ));
                }
            };
            let t3_tx_us = clock_boottime_us();
            Some(rpc_ok(
                env.id,
                env.session_id,
                serde_json::to_value(ClockPingOkPayload {
                    t1_client_us: req.t1_client_us,
                    t2_avr_rx_us: t2_rx_us,
                    t3_avr_tx_us: t3_tx_us,
                })
                .unwrap_or_else(|_| json!({})),
            ))
        }
        "session.start" => {
            let Some(sid) = env.session_id.clone().filter(|s| !s.trim().is_empty()) else {
                return Some(rpc_err(
                    env.id,
                    env.session_id,
                    "invalid_request",
                    "session.start requires session_id",
                    false,
                ));
            };
            let req: SessionStartRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        Some(sid),
                        "invalid_request",
                        format!("Invalid session.start payload: {e}"),
                        false,
                    ));
                }
            };
            if let Err(v) = validate_session_start(&req, &state.ssrf_policy) {
                return Some(rpc_err(env.id, Some(sid), v.code, v.message, false));
            }
            let res = backend
                .session_start(client_id.to_string(), sid.clone(), req)
                .await;
            Some(map_backend_res(env.id, Some(sid), res))
        }
        "session.heartbeat" => {
            if let (Some(sid), Ok(payload)) = (
                env.session_id,
                serde_json::from_value::<SessionHeartbeatPayload>(env.payload),
            ) {
                backend.session_heartbeat(sid, payload).await;
            }
            None
        }
        "session.stop" => {
            let sid = env.session_id.clone().unwrap_or_default();
            let req: SessionStopRequest = serde_json::from_value(env.payload).unwrap_or(
                SessionStopRequest {
                    reason: "user_exit".to_string(),
                },
            );
            let res = backend.session_stop(sid.clone(), req).await;
            Some(map_backend_res(env.id, env.session_id, res))
        }
        "playback.load" => {
            let sid = env.session_id.clone().unwrap_or_default();
            let req: PlaybackLoadRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid playback.load payload: {e}"),
                        false,
                    ));
                }
            };
            if let Err(v) = validate_playback_load(&req, &state.ssrf_policy) {
                return Some(rpc_err(env.id, env.session_id, v.code, v.message, false));
            }
            let res = backend.playback_load(sid, req).await;
            Some(map_backend_res(env.id, env.session_id, res))
        }
        "playback.ready" => {
            let sid = env.session_id.clone().unwrap_or_default();
            let req: PlaybackReadyRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid playback.ready payload: {e}"),
                        false,
                    ));
                }
            };
            let res = backend.playback_ready(sid, req).await;
            Some(map_backend_res(env.id, env.session_id, res))
        }
        "playback.pause" => {
            let sid = env.session_id.clone().unwrap_or_default();
            let req: PlaybackPauseRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid playback.pause payload: {e}"),
                        false,
                    ));
                }
            };
            let res = backend.playback_pause(sid, req).await;
            Some(map_backend_res(env.id, env.session_id, res))
        }
        "playback.stall" => {
            let sid = env.session_id.clone().unwrap_or_default();
            let req: PlaybackStallRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid playback.stall payload: {e}"),
                        false,
                    ));
                }
            };
            let barrier_seq = req.barrier_seq;
            let res = backend.playback_stall(sid, req).await;
            Some(map_backend_res(
                env.id,
                env.session_id,
                res.map(|()| json!({"barrier_seq": barrier_seq, "flushed": true})),
            ))
        }
        "playback.video_timing" => {
            if let (Some(sid), Ok(payload)) = (
                env.session_id,
                serde_json::from_value::<PlaybackVideoTimingPayload>(env.payload),
            ) {
                backend.playback_video_timing(sid, payload).await;
            }
            None
        }
        "room.set_volume" => {
            let req: RoomSetVolumeRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid room.set_volume payload: {e}"),
                        false,
                    ));
                }
            };
            Some(map_backend_res(
                env.id,
                env.session_id,
                backend.set_volume(req).await,
            ))
        }
        "room.set_eq_bypass" => {
            let req: RoomSetEqBypassRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid room.set_eq_bypass payload: {e}"),
                        false,
                    ));
                }
            };
            Some(map_backend_res(
                env.id,
                env.session_id,
                backend.set_eq_bypass(req).await,
            ))
        }
        "room.set_upmix_mode" => {
            let req: RoomSetUpmixModeRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid room.set_upmix_mode payload: {e}"),
                        false,
                    ));
                }
            };
            Some(map_backend_res(
                env.id,
                env.session_id,
                backend.set_upmix_mode(req).await,
            ))
        }
        "room.set_sync_delay" => {
            let sid = env.session_id.clone().unwrap_or_default();
            let req: SetSyncDelayRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid room.set_sync_delay payload: {e}"),
                        false,
                    ));
                }
            };
            Some(map_backend_res(
                env.id,
                env.session_id,
                backend.set_sync_delay(client_id.to_string(), sid, req).await,
            ))
        }
        "room.arm_sync_reference" => {
            let sid = env.session_id.clone().unwrap_or_default();
            let req: ArmSyncReferenceRequest = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid room.arm_sync_reference payload: {e}"),
                        false,
                    ));
                }
            };
            Some(map_backend_res(
                env.id,
                env.session_id,
                backend
                    .arm_sync_reference(client_id.to_string(), sid, req)
                    .await,
            ))
        }
        "calibration.center_snap" => {
            let req: CalibrationCenterSnapPayload = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid calibration.center_snap payload: {e}"),
                        false,
                    ));
                }
            };
            if let Err(v) = validate_calibration_center_snap(&req) {
                return Some(rpc_err(
                    env.id,
                    env.session_id,
                    v.code,
                    v.message,
                    false,
                ));
            }
            Some(map_backend_res(
                env.id,
                env.session_id,
                backend.play_center_snap(req).await,
            ))
        }
        "calibration.lip_sync_chirp" => {
            let req: CalibrationLipSyncChirpPayload = match serde_json::from_value(env.payload) {
                Ok(r) => r,
                Err(e) => {
                    return Some(rpc_err(
                        env.id,
                        env.session_id,
                        "invalid_request",
                        format!("Invalid calibration.lip_sync_chirp payload: {e}"),
                        false,
                    ));
                }
            };
            if let Err(v) = validate_calibration_lip_sync_chirp(&req) {
                return Some(rpc_err(
                    env.id,
                    env.session_id,
                    v.code,
                    v.message,
                    false,
                ));
            }
            Some(map_backend_res(
                env.id,
                env.session_id,
                backend.play_lip_sync_chirp(req).await,
            ))
        }
        other => Some(rpc_err(
            env.id,
            env.session_id,
            "invalid_request",
            format!("Unsupported WS message type '{}'", other),
            false,
        )),
    }
}
