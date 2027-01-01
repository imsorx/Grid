use crate::error::{ClientError, Result};
use crate::net::tls::{build_tls_config, extract_tls_client_error, TlsTrustPolicy};
use futures_util::{SinkExt, StreamExt};
use grid_proto::ws::{ClientFrame, ServerEnvelope, ServerFrame, WS_PROTOCOL_VERSION};
use grid_proto::{SessionId, UserId};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async_tls_with_config, Connector};
use url::Url;

const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const OUTBOUND_QUEUE_CAPACITY: usize = 128;
const EVENT_QUEUE_CAPACITY: usize = 256;

/// Events emitted by the background WebSocket client loop.
#[derive(Debug, Clone, PartialEq)]
pub enum WsEvent {
    /// WebSocket handshake and `Hello`/`Ready` exchange succeeded.
    Connected {
        user_id: UserId,
        session_id: SessionId,
        current_seq: i64,
    },
    /// Server frame received on the active WebSocket connection.
    Frame(ServerFrame),
    /// Server indicated `last_seq` fell outside the replay window or lagged.
    ResyncRequired {
        oldest_available_seq: Option<i64>,
        current_seq: i64,
    },
    /// Connection closed or failed; the loop will retry with exponential backoff.
    Disconnected { reason: String },
    /// Non-recoverable error (such as TLS trust failure); the loop has stopped.
    FatalError(ClientError),
}

/// Cloneable control handle for sending frames to or shutting down the WebSocket loop.
#[derive(Clone, Debug)]
pub struct WsClientHandle {
    outbound_tx: mpsc::Sender<ClientFrame>,
    token_tx: watch::Sender<String>,
    shutdown_tx: watch::Sender<bool>,
}

impl WsClientHandle {
    /// Queues a [`ClientFrame`] to be sent over the active WebSocket connection.
    pub async fn send(&self, frame: ClientFrame) -> Result<()> {
        self.outbound_tx
            .send(frame)
            .await
            .map_err(|_| ClientError::Cancelled)
    }

    /// Attempts to queue a [`ClientFrame`] without waiting for channel capacity.
    pub fn try_send(&self, frame: ClientFrame) -> Result<()> {
        self.outbound_tx.try_send(frame).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => {
                ClientError::Network("WebSocket outbound queue is full".to_string())
            }
            mpsc::error::TrySendError::Closed(_) => ClientError::Cancelled,
        })
    }

    /// Updates the access token used for subsequent `Hello` reconnect handshakes.
    pub fn update_access_token(&self, access_token: impl Into<String>) {
        let _ = self.token_tx.send(access_token.into());
    }

    /// Signals the background WebSocket loop to close the connection and stop.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Spawns the resumable TLS WebSocket client loop for the given Grid server URL.
