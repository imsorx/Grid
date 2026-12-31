pub mod hub;

pub use hub::{DisconnectSignal, EventHub, OutboundFrame, RegisteredConnection, WsConfig};

use crate::auth::middleware::{authenticate_access_token, is_session_active, AuthUser};
use crate::error::ServerError;
use crate::routes::auth::status_mode_str;
use crate::routes::channels::load_channel_access;
use crate::routes::messages::require_not_timed_out;
use crate::services::events::{
    append_event, event_log_bounds, load_events_since, StoredEvent, REPLAY_BATCH_SIZE,
};
use crate::services::metrics::Metrics;
use crate::AppState;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use grid_proto::{
    ApiError, ChannelId, ClientFrame, ErrorCode, Permission, ServerEnvelope, ServerFrame,
    StatusMode, UserId, WS_PROTOCOL_VERSION,
};
use sqlx::PgConnection;
use std::collections::{HashMap, HashSet};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

const MAX_CUSTOM_STATUS_CHARS: usize = 128;
const MAX_WS_MESSAGE_SIZE: usize = 64 * 1024;
const MAX_WS_FRAME_SIZE: usize = 64 * 1024;
const CLOSE_CODE_GOING_AWAY: u16 = 1001;
const CLOSE_CODE_POLICY: u16 = 1008;

struct UnregisterGuard {
    hub: EventHub,
    metrics: Metrics,
    conn_id: u64,
}

impl Drop for UnregisterGuard {
    fn drop(&mut self) {
        self.hub.unregister(self.conn_id);
        self.metrics.dec_ws_connections_active();
    }
}

