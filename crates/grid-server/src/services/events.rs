use crate::error::ServerError;
use grid_proto::ChannelId;
use sqlx::{Executor, PgPool, Postgres, Row};
use uuid::Uuid;

pub use crate::ws::hub::{EventHub, OutboundFrame, WsConfig};

#[derive(Debug, Clone)]
pub struct StoredEvent {
    pub seq: i64,
    pub channel_id: Option<ChannelId>,
    pub scope: String,
    pub scope_id: Option<Uuid>,
    pub event_type: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventLogBounds {
    pub min_seq: Option<i64>,
    pub max_seq: Option<i64>,
}

impl EventLogBounds {
    pub fn current_seq(&self) -> i64 {
        self.max_seq.unwrap_or(0)
    }

    /// Returns true if `last_seq` cannot be replayed contiguously from `event_log`.
    pub fn needs_resync(&self, last_seq: i64) -> bool {
        let current_seq = self.current_seq();
        if last_seq < 0 || last_seq > current_seq {
            return true;
        }
        if let Some(min_seq) = self.min_seq {
            if last_seq < min_seq.saturating_sub(1) {
                return true;
            }
        }
        false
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

pub async fn event_log_bounds(pool: &PgPool) -> Result<EventLogBounds, ServerError> {
    let row = sqlx::query("SELECT MIN(seq) AS min_seq, MAX(seq) AS max_seq FROM event_log")
        .fetch_one(pool)
        .await?;
    Ok(EventLogBounds {
        min_seq: row.get("min_seq"),
        max_seq: row.get("max_seq"),
    })
}

pub const REPLAY_BATCH_SIZE: i64 = 256;

pub async fn load_events_since(
    pool: &PgPool,
    after_seq: i64,
    up_to_seq: i64,
    limit: i64,
) -> Result<Vec<StoredEvent>, ServerError> {
    let rows = sqlx::query(
        "SELECT seq, channel_id, scope, scope_id, event_type, payload \
         FROM event_log \
         WHERE seq > $1 AND seq <= $2 \
         ORDER BY seq ASC \
         LIMIT $3",
    )
    .bind(after_seq)
    .bind(up_to_seq)
    .bind(limit)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| StoredEvent {
            seq: row.get("seq"),
            channel_id: row
                .get::<Option<Uuid>, _>("channel_id")
                .map(ChannelId::from_uuid),
            scope: row.get("scope"),
            scope_id: row.get("scope_id"),
            event_type: row.get("event_type"),
            payload: row.get("payload"),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_log_bounds_resync_logic() {
        let empty = EventLogBounds {
            min_seq: None,
            max_seq: None,
        };
        assert_eq!(empty.current_seq(), 0);
        assert!(!empty.needs_resync(0));
        assert!(empty.needs_resync(1));
        assert!(empty.needs_resync(-1));

        let unpruned = EventLogBounds {
            min_seq: Some(1),
            max_seq: Some(10),
        };
        assert!(!unpruned.needs_resync(0));
        assert!(!unpruned.needs_resync(5));
        assert!(!unpruned.needs_resync(10));
        assert!(unpruned.needs_resync(11));

        let pruned = EventLogBounds {
            min_seq: Some(50),
            max_seq: Some(100),
        };
        assert!(pruned.needs_resync(0));
        assert!(pruned.needs_resync(48));
        assert!(!pruned.needs_resync(49));
        assert!(!pruned.needs_resync(50));
        assert!(!pruned.needs_resync(100));
        assert!(pruned.needs_resync(101));
    }
}
