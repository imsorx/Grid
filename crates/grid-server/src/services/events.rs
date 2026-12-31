use crate::error::ServerError;
use grid_proto::ChannelId;
use sqlx::{Executor, Postgres};
use tokio::sync::broadcast;
use uuid::Uuid;

const DEFAULT_HUB_CAPACITY: usize = 256;

#[derive(Debug, Clone)]
pub struct StoredEvent {
    pub seq: i64,
    pub channel_id: Option<ChannelId>,
    pub scope: String,
    pub scope_id: Option<Uuid>,
    pub event_type: String,
    pub payload: serde_json::Value,
}

#[derive(Clone)]
pub struct EventHub {
    tx: broadcast::Sender<StoredEvent>,
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl EventHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(DEFAULT_HUB_CAPACITY);
        Self { tx }
    }

    pub fn publish(&self, event: StoredEvent) {
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StoredEvent> {
        self.tx.subscribe()
    }
}

pub async fn append_event<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    channel_id: Option<ChannelId>,
    scope: &str,
    scope_id: Option<Uuid>,
    event_type: &str,
    payload: serde_json::Value,
) -> Result<i64, ServerError> {
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO event_log (channel_id, scope, scope_id, event_type, payload) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING seq",
    )
    .bind(channel_id.map(|id| id.as_uuid()))
    .bind(scope)
    .bind(scope_id)
    .bind(event_type)
    .bind(payload)
    .fetch_one(executor)
    .await?;
    Ok(seq)
}
