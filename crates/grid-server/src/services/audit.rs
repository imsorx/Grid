use crate::error::ServerError;
use grid_proto::{DeviceId, UserId};
use sqlx::{Executor, Postgres};
use uuid::Uuid;

#[allow(clippy::too_many_arguments)]
pub async fn record_audit<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    actor_id: Option<UserId>,
    action: &str,
    target_type: &str,
    target_id: Option<String>,
    metadata: serde_json::Value,
    ip_addr: Option<String>,
    device_id: Option<DeviceId>,
) -> Result<(), ServerError> {
    sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, target_id, metadata, ip_addr, device_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(Uuid::now_v7())
    .bind(actor_id.map(|id| id.as_uuid()))
    .bind(action)
    .bind(target_type)
    .bind(target_id)
    .bind(metadata)
    .bind(ip_addr)
    .bind(device_id.map(|id| id.as_uuid()))
    .execute(executor)
    .await?;
    Ok(())
}
