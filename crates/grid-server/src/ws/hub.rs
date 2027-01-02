use crate::services::events::StoredEvent;
use grid_proto::{DeviceId, ServerEnvelope, ServerFrame, SessionId, UserId};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{broadcast, mpsc, watch};

const DEFAULT_HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(30);
const DEFAULT_PONG_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_DURABLE_QUEUE_CAPACITY: usize = 64;
const DEFAULT_EPHEMERAL_QUEUE_CAPACITY: usize = 16;
const DEFAULT_BROADCAST_CAPACITY: usize = 1024;

#[derive(Debug, Clone, Copy)]
pub struct WsConfig {
    pub hello_timeout: Duration,
    pub ping_interval: Duration,
    pub pong_timeout: Duration,
    pub send_timeout: Duration,
    pub durable_queue_capacity: usize,
    pub ephemeral_queue_capacity: usize,
    pub broadcast_capacity: usize,
}

impl Default for WsConfig {
    fn default() -> Self {
        Self {
            hello_timeout: DEFAULT_HELLO_TIMEOUT,
            ping_interval: DEFAULT_PING_INTERVAL,
            pong_timeout: DEFAULT_PONG_TIMEOUT,
            send_timeout: DEFAULT_SEND_TIMEOUT,
            durable_queue_capacity: DEFAULT_DURABLE_QUEUE_CAPACITY,
            ephemeral_queue_capacity: DEFAULT_EPHEMERAL_QUEUE_CAPACITY,
            broadcast_capacity: DEFAULT_BROADCAST_CAPACITY,
        }
    }
}

#[derive(Debug, Clone)]
pub enum OutboundFrame {
    Durable(ServerEnvelope),
    Ephemeral(ServerEnvelope),
}

#[derive(Debug, Clone)]
pub struct DisconnectSignal {
    pub reason: &'static str,
    pub final_frame: Option<ServerEnvelope>,
}

struct ConnectionEntry {
    user_id: UserId,
    session_id: SessionId,
    device_id: DeviceId,
    durable_tx: mpsc::Sender<OutboundFrame>,
    ephemeral_tx: mpsc::Sender<OutboundFrame>,
    disconnect_tx: watch::Sender<Option<DisconnectSignal>>,
}

pub struct RegisteredConnection {
    pub id: u64,
    pub durable_rx: mpsc::Receiver<OutboundFrame>,
    pub ephemeral_rx: mpsc::Receiver<OutboundFrame>,
    pub disconnect_rx: watch::Receiver<Option<DisconnectSignal>>,
    pub shutdown_rx: watch::Receiver<bool>,
    pub broadcast_rx: broadcast::Receiver<StoredEvent>,
}