pub async fn ws_upgrade(State(state): State<AppState>, ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.max_message_size(MAX_WS_MESSAGE_SIZE)
        .max_frame_size(MAX_WS_FRAME_SIZE)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: AppState) {
    let ws_cfg = state.event_hub.config();
    let (mut ws_tx, mut ws_rx) = socket.split();

    let (auth, last_seq) = match tokio::time::timeout(
        ws_cfg.hello_timeout,
        wait_for_hello(&mut ws_rx, &state),
    )
    .await
    {
        Ok(Ok(Some(res))) => res,
        Ok(Ok(None)) => return,
        Ok(Err((code, msg))) => {
            send_error_and_close(&mut ws_tx, code, msg, CLOSE_CODE_POLICY).await;
            return;
        }
        Err(_) => {
            send_error_and_close(
                &mut ws_tx,
                ErrorCode::Unauthorized,
                "hello handshake timed out",
                CLOSE_CODE_POLICY,
            )
            .await;
            return;
        }
    };

    if state.event_hub.is_shutting_down() {
        let _ = send_close(&mut ws_tx, CLOSE_CODE_GOING_AWAY, "server shutting down").await;
        return;
    }

    let registered = state
        .event_hub
        .register(auth.user_id, auth.session_id, auth.device_id);
    let conn_id = registered.id;
    state.metrics.inc_ws_connections_active();
    let unregister = UnregisterGuard {
        hub: state.event_hub.clone(),
        metrics: state.metrics.clone(),
        conn_id,
    };

    match is_session_active(&state.pool, auth.user_id, auth.session_id, auth.device_id).await {
        Ok(true) => {}
        Ok(false) => {
            send_error_and_close(
                &mut ws_tx,
                ErrorCode::Unauthorized,
                "session is invalid or revoked",
                CLOSE_CODE_POLICY,
            )
            .await;
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to re-check session during ws handshake");
            send_error_and_close(
                &mut ws_tx,
                ErrorCode::Internal,
                "internal server error",
                CLOSE_CODE_GOING_AWAY,
            )
            .await;
            return;
        }
    }

    if let Some(sig) = take_disconnect_signal(&registered.disconnect_rx) {
        send_disconnect_and_close(&mut ws_tx, sig, ws_cfg.send_timeout).await;
        return;
    }

    let bounds = match event_log_bounds(&state.pool).await {
        Ok(b) => b,
        Err(err) => {
            tracing::error!(error = %err, "failed to query event_log bounds");
            send_error_and_close(
                &mut ws_tx,
                ErrorCode::Internal,
                "internal server error",
                CLOSE_CODE_GOING_AWAY,
            )
            .await;
            return;
        }
    };
    let current_seq = bounds.current_seq();

    if let Some(sig) = take_disconnect_signal(&registered.disconnect_rx) {
        send_disconnect_and_close(&mut ws_tx, sig, ws_cfg.send_timeout).await;
        return;
    }

    let ready = ServerEnvelope::new(
        None,
        ServerFrame::Ready {
            user_id: auth.user_id,
            session_id: auth.session_id,
            current_seq,
        },
    );
    if send_envelope_raw(&mut ws_tx, &ready, ws_cfg.send_timeout)
        .await
        .is_err()
    {
        return;
    }

    let mut replayed_seqs = HashSet::new();
    if let Some(client_last_seq) = last_seq {
        if bounds.needs_resync(client_last_seq) {
            let resync = ServerEnvelope::new(
                None,
                ServerFrame::ResyncRequired {
                    oldest_available_seq: bounds.min_seq,
                    current_seq,
                },
            );
            if send_envelope_raw(&mut ws_tx, &resync, ws_cfg.send_timeout)
                .await
                .is_err()
            {
                return;
            }
        } else if client_last_seq < current_seq {
            match replay_events(
                &state,
                auth.user_id,
                client_last_seq,
                current_seq,
                &mut ws_tx,
                &registered.disconnect_rx,
                &registered.shutdown_rx,
                ws_cfg.send_timeout,
            )
            .await
            {
                Ok(seqs) => replayed_seqs = seqs,
                Err(ReplayError::SendFailed) | Err(ReplayError::Disconnected) => return,
                Err(ReplayError::Db(err)) => {
                    tracing::error!(error = %err, "failed to replay event_log");
                    send_error_and_close(
                        &mut ws_tx,
                        ErrorCode::Internal,
                        "internal server error",
                        CLOSE_CODE_GOING_AWAY,
                    )
                    .await;
                    return;
                }
            }
        }
    }

    let (pong_tx, pong_rx) = watch::channel(0_u64);
    let RegisteredConnection {
        id: _,
        durable_rx,
        ephemeral_rx,
        disconnect_rx,
        shutdown_rx,
        mut broadcast_rx,
    } = registered;

    let mut writer_task = tokio::spawn(run_writer(
        ws_tx,
        durable_rx,
        ephemeral_rx,
        disconnect_rx,
        shutdown_rx,
        pong_rx,
        ws_cfg,
    ));

    loop {
        tokio::select! {
            _ = &mut writer_task => break,
            recv = broadcast_rx.recv() => {
                match recv {
                    Ok(ev) => {
                        if ev.seq <= current_seq && replayed_seqs.remove(&ev.seq) {
                            continue;
                        }
                        match can_deliver_event_pool(&state, auth.user_id, &ev).await {
                            Ok(true) => {
                                match serde_json::from_value::<ServerFrame>(ev.payload) {
                                    Ok(frame) => {
                                        if !state.event_hub.try_send_durable(
                                            conn_id,
                                            ServerEnvelope::new(Some(ev.seq), frame),
                                        ) {
                                            break;
                                        }
                                    }
                                    Err(err) => {
                                        tracing::error!(
                                            seq = ev.seq,
                                            event_type = %ev.event_type,
                                            error = %err,
                                            "failed to deserialize event payload"
                                        );
                                    }
                                }
                            }
                            Ok(false) => {}
                            Err(err) => {
                                tracing::error!(
                                    seq = ev.seq,
                                    error = %err,
                                    "failed to authorize live ws event"
                                );
                            }
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            user_id = %auth.user_id,
                            skipped,
                            "ws broadcast receiver lagged; requesting resync"
                        );
                        if let Ok(latest) = event_log_bounds(&state.pool).await {
                            let resync = ServerEnvelope::new(
                                None,
                                ServerFrame::ResyncRequired {
                                    oldest_available_seq: latest.min_seq,
                                    current_seq: latest.current_seq(),
                                },
                            );
                            if !state.event_hub.try_send_durable(conn_id, resync) {
                                break;
                            }
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Pong(_))) => {
                        pong_tx.send_modify(|n| *n = n.wrapping_add(1));
                    }
                    Some(Ok(Message::Ping(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(Message::Binary(_))) => {
                        send_error_frame(
                            &state.event_hub,
                            conn_id,
                            ErrorCode::BadRequest,
                            "expected JSON text frame",
                        );
                    }
                    Some(Ok(Message::Text(text))) => {
                        let frame = match serde_json::from_str::<ClientFrame>(&text) {
                            Ok(f) => f,
                            Err(_) => {
                                send_error_frame(
                                    &state.event_hub,
                                    conn_id,
                                    ErrorCode::BadRequest,
                                    "invalid client frame",
                                );
                                continue;
                            }
                        };
                        if !handle_client_frame(&state, conn_id, auth, frame).await {
                            break;
                        }
                    }
                }
            }
        }
    }

    // Drop the registry entry first so `durable_rx` closes immediately for normal client disconnects,
    // while giving `writer_task` a short grace window to flush any pending `DisconnectSignal`.
    drop(unregister);
    if tokio::time::timeout(std::time::Duration::from_secs(2), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
}

async fn wait_for_hello(
    ws_rx: &mut futures_util::stream::SplitStream<WebSocket>,
    state: &AppState,
) -> Result<Option<(crate::auth::middleware::AuthUser, Option<i64>)>, (ErrorCode, String)> {
    while let Some(item) = ws_rx.next().await {
        let msg = match item {
            Ok(m) => m,
            Err(_) => return Ok(None),
        };
        match msg {
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => return Ok(None),
            Message::Binary(_) => {
                return Err((
                    ErrorCode::BadRequest,
                    "hello frame must be JSON text".to_string(),
                ));
            }
            Message::Text(text) => {
                let frame: ClientFrame = serde_json::from_str(&text).map_err(|_| {
                    (ErrorCode::BadRequest, "invalid hello frame".to_string())
                })?;
                let (version, access_token, last_seq) = match frame {
                    ClientFrame::Hello {
                        version,
                        access_token,
                        last_seq,
                    } => (version, access_token, last_seq),
                    _ => {
                        return Err((
                            ErrorCode::BadRequest,
                            "first frame must be hello".to_string(),
                        ));
                    }
                };
                if version != WS_PROTOCOL_VERSION {
                    return Err((
                        ErrorCode::BadRequest,
                        format!("unsupported protocol version {version}"),
                    ));
                }
                let auth = authenticate_access_token(
                    &state.pool,
                    &access_token,
                    &state.config.jwt_secret,
                )
                .await
                .map_err(|err| {
                    let (_, api_err) = err.status_and_body();
                    (api_err.code, api_err.message)
                })?;
                return Ok(Some((auth, last_seq)));
            }
        }
    }
    Ok(None)
}

enum ReplayError {
    SendFailed,
    Disconnected,
    Db(ServerError),
}

async fn check_replay_abort(
    ws_tx: &mut SplitSink<WebSocket, Message>,
    disconnect_rx: &watch::Receiver<Option<DisconnectSignal>>,
    shutdown_rx: &watch::Receiver<bool>,
    send_timeout: std::time::Duration,
) -> Result<(), ReplayError> {
    if is_shutdown(shutdown_rx) {
        let _ = send_close(ws_tx, CLOSE_CODE_GOING_AWAY, "server shutting down").await;
        return Err(ReplayError::Disconnected);
    }
    if let Some(sig) = take_disconnect_signal(disconnect_rx) {
        send_disconnect_and_close(ws_tx, sig, send_timeout).await;
        return Err(ReplayError::Disconnected);
    }
    Ok(())
}

async fn replay_events(
    state: &AppState,
    user_id: UserId,
    after_seq: i64,
    up_to_seq: i64,
    ws_tx: &mut SplitSink<WebSocket, Message>,
    disconnect_rx: &watch::Receiver<Option<DisconnectSignal>>,
    shutdown_rx: &watch::Receiver<bool>,
    send_timeout: std::time::Duration,
) -> Result<HashSet<i64>, ReplayError> {
    let mut channel_cache: HashMap<Uuid, bool> = HashMap::new();
    let mut sent = HashSet::new();
    let mut cursor = after_seq;

    while cursor < up_to_seq {
        check_replay_abort(ws_tx, disconnect_rx, shutdown_rx, send_timeout).await?;

        let events = load_events_since(&state.pool, cursor, up_to_seq, REPLAY_BATCH_SIZE)
            .await
            .map_err(ReplayError::Db)?;
        let Some(last_ev) = events.last() else {
            break;
        };
        cursor = last_ev.seq;

        // Authorize the batch while holding one pooled connection, then release it before any WS I/O.
        let mut outgoing = Vec::with_capacity(events.len());
        {
            let mut conn = state
                .pool
                .acquire()
                .await
                .map_err(|e| ReplayError::Db(e.into()))?;
            for ev in events {
                let allowed = can_deliver_event_cached(&mut conn, user_id, &ev, &mut channel_cache)
                    .await
                    .map_err(ReplayError::Db)?;
                if !allowed {
                    continue;
                }
                match serde_json::from_value::<ServerFrame>(ev.payload) {
                    Ok(frame) => {
                        outgoing.push((ev.seq, ServerEnvelope::new(Some(ev.seq), frame)));
                    }
                    Err(err) => {
                        tracing::error!(
                            seq = ev.seq,
                            event_type = %ev.event_type,
                            error = %err,
                            "failed to deserialize replayed event payload"
                        );
                    }
                }
            }
        }

        for (seq, env) in outgoing {
            check_replay_abort(ws_tx, disconnect_rx, shutdown_rx, send_timeout).await?;
            if send_envelope_raw(ws_tx, &env, send_timeout).await.is_err() {
                return Err(ReplayError::SendFailed);
            }
            sent.insert(seq);
        }
    }

    Ok(sent)
}

async fn can_deliver_event_pool(
    state: &AppState,
    user_id: UserId,
    event: &StoredEvent,
) -> Result<bool, ServerError> {
    match event.scope.as_str() {
        "user" => Ok(event.scope_id == Some(user_id.as_uuid())),
        "workspace" if event.event_type == "channel_deleted" || event.channel_id.is_none() => {
            Ok(true)
        }
        "workspace" | "channel" => {
            let mut conn = state.pool.acquire().await?;
            let mut cache = HashMap::new();
            can_deliver_event_cached(&mut conn, user_id, event, &mut cache).await
        }
        _ => Ok(false),
    }
}

async fn can_deliver_event_cached(
    conn: &mut PgConnection,
    user_id: UserId,
    event: &StoredEvent,
    channel_cache: &mut HashMap<Uuid, bool>,
) -> Result<bool, ServerError> {
    match event.scope.as_str() {
        "workspace" => {
            if event.event_type == "channel_deleted" {
                return Ok(true);
            }
            let Some(ch_id) = event.channel_id else {
                return Ok(true);
            };
            check_channel_visible_cached(conn, user_id, ch_id, channel_cache).await
        }
        "user" => Ok(event.scope_id == Some(user_id.as_uuid())),
        "channel" => {
            let Some(ch_uuid) = event
                .scope_id
                .or_else(|| event.channel_id.map(|id| id.as_uuid()))
            else {
                return Ok(false);
            };
            check_channel_visible_cached(conn, user_id, ChannelId::from_uuid(ch_uuid), channel_cache)
                .await
        }
        _ => Ok(false),
    }
}

async fn check_channel_visible_cached(
    conn: &mut PgConnection,
    user_id: UserId,
    channel_id: ChannelId,
    cache: &mut HashMap<Uuid, bool>,
) -> Result<bool, ServerError> {
    let raw = channel_id.as_uuid();
    if let Some(&allowed) = cache.get(&raw) {
        return Ok(allowed);
    }
    let allowed = match load_channel_access(conn, user_id, channel_id, false).await {
        Ok(_) => true,
        Err(ServerError::NotFound(_)) => false,
        Err(err) => return Err(err),
    };
    cache.insert(raw, allowed);
    Ok(allowed)
}

async fn handle_client_frame(
    state: &AppState,
    conn_id: u64,
    auth: AuthUser,
    frame: ClientFrame,
) -> bool {
    match frame {
        ClientFrame::Ping { ts } => state
            .event_hub
            .try_send_durable(conn_id, ServerEnvelope::new(None, ServerFrame::Pong { ts })),
        ClientFrame::Typing {
            channel_id,
            thread_root_id,
        } => handle_typing(state, conn_id, auth, channel_id, thread_root_id).await,
        ClientFrame::SetPresence {
            status_mode,
            custom_status,
        } => handle_set_presence(state, conn_id, auth, status_mode, custom_status).await,
        ClientFrame::CallSignal { .. } => {
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::FeatureDisabled,
                "voice and video calls are disabled in this version",
            );
            true
        }
        ClientFrame::SubscribeChannels { .. } => true,
        ClientFrame::Hello { .. } => {
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::BadRequest,
                "already authenticated",
            );
            true
        }
    }
}

async fn handle_typing(
    state: &AppState,
    conn_id: u64,
    auth: AuthUser,
    channel_id: ChannelId,
    thread_root_id: Option<grid_proto::MessageId>,
) -> bool {
    let user_id = auth.user_id;
    match is_session_active(&state.pool, auth.user_id, auth.session_id, auth.device_id).await {
        Ok(true) => {}
        Ok(false) => {
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::Unauthorized,
                "session is invalid or revoked",
            );
            return false;
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to check session validity for typing");
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::Internal,
                "internal server error",
            );
            return true;
        }
    }

    let mut conn = match state.pool.acquire().await {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(error = %err, "failed to acquire db conn for typing");
            return true;
        }
    };
    let access = match load_channel_access(&mut conn, user_id, channel_id, false).await {
        Ok(a) => a,
        Err(err) => {
            let (_, api_err) = err.status_and_body();
            send_error_frame(&state.event_hub, conn_id, api_err.code, api_err.message);
            return true;
        }
    };
    if !access.effective_perms.contains(Permission::SEND_MESSAGES) {
        send_error_frame(
            &state.event_hub,
            conn_id,
            ErrorCode::Forbidden,
            "insufficient permissions",
        );
        return true;
    }
    if let Err(err) = require_not_timed_out(&mut conn, user_id).await {
        let (_, api_err) = err.status_and_body();
        send_error_frame(&state.event_hub, conn_id, api_err.code, api_err.message);
        return true;
    }

    let candidates = state.event_hub.connected_user_ids(user_id);
    let mut authorized = Vec::with_capacity(candidates.len());
    for candidate_id in candidates {
        match load_channel_access(&mut conn, candidate_id, channel_id, false).await {
            Ok(_) => authorized.push(candidate_id),
            Err(ServerError::NotFound(_)) => {}
            Err(err) => {
                tracing::error!(error = %err, "failed to authorize typing recipient");
            }
        }
    }

    state.event_hub.send_ephemeral_to_users(
        &authorized,
        ServerFrame::TypingStarted {
            channel_id,
            thread_root_id,
            user_id,
        },
    );
    true
}

