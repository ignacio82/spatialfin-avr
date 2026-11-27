use crate::http::{
    authorize_headers, extract_room_id, resolve_backend_for_room, BackendError,
    ControlPlaneBackend, ControlPlaneState, RoomQuery,
};
use crate::{
    clock_boottime_us, validate_calibration_center_snap, validate_calibration_lip_sync_chirp,
    validate_hello_request, validate_playback_load, validate_session_start,
    CalibrationCenterSnapPayload, CalibrationLipSyncChirpPayload, ClockPingOkPayload,
    ClockPingRequest, HelloRequest,
    PlaybackLoadRequest, PlaybackPauseRequest, PlaybackReadyRequest, PlaybackStallRequest,
    PlaybackVideoTimingPayload, RoomSetEqBypassRequest, RoomSetUpmixModeRequest,
    RoomSetVolumeRequest, RpcErrorPayload, SessionHeartbeatPayload, SessionStartRequest,
    SessionStopRequest, WsEnvelope, MAX_WS_FRAME_BYTES, MAX_WS_OBSERVERS, PROTOCOL_VERSION,
};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

pub async fn ws_upgrade_handler(
    State(state): State<Arc<ControlPlaneState>>,
    headers: HeaderMap,
    Query(query): Query<RoomQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let client_id = match authorize_headers(&state, &headers).await {
        Ok(cid) => cid,
        Err(resp) => return resp,
    };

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

    let prev = state.ws_observer_count.fetch_add(1, Ordering::SeqCst);
    if prev >= MAX_WS_OBSERVERS {
        state.ws_observer_count.fetch_sub(1, Ordering::SeqCst);
        return BackendError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "too_many_connections",
            format!("Maximum {} concurrent WebSocket observers reached", MAX_WS_OBSERVERS),
        )
        .into_http_response();
    }

    ws.max_message_size(MAX_WS_FRAME_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| {
            handle_ws_connection(state, room_backend, events_rx, client_id, room_id, socket)
        })
}

async fn handle_ws_connection(
    state: Arc<ControlPlaneState>,
    backend: Arc<dyn ControlPlaneBackend>,
    mut events_rx: broadcast::Receiver<WsEnvelope>,
    authenticated_client_id: String,
    room_id: Option<String>,
    socket: WebSocket,
) {
    info!(
        "Theater WS connected client_id={} room_id={:?}",
        authenticated_client_id, room_id
    );
    let (mut ws_tx, mut ws_rx) = socket.split();

    loop {
        tokio::select! {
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

    state.ws_observer_count.fetch_sub(1, Ordering::SeqCst);
    info!("Theater WS disconnected client_id={} room_id={:?}", authenticated_client_id, room_id);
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