struct EventHubInner {
    config: WsConfig,
    next_conn_id: AtomicU64,
    connections: Mutex<HashMap<u64, ConnectionEntry>>,
    tx: broadcast::Sender<StoredEvent>,
    shutdown_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct EventHub {
    inner: Arc<EventHubInner>,
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl EventHub {
    pub fn new() -> Self {
        Self::with_config(WsConfig::default())
    }

    pub fn with_config(config: WsConfig) -> Self {
        let (tx, _) = broadcast::channel(config.broadcast_capacity);
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(EventHubInner {
                config,
                next_conn_id: AtomicU64::new(1),
                connections: Mutex::new(HashMap::new()),
                tx,
                shutdown_tx,
            }),
        }
    }

    pub fn config(&self) -> WsConfig {
        self.inner.config
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StoredEvent> {
        self.inner.tx.subscribe()
    }

    pub fn publish(&self, event: StoredEvent) {
        if event.event_type == "session_revoked" {
            if let Ok(frame @ ServerFrame::SessionRevoked { session_id, .. }) =
                serde_json::from_value::<ServerFrame>(event.payload.clone())
            {
                let envelope = ServerEnvelope::new(Some(event.seq), frame);
                self.disconnect_session(session_id, Some(envelope));
            }
        }
        let _ = self.inner.tx.send(event);
    }

    pub fn register(
        &self,
        user_id: UserId,
        session_id: SessionId,
        device_id: DeviceId,
    ) -> RegisteredConnection {
        let id = self.inner.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let (durable_tx, durable_rx) = mpsc::channel(self.inner.config.durable_queue_capacity);
        let (ephemeral_tx, ephemeral_rx) =
            mpsc::channel(self.inner.config.ephemeral_queue_capacity);
        let (disconnect_tx, disconnect_rx) = watch::channel(None);
        let shutdown_rx = self.inner.shutdown_tx.subscribe();
        let broadcast_rx = self.inner.tx.subscribe();

        let mut guard = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(
            id,
            ConnectionEntry {
                user_id,
                session_id,
                device_id,
                durable_tx,
                ephemeral_tx,
                disconnect_tx,
            },
        );

        RegisteredConnection {
            id,
            durable_rx,
            ephemeral_rx,
            disconnect_rx,
            shutdown_rx,
            broadcast_rx,
        }
    }

    pub fn unregister(&self, conn_id: u64) {
        let mut guard = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&conn_id);
    }

    pub fn active_connection_count(&self) -> usize {
        self.inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn connected_user_ids(&self, exclude_user_id: UserId) -> Vec<UserId> {
        let guard = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::new();
        let mut users = Vec::new();
        for entry in guard.values() {
            if entry.user_id != exclude_user_id && seen.insert(entry.user_id) {
                users.push(entry.user_id);
            }
        }
        users
    }

    /// Sends a durable envelope to a single connection.
    /// If the connection's bounded durable queue is full, the connection is signaled to
    /// disconnect before being removed from the registry so `disconnect_rx` always holds the
    /// signal before `durable_tx`/`ephemeral_tx` close.
    pub fn try_send_durable(&self, conn_id: u64, envelope: ServerEnvelope) -> bool {
        let mut guard = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get(&conn_id) else {
            return false;
        };
        match entry.durable_tx.try_send(OutboundFrame::Durable(envelope)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                // Signal disconnect synchronously before dropping the ConnectionEntry so the
                // writer always observes the signal before durable_rx/ephemeral_rx yield None.
                let _ = entry.disconnect_tx.send(Some(DisconnectSignal {
                    reason: "slow_client",
                    final_frame: None,
                }));
                guard.remove(&conn_id);
                false
            }
            Err(TrySendError::Closed(_)) => {
                guard.remove(&conn_id);
                false
            }
        }
    }

    /// Sends an ephemeral frame (e.g. `TypingStarted`) to all connections belonging to the given
    /// users. Drops silently when a connection's ephemeral queue is full.
    pub fn send_ephemeral_to_users(&self, user_ids: &[UserId], frame: ServerFrame) {
        if user_ids.is_empty() {
            return;
        }
        let target_set: HashSet<UserId> = user_ids.iter().copied().collect();
        let envelope = ServerEnvelope::new(None, frame);

        let guard = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in guard.values() {
            if target_set.contains(&entry.user_id) {
                let _ = entry
                    .ephemeral_tx
                    .try_send(OutboundFrame::Ephemeral(envelope.clone()));
            }
        }
    }

    pub fn disconnect_session(&self, session_id: SessionId, final_frame: Option<ServerEnvelope>) {
        let mut guard = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let matching_ids: Vec<u64> = guard
            .iter()
            .filter(|(_, entry)| entry.session_id == session_id)
            .map(|(id, _)| *id)
            .collect();
        let signal = DisconnectSignal {
            reason: "session_revoked",
            final_frame,
        };
        for id in matching_ids {
            // Signal disconnect synchronously before removing the entry so durable_tx and
            // ephemeral_tx never close before disconnect_rx observes Some(signal).
            if let Some(entry) = guard.get(&id) {
                let _ = entry.disconnect_tx.send(Some(signal.clone()));
            }
            guard.remove(&id);
        }
    }

    pub fn device_ids_for_session(&self, session_id: SessionId) -> Vec<DeviceId> {
        let guard = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .filter(|entry| entry.session_id == session_id)
            .map(|entry| entry.device_id)
            .collect()
    }

    pub fn shutdown(&self) {
        let _ = self.inner.shutdown_tx.send(true);
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.inner.shutdown_tx.borrow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grid_proto::ChannelId;

    #[test]
    fn ephemerals_drop_before_affecting_durable_queue() {
        let hub = EventHub::with_config(WsConfig {
            durable_queue_capacity: 2,
            ephemeral_queue_capacity: 2,
            ..WsConfig::default()
        });
        let uid = UserId::new();
        let mut conn = hub.register(uid, SessionId::new(), DeviceId::new());
        let ch = ChannelId::new();

        for _ in 0..5 {
            hub.send_ephemeral_to_users(
                &[uid],
                ServerFrame::TypingStarted {
                    channel_id: ch,
                    thread_root_id: None,
                    user_id: UserId::new(),
                },
            );
        }

        assert_eq!(hub.active_connection_count(), 1);
        assert!(conn.disconnect_rx.borrow().is_none());

        assert!(hub.try_send_durable(conn.id, ServerEnvelope::new(Some(1), ServerFrame::Pong { ts: Some(1) })));
        assert!(hub.try_send_durable(conn.id, ServerEnvelope::new(Some(2), ServerFrame::Pong { ts: Some(2) })));
        assert!(conn.ephemeral_rx.try_recv().is_ok());
        assert!(conn.ephemeral_rx.try_recv().is_ok());
        assert!(conn.ephemeral_rx.try_recv().is_err());
    }

    #[test]
    fn durable_overflow_evicts_and_disconnects_slow_client() {
        let hub = EventHub::with_config(WsConfig {
            durable_queue_capacity: 2,
            ephemeral_queue_capacity: 2,
            ..WsConfig::default()
        });
        let conn = hub.register(UserId::new(), SessionId::new(), DeviceId::new());

        assert!(hub.try_send_durable(conn.id, ServerEnvelope::new(Some(1), ServerFrame::Pong { ts: Some(1) })));
        assert!(hub.try_send_durable(conn.id, ServerEnvelope::new(Some(2), ServerFrame::Pong { ts: Some(2) })));
        assert!(!hub.try_send_durable(conn.id, ServerEnvelope::new(Some(3), ServerFrame::Pong { ts: Some(3) })));

        assert_eq!(hub.active_connection_count(), 0);
        let sig = conn
            .disconnect_rx
            .borrow()
            .clone()
            .expect("slow client should receive disconnect signal");
        assert_eq!(sig.reason, "slow_client");
        assert!(sig.final_frame.is_none());
    }

    #[test]
    fn session_revocation_disconnects_only_target_session() {
        let hub = EventHub::new();
        let uid = UserId::new();
        let sid_a = SessionId::new();
        let sid_b = SessionId::new();
        let dev_a = DeviceId::new();
        let dev_b = DeviceId::new();

        let conn_a = hub.register(uid, sid_a, dev_a);
        let conn_b = hub.register(uid, sid_b, dev_b);
        assert_eq!(hub.device_ids_for_session(sid_a), vec![dev_a]);

        let frame = ServerFrame::SessionRevoked {
            session_id: sid_a,
            reason: "user_revoked".to_string(),
        };
        let payload = serde_json::to_value(&frame).unwrap();
        hub.publish(StoredEvent {
            seq: 42,
            channel_id: None,
            scope: "user".to_string(),
            scope_id: Some(uid.as_uuid()),
            event_type: "session_revoked".to_string(),
            payload,
        });

        assert_eq!(hub.active_connection_count(), 1);
        let sig_a = conn_a
            .disconnect_rx
            .borrow()
            .clone()
            .expect("target session must disconnect");
        assert_eq!(sig_a.reason, "session_revoked");
        assert!(matches!(
            sig_a.final_frame,
            Some(ServerEnvelope {
                seq: Some(42),
                event: ServerFrame::SessionRevoked { session_id, .. },
                ..
            }) if session_id == sid_a
        ));
        assert!(conn_b.disconnect_rx.borrow().is_none());

        hub.shutdown();
        assert!(hub.is_shutting_down());
        assert!(*conn_b.shutdown_rx.borrow());
    }

    #[tokio::test]
    async fn disconnect_signal_is_visible_before_channels_close() {
        for _ in 0..50 {
            let hub = EventHub::with_config(WsConfig {
                durable_queue_capacity: 1,
                ephemeral_queue_capacity: 1,
                ..WsConfig::default()
            });
            let sid = SessionId::new();
            let mut conn = hub.register(UserId::new(), sid, DeviceId::new());
            let hub_clone = hub.clone();

            let revoker = tokio::spawn(async move {
                tokio::task::yield_now().await;
                hub_clone.disconnect_session(
                    sid,
                    Some(ServerEnvelope::new(
                        Some(7),
                        ServerFrame::SessionRevoked {
                            session_id: sid,
                            reason: "user_revoked".to_string(),
                        },
                    )),
                );
            });

            // Wait for either queue to observe closure; disconnect_rx must already hold Some.
            tokio::select! {
                res = conn.durable_rx.recv() => {
                    assert!(res.is_none());
                }
                res = conn.ephemeral_rx.recv() => {
                    assert!(res.is_none());
                }
            }
            let sig = conn
                .disconnect_rx
                .borrow()
                .clone()
                .expect("disconnect signal must be set before queues close");
            assert_eq!(sig.reason, "session_revoked");
            assert!(sig.final_frame.is_some());
            revoker.await.unwrap();
        }

        // Same invariant on durable overflow eviction.
        let hub = EventHub::with_config(WsConfig {
            durable_queue_capacity: 1,
            ephemeral_queue_capacity: 1,
            ..WsConfig::default()
        });
        let mut conn = hub.register(UserId::new(), SessionId::new(), DeviceId::new());
        assert!(hub.try_send_durable(conn.id, ServerEnvelope::new(Some(1), ServerFrame::Pong { ts: Some(1) })));
        assert!(!hub.try_send_durable(conn.id, ServerEnvelope::new(Some(2), ServerFrame::Pong { ts: Some(2) })));
        assert!(conn.ephemeral_rx.recv().await.is_none());
        let sig = conn
            .disconnect_rx
            .borrow()
            .clone()
            .expect("slow_client signal must be set before ephemeral_rx closes");
        assert_eq!(sig.reason, "slow_client");
    }
}