async fn handle_set_presence(
    state: &AppState,
    conn_id: u64,
    auth: AuthUser,
    status_mode: StatusMode,
    custom_status: Option<String>,
) -> bool {
    let user_id = auth.user_id;
    match is_session_active(&state.pool, auth.user_id, auth.session_id, auth.device_id).await {
        Ok(true) => {}
        Ok(false) => {
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::Unauthorized,
                "session is invalid or revoked",
            );
            return false;
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to check session validity for presence");
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::Internal,
                "internal server error",
            );
            return true;
        }
    }
    let normalized_custom = match custom_status {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > MAX_CUSTOM_STATUS_CHARS {
                send_error_frame(
                    &state.event_hub,
                    conn_id,
                    ErrorCode::Validation,
                    format!("custom status must be at most {MAX_CUSTOM_STATUS_CHARS} characters"),
                );
                return true;
            } else {
                Some(trimmed.to_string())
            }
        }
    };

    let mut tx = match state.pool.begin().await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::error!(error = %err, "failed to start presence tx");
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::Internal,
                "internal server error",
            );
            return true;
        }
    };

    let updated = match sqlx::query(
        "UPDATE users \
         SET status_mode = $1::status_mode, custom_status = $2, updated_at = now() \
         WHERE id = $3 AND account_state = 'active'",
    )
    .bind(status_mode_str(status_mode))
    .bind(&normalized_custom)
    .bind(user_id.as_uuid())
    .execute(&mut *tx)
    .await
    {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "failed to update user presence");
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::Internal,
                "internal server error",
            );
            return true;
        }
    };

    if updated.rows_affected() == 0 {
        send_error_frame(
            &state.event_hub,
            conn_id,
            ErrorCode::Unauthorized,
            "account is no longer active",
        );
        return false;
    }

    let frame = ServerFrame::PresenceUpdated {
        user_id,
        status_mode,
        custom_status: normalized_custom,
    };
    let payload = match serde_json::to_value(&frame) {
        Ok(val) => val,
        Err(err) => {
            tracing::error!(error = %err, "failed to serialize presence_updated");
            return true;
        }
    };

    let seq = match append_event(
        &mut *tx,
        None,
        "workspace",
        None,
        "presence_updated",
        payload.clone(),
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(error = %err, "failed to append presence_updated event");
            send_error_frame(
                &state.event_hub,
                conn_id,
                ErrorCode::Internal,
                "internal server error",
            );
            return true;
        }
    };

    if let Err(err) = tx.commit().await {
        tracing::error!(error = %err, "failed to commit presence_updated tx");
        send_error_frame(
            &state.event_hub,
            conn_id,
            ErrorCode::Internal,
            "internal server error",
        );
        return true;
    }

    state.event_hub.publish(StoredEvent {
        seq,
        channel_id: None,
        scope: "workspace".to_string(),
        scope_id: None,
        event_type: "presence_updated".to_string(),
        payload,
    });
    true
}