///
/// The loop automatically sends `ClientFrame::Hello` with the latest observed `seq`,
/// emits [`WsEvent`] values on the returned receiver, sends `ClientFrame::Ping` every 25s,
/// and reconnects with capped exponential backoff (500ms to 30s) until shutdown.
pub fn spawn_ws_loop(
    base_url: Url,
    tls_policy: TlsTrustPolicy,
    access_token: impl Into<String>,
    initial_last_seq: Option<i64>,
) -> Result<(WsClientHandle, mpsc::Receiver<WsEvent>)> {
    let ws_url = to_ws_url(&base_url)?;
    let tls_config = Arc::new(build_tls_config(tls_policy)?);

    let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
    let (token_tx, token_rx) = watch::channel(access_token.into());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    tokio::spawn(run_ws_loop(
        ws_url,
        tls_config,
        initial_last_seq,
        outbound_rx,
        events_tx,
        token_rx,
        shutdown_rx,
    ));

    let handle = WsClientHandle {
        outbound_tx,
        token_tx,
        shutdown_tx,
    };
    Ok((handle, events_rx))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionOutcome {
    Reconnect,
    Shutdown,
}

async fn run_ws_loop(
    ws_url: Url,
    tls_config: Arc<rustls::ClientConfig>,
    initial_last_seq: Option<i64>,
    mut outbound_rx: mpsc::Receiver<ClientFrame>,
    events_tx: mpsc::Sender<WsEvent>,
    token_rx: watch::Receiver<String>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut last_seq = initial_last_seq;
    let mut backoff = INITIAL_BACKOFF;

    loop {
        if *shutdown_rx.borrow() || events_tx.is_closed() || outbound_rx.is_closed() {
            break;
        }

        let connect_fut = tokio::time::timeout(
            CONNECT_TIMEOUT,
            connect_async_tls_with_config(
                ws_url.as_str(),
                None,
                false,
                Some(Connector::Rustls(Arc::clone(&tls_config))),
            ),
        );

        let ws_stream = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            _ = events_tx.closed() => break,
            res = connect_fut => match res {
                Ok(Ok((stream, _))) => stream,
                Ok(Err(err)) => {
                    if let Some(fatal) = extract_tls_client_error(&err).filter(is_fatal_tls_error) {
                        let _ = events_tx.send(WsEvent::FatalError(fatal)).await;
                        break;
                    }
                    if events_tx
                        .send(WsEvent::Disconnected {
                            reason: err.to_string(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if !sleep_backoff(backoff, &mut shutdown_rx, &events_tx).await {
                        break;
                    }
                    backoff = next_backoff(backoff);
                    continue;
                }
                Err(_) => {
                    if events_tx
                        .send(WsEvent::Disconnected {
                            reason: "WebSocket connection timed out".to_string(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if !sleep_backoff(backoff, &mut shutdown_rx, &events_tx).await {
                        break;
                    }
                    backoff = next_backoff(backoff);
                    continue;
                }
            },
        };

        let (mut ws_tx, mut ws_rx) = ws_stream.split();
        let hello = ClientFrame::Hello {
            version: WS_PROTOCOL_VERSION,
            access_token: token_rx.borrow().clone(),
            last_seq,
        };
        if send_client_frame(&mut ws_tx, &hello).await.is_err() {
            if events_tx
                .send(WsEvent::Disconnected {
                    reason: "failed to send Hello handshake".to_string(),
                })
                .await
                .is_err()
            {
                break;
            }
            if !sleep_backoff(backoff, &mut shutdown_rx, &events_tx).await {
                break;
            }
            backoff = next_backoff(backoff);
            continue;
        }

        let outcome = handle_connection(
            &mut ws_tx,
            &mut ws_rx,
            &mut last_seq,
            &mut backoff,
            &mut outbound_rx,
            &events_tx,
            &mut shutdown_rx,
        )
        .await;

        match outcome {
            ConnectionOutcome::Shutdown => break,
            ConnectionOutcome::Reconnect => {
                if !sleep_backoff(backoff, &mut shutdown_rx, &events_tx).await {
                    break;
                }
                backoff = next_backoff(backoff);
            }
        }
    }
}

async fn handle_connection<S, R>(
    ws_tx: &mut S,
    ws_rx: &mut R,
    last_seq: &mut Option<i64>,
    backoff: &mut Duration,
    outbound_rx: &mut mpsc::Receiver<ClientFrame>,
    events_tx: &mpsc::Sender<WsEvent>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ConnectionOutcome
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    R: futures_util::Stream<
            Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    let mut ping_interval = tokio::time::interval(HEARTBEAT_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate tick so the first heartbeat fires after 25s.
    ping_interval.tick().await;

    let mut awaiting_pong = false;

    loop {
        if *shutdown_rx.borrow() || events_tx.is_closed() {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                ws_tx.send(Message::Close(None)),
            )
            .await;
            return ConnectionOutcome::Shutdown;
        }
        tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        ws_tx.send(Message::Close(None)),
                    )
                    .await;
                    return ConnectionOutcome::Shutdown;
                }
            }
            _ = events_tx.closed() => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    ws_tx.send(Message::Close(None)),
                )
                .await;
                return ConnectionOutcome::Shutdown;
            }
            maybe_frame = outbound_rx.recv() => {
                let Some(frame) = maybe_frame else {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        ws_tx.send(Message::Close(None)),
                    )
                    .await;
                    return ConnectionOutcome::Shutdown;
                };
                if let Err(reason) = send_client_frame(ws_tx, &frame).await {
                    let _ = events_tx.send(WsEvent::Disconnected { reason }).await;
                    return ConnectionOutcome::Reconnect;
                }
            }
            _ = ping_interval.tick() => {
                if awaiting_pong {
                    let _ = events_tx
                        .send(WsEvent::Disconnected {
                            reason: "heartbeat pong timeout".to_string(),
                        })
                        .await;
                    return ConnectionOutcome::Reconnect;
                }
                let ping = ClientFrame::Ping {
                    ts: Some(now_unix_millis()),
                };
                if let Err(reason) = send_client_frame(ws_tx, &ping).await {
                    let _ = events_tx.send(WsEvent::Disconnected { reason }).await;
                    return ConnectionOutcome::Reconnect;
                }
                awaiting_pong = true;
            }
            incoming = ws_rx.next() => {
                match incoming {
                    None => {
                        let _ = events_tx
                            .send(WsEvent::Disconnected {
                                reason: "connection closed".to_string(),
                            })
                            .await;
                        return ConnectionOutcome::Reconnect;
                    }
                    Some(Err(err)) => {
                        let _ = events_tx
                            .send(WsEvent::Disconnected {
                                reason: err.to_string(),
                            })
                            .await;
                        return ConnectionOutcome::Reconnect;
                    }
                    Some(Ok(Message::Text(text))) => {
                        let Ok(envelope) = serde_json::from_str::<ServerEnvelope>(&text) else {
                            continue;
                        };
                        if let Some(seq) = envelope.seq {
                            *last_seq = Some(last_seq.map_or(seq, |prev| prev.max(seq)));
                        }
                        match envelope.event {
                            ServerFrame::Ready {
                                user_id,
                                session_id,
                                current_seq,
                            } => {
                                *backoff = INITIAL_BACKOFF;
                                if events_tx
                                    .send(WsEvent::Connected {
                                        user_id,
                                        session_id,
                                        current_seq,
                                    })
                                    .await
                                    .is_err()
                                {
                                    return ConnectionOutcome::Shutdown;
                                }
                            }
                            ServerFrame::Pong { .. } => {
                                awaiting_pong = false;
                            }
                            ServerFrame::ResyncRequired {
                                oldest_available_seq,
                                current_seq,
                            } => {
                                if events_tx
                                    .send(WsEvent::ResyncRequired {
                                        oldest_available_seq,
                                        current_seq,
                                    })
                                    .await
                                    .is_err()
                                {
                                    return ConnectionOutcome::Shutdown;
                                }
                            }
                            revoked @ ServerFrame::SessionRevoked { .. } => {
                                let _ = events_tx.send(WsEvent::Frame(revoked)).await;
                                return ConnectionOutcome::Shutdown;
                            }
                            other => {
                                if events_tx.send(WsEvent::Frame(other)).await.is_err() {
                                    return ConnectionOutcome::Shutdown;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let reason = frame
                            .map(|f| f.reason.to_string())
                            .filter(|r| !r.is_empty())
                            .unwrap_or_else(|| "connection closed by server".to_string());
                        let _ = events_tx.send(WsEvent::Disconnected { reason }).await;
                        return ConnectionOutcome::Reconnect;
                    }
                    Some(Ok(Message::Pong(_))) => {
                        awaiting_pong = false;
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn send_client_frame<S>(ws_tx: &mut S, frame: &ClientFrame) -> std::result::Result<(), String>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let json = serde_json::to_string(frame).map_err(|e| e.to_string())?;
    tokio::time::timeout(SEND_TIMEOUT, ws_tx.send(Message::Text(json.into())))
        .await
        .map_err(|_| "WebSocket send timed out".to_string())?
        .map_err(|e| e.to_string())
}

async fn sleep_backoff(
    duration: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
    events_tx: &mpsc::Sender<WsEvent>,
) -> bool {
    if *shutdown_rx.borrow() || events_tx.is_closed() {
        return false;
    }
    tokio::select! {
        biased;
        res = shutdown_rx.changed() => {
            !(res.is_err() || *shutdown_rx.borrow())
        }
        _ = events_tx.closed() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_BACKOFF)
}

fn is_fatal_tls_error(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::TlsUntrusted { .. } | ClientError::TlsFingerprintMismatch { .. }
    )
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn to_ws_url(base_url: &Url) -> Result<Url> {
    let mut url = base_url.clone();
    match url.scheme() {
        "https" => {
            url.set_scheme("wss")
                .map_err(|_| ClientError::Protocol("invalid https URL for WebSocket".into()))?;
        }
        "http" => {
            url.set_scheme("ws")
                .map_err(|_| ClientError::Protocol("invalid http URL for WebSocket".into()))?;
        }
        "wss" | "ws" => {}
        other => {
            return Err(ClientError::Protocol(format!(
                "unsupported WebSocket URL scheme: {other}"
            )));
        }
    }

    let trimmed = url.path().trim_end_matches('/');
    if !trimmed.ends_with("/ws") {
        let new_path = if trimmed.is_empty() {
            "/api/v1/ws".to_string()
        } else if trimmed.ends_with("/api/v1") {
            format!("{trimmed}/ws")
        } else {
            format!("{trimmed}/api/v1/ws")
        };
        url.set_path(&new_path);
    }

    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps_at_thirty_seconds() {
        let mut b = INITIAL_BACKOFF;
        let expected = [
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
            Duration::from_secs(16),
            Duration::from_secs(30),
            Duration::from_secs(30),
        ];
        for exp in expected {
            assert_eq!(b, exp);
            b = next_backoff(b);
        }
    }

    #[test]
    fn to_ws_url_converts_schemes_and_normalizes_ws_path() {
        assert_eq!(
            to_ws_url(&Url::parse("https://localhost:8443").unwrap())
                .unwrap()
                .as_str(),
            "wss://localhost:8443/api/v1/ws"
        );
        assert_eq!(
            to_ws_url(&Url::parse("https://localhost:8443/api/v1").unwrap())
                .unwrap()
                .as_str(),
            "wss://localhost:8443/api/v1/ws"
        );
        assert_eq!(
            to_ws_url(&Url::parse("wss://localhost:8443/api/v1/ws").unwrap())
                .unwrap()
                .as_str(),
            "wss://localhost:8443/api/v1/ws"
        );
        assert_eq!(
            to_ws_url(&Url::parse("http://127.0.0.1:8080/grid").unwrap())
                .unwrap()
                .as_str(),
            "ws://127.0.0.1:8080/grid/api/v1/ws"
        );
        assert!(to_ws_url(&Url::parse("ftp://example.com").unwrap()).is_err());
    }
}
