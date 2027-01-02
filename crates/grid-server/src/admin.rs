use crate::auth::crypto::hash_password;
use crate::bootstrap::BootstrapError;
use crate::error::ServerError;
use grid_proto::validate_password;
use rand::rngs::OsRng;
use rand::RngCore;
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// Maximum allowed invite expiration window in hours (10 years).
pub const MAX_INVITE_HOURS: u32 = 24 * 365 * 10;

/// Resets a user's password, revokes all of their active sessions, and writes an audit entry.
/// Returns the number of active sessions revoked.
pub async fn reset_password(
    pool: &PgPool,
    username: &str,
    new_password: String,
) -> Result<u64, ServerError> {
    validate_password(&new_password).map_err(|err| ServerError::Validation(err.to_string()))?;
    let password_hash = hash_password(new_password).await?;

    let mut tx = pool.begin().await?;
    let user_id: Uuid = sqlx::query_scalar(
        "UPDATE users \
         SET password_hash = $1, updated_at = now() \
         WHERE username = $2::citext \
         RETURNING id",
    )
    .bind(&password_hash)
    .bind(username)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound(format!("user '{username}' not found")))?;

    let revoked = sqlx::query(
        "UPDATE sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, target_id, metadata) \
         VALUES ($1, NULL, 'admin.cli.reset_password', 'user', $2, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(user_id.to_string())
    .bind(serde_json::json!({ "revoked_sessions": revoked }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(revoked)
}

/// Creates an invite code attributed to the earliest active Admin user and writes an audit entry.
/// Returns the generated hex invite code.
pub async fn create_invite(
    pool: &PgPool,
    role_name: Option<&str>,
    max_uses: Option<i32>,
    expires_hours: Option<u32>,
) -> Result<String, ServerError> {
    if let Some(n) = max_uses {
        if n <= 0 {
            return Err(ServerError::Validation(
                "max-uses must be greater than 0".to_string(),
            ));
        }
    }
    let expires_at = match expires_hours {
        Some(0) => {
            return Err(ServerError::Validation(
                "expires-hours must be greater than 0".to_string(),
            ));
        }
        Some(h) if h > MAX_INVITE_HOURS => {
            return Err(ServerError::Validation(format!(
                "expires-hours must be at most {MAX_INVITE_HOURS}"
            )));
        }
        Some(h) => Some(
            OffsetDateTime::now_utc()
                .checked_add(Duration::hours(i64::from(h)))
                .ok_or_else(|| {
                    ServerError::Validation("expires-hours overflows timestamp range".to_string())
                })?,
        ),
        None => None,
    };

    let mut tx = pool.begin().await?;
    let admin_id: Uuid = sqlx::query_scalar(
        "SELECT u.id \
         FROM users u \
         JOIN role_assignments ra ON ra.user_id = u.id \
         JOIN roles r ON r.id = ra.role_id \
         WHERE r.name = 'Admin' AND u.account_state = 'active' \
         ORDER BY u.created_at ASC, u.id ASC \
         LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(BootstrapError::NoAdminConfigured)?;

    let role_id = match role_name {
        Some(name) => {
            let id: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE name = $1")
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| ServerError::NotFound(format!("role '{name}' not found")))?;
            Some(id)
        }
        None => None,
    };

    let mut code_bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut code_bytes);
    let code = hex::encode(code_bytes);
    let invite_id = Uuid::now_v7();

    sqlx::query(
        "INSERT INTO invites (id, code, created_by, role_id, max_uses, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(invite_id)
    .bind(&code)
    .bind(admin_id)
    .bind(role_id)
    .bind(max_uses)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, target_id, metadata) \
         VALUES ($1, NULL, 'admin.cli.create_invite', 'invite', $2, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(invite_id.to_string())
    .bind(serde_json::json!({
        "role": role_name,
        "max_uses": max_uses,
        "expires_hours": expires_hours,
    }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(code)
}

/// Revokes all active sessions for a user and writes an audit entry.
/// Returns the number of active sessions revoked.
pub async fn revoke_sessions(pool: &PgPool, username: &str) -> Result<u64, ServerError> {
    let mut tx = pool.begin().await?;
    let user_id: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE username = $1::citext")
        .bind(username)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::NotFound(format!("user '{username}' not found")))?;

    let revoked = sqlx::query(
        "UPDATE sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, target_id, metadata) \
         VALUES ($1, NULL, 'admin.cli.revoke_sessions', 'user', $2, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(user_id.to_string())
    .bind(serde_json::json!({ "revoked_sessions": revoked }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(revoked)
}