fn take_disconnect_signal(
    rx: &watch::Receiver<Option<DisconnectSignal>>,
) -> Option<DisconnectSignal> {
    rx.borrow().clone()
}

async fn wait_disconnect_signal(
    rx: &mut watch::Receiver<Option<DisconnectSignal>>,
) -> DisconnectSignal {
    loop {
        if let Some(sig) = take_disconnect_signal(rx) {
            return sig;
        }
        if rx.changed().await.is_err() {
            if let Some(sig) = take_disconnect_signal(rx) {
                return sig;
            }
            std::future::pending::<()>().await;
        }
    }
}

fn is_shutdown(rx: &watch::Receiver<bool>) -> bool {
    *rx.borrow()
}

async fn run_writer(
    mut ws_tx: SplitSink<WebSocket, Message>,
    mut durable_rx: mpsc::Receiver<OutboundFrame>,
    mut ephemeral_rx: mpsc::Receiver<OutboundFrame>,
    mut disconnect_rx: watch::Receiver<Option<DisconnectSignal>>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut pong_rx: watch::Receiver<u64>,
    cfg: WsConfig,
) {
    let mut ping_interval = tokio::time::interval(cfg.ping_interval);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick so the first ping fires after `cfg.ping_interval`.
    ping_interval.tick().await;

    let mut pending_pong_deadline: Option<tokio::time::Instant> = None;
    let mut ping_counter = 0_u64;

    loop {
        if is_shutdown(&shutdown_rx) {
            let _ = send_close(&mut ws_tx, CLOSE_CODE_GOING_AWAY, "server shutting down").await;
            break;
        }
        if let Some(sig) = take_disconnect_signal(&disconnect_rx) {
            send_disconnect_and_close(&mut ws_tx, sig, cfg.send_timeout).await;
            break;
        }

        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if is_shutdown(&shutdown_rx) {
                    let _ = send_close(&mut ws_tx, CLOSE_CODE_GOING_AWAY, "server shutting down").await;
                }
                break;
            }
            sig = wait_disconnect_signal(&mut disconnect_rx) => {
                send_disconnect_and_close(&mut ws_tx, sig, cfg.send_timeout).await;
                break;
            }
            res = pong_rx.changed() => {
                if res.is_err() {
                    break;
                }
                pending_pong_deadline = None;
            }
            _ = async {
                if let Some(deadline) = pending_pong_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                let _ = send_close(&mut ws_tx, CLOSE_CODE_GOING_AWAY, "ping timeout").await;
                break;
            }
            maybe_durable = durable_rx.recv() => {
                let Some(OutboundFrame::Durable(env)) = maybe_durable else {
                    if let Some(sig) = take_disconnect_signal(&disconnect_rx) {
                        send_disconnect_and_close(&mut ws_tx, sig, cfg.send_timeout).await;
                    }
                    break;
                };
                if !send_with_cancel(&mut ws_tx, env, &mut shutdown_rx, &mut disconnect_rx, cfg.send_timeout).await {
                    break;
                }
            }
            _ = ping_interval.tick() => {
                if pending_pong_deadline.is_none() {
                    ping_counter = ping_counter.wrapping_add(1);
                    let ping_msg = Message::Ping(ping_counter.to_be_bytes().to_vec().into());
                    let send_ok = tokio::select! {
                        biased;
                        _ = shutdown_rx.changed() => {
                            let _ = send_close(&mut ws_tx, CLOSE_CODE_GOING_AWAY, "server shutting down").await;
                            false
                        }
                        sig = wait_disconnect_signal(&mut disconnect_rx) => {
                            send_disconnect_and_close(&mut ws_tx, sig, cfg.send_timeout).await;
                            false
                        }
                        res = tokio::time::timeout(cfg.send_timeout, ws_tx.send(ping_msg)) => {
                            matches!(res, Ok(Ok(())))
                        }
                    };
                    if !send_ok {
                        break;
                    }
                    pending_pong_deadline = Some(tokio::time::Instant::now() + cfg.pong_timeout);
                }
            }
            maybe_ephemeral = ephemeral_rx.recv() => {
                let Some(OutboundFrame::Ephemeral(env)) = maybe_ephemeral else {
                    if let Some(sig) = take_disconnect_signal(&disconnect_rx) {
                        send_disconnect_and_close(&mut ws_tx, sig, cfg.send_timeout).await;
                    }
                    break;
                };
                if !send_with_cancel(&mut ws_tx, env, &mut shutdown_rx, &mut disconnect_rx, cfg.send_timeout).await {
                    break;
                }
            }
        }
    }
}

async fn send_with_cancel(
    ws_tx: &mut SplitSink<WebSocket, Message>,
    env: ServerEnvelope,
    shutdown_rx: &mut watch::Receiver<bool>,
    disconnect_rx: &mut watch::Receiver<Option<DisconnectSignal>>,
    send_timeout: std::time::Duration,
) -> bool {
    let Ok(json) = serde_json::to_string(&env) else {
        return true;
    };
    tokio::select! {
        biased;
        res = shutdown_rx.changed() => {
            if res.is_ok() && is_shutdown(&shutdown_rx) {
                let _ = send_close(ws_tx, CLOSE_CODE_GOING_AWAY, "server shutting down").await;
            }
            return false;
        }
        sig = wait_disconnect_signal(disconnect_rx) => {
            send_disconnect_and_close(ws_tx, sig, send_timeout).await;
            return false;
        }
        res = tokio::time::timeout(send_timeout, ws_tx.send(Message::Text(json.into()))) => {
            matches!(res, Ok(Ok(())))
        }
    }
}

async fn send_disconnect_and_close(
    ws_tx: &mut SplitSink<WebSocket, Message>,
    sig: DisconnectSignal,
    send_timeout: std::time::Duration,
) {
    if let Some(frame) = sig.final_frame {
        let _ = send_envelope_raw(ws_tx, &frame, send_timeout).await;
    }
    let code = if sig.reason == "session_revoked" {
        CLOSE_CODE_POLICY
    } else {
        CLOSE_CODE_GOING_AWAY
    };
    let _ = send_close(ws_tx, code, sig.reason).await;
}

fn send_error_frame(hub: &EventHub, conn_id: u64, code: ErrorCode, msg: impl Into<String>) {
    let env = ServerEnvelope::new(
        None,
        ServerFrame::Error {
            error: ApiError::new(code, msg),
        },
    );
    let _ = hub.try_send_durable(conn_id, env);
}

async fn send_envelope_raw(
    ws_tx: &mut SplitSink<WebSocket, Message>,
    env: &ServerEnvelope,
    timeout: std::time::Duration,
) -> Result<(), ()> {
    let json = serde_json::to_string(env).map_err(|_| ())?;
    tokio::time::timeout(timeout, ws_tx.send(Message::Text(json.into())))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn send_close(
    ws_tx: &mut SplitSink<WebSocket, Message>,
    code: u16,
    reason: &'static str,
) -> Result<(), ()> {
    let frame = CloseFrame {
        code,
        reason: reason.into(),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        ws_tx.send(Message::Close(Some(frame))),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())
}

async fn send_error_and_close(
    ws_tx: &mut SplitSink<WebSocket, Message>,
    code: ErrorCode,
    msg: impl Into<String>,
    close_code: u16,
) {
    let env = ServerEnvelope::new(
        None,
        ServerFrame::Error {
            error: ApiError::new(code, msg),
        },
    );
    let _ = send_envelope_raw(ws_tx, &env, std::time::Duration::from_secs(2)).await;
    let _ = send_close(ws_tx, close_code, "handshake failed").await;
}
