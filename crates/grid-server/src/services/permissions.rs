use crate::error::ServerError;
use grid_proto::{resolve_permissions, ChannelId, Permission, PermissionOverride, UserId};
use sqlx::{Executor, PgConnection, PgPool, Postgres, Row};
use uuid::Uuid;

/// Advisory transaction lock key guarding all operations that may reduce the active Admin count.
/// Distinct from `bootstrap::BOOTSTRAP_ADVISORY_LOCK_KEY` (`7_123_456_789`).
pub const ADMIN_GUARD_LOCK_KEY: i64 = 7_123_456_790;

/// Acquires the workspace-wide admin-guard advisory transaction lock.
/// Call this before locking `users` rows to maintain a consistent lock order and avoid deadlocks.
pub async fn lock_admin_guard(conn: &mut PgConnection) -> Result<(), ServerError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADMIN_GUARD_LOCK_KEY)
        .execute(conn)
        .await?;
    Ok(())
}

/// Counts users who currently hold the `Admin` role and have `account_state = 'active'`.
pub async fn count_active_admins<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
) -> Result<i64, ServerError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT u.id) \
         FROM users u \
         JOIN role_assignments ra ON ra.user_id = u.id \
         JOIN roles r ON r.id = ra.role_id \
         WHERE r.name = 'Admin' AND u.account_state = 'active'",
    )
    .fetch_one(executor)
    .await?;
    Ok(count)
}

/// Acquires the admin-guard advisory transaction lock and returns the current active Admin count.
pub async fn count_active_admins_for_update(conn: &mut PgConnection) -> Result<i64, ServerError> {
    lock_admin_guard(conn).await?;
    count_active_admins(&mut *conn).await
}

/// Returns true if the given user is assigned the `Admin` role.
pub async fn is_admin<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    user_id: UserId,
) -> Result<bool, ServerError> {
    let assigned: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
             SELECT 1 \
             FROM role_assignments ra \
             JOIN roles r ON r.id = ra.role_id \
             WHERE ra.user_id = $1 AND r.name = 'Admin' \
         )",
    )
    .bind(user_id.as_uuid())
    .fetch_one(executor)
    .await?;
    Ok(assigned)
}

/// Computes a user's workspace-level permission bitmask and Admin membership in a single query.
/// Users holding the `Admin` role always receive `Permission::all()`.
pub async fn workspace_permissions_and_admin<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    user_id: UserId,
) -> Result<(Permission, bool), ServerError> {
    let row = sqlx::query(
        "SELECT \
             COALESCE(BOOL_OR(r.name = 'Admin'), FALSE) AS is_admin, \
             COALESCE(BIT_OR(r.permissions), 0::bigint) AS permissions \
         FROM role_assignments ra \
         JOIN roles r ON r.id = ra.role_id \
         WHERE ra.user_id = $1",
    )
    .bind(user_id.as_uuid())
    .fetch_one(executor)
    .await?;

    let admin: bool = row.get("is_admin");
    if admin {
        return Ok((Permission::all(), true));
    }
    let bits: i64 = row.get("permissions");
    Ok((Permission::from_bits_truncate(bits as u64), false))
}

/// Computes a user's workspace-level permission bitmask across all assigned roles.
/// Users holding the `Admin` role always receive `Permission::all()`.
pub async fn workspace_permissions<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    user_id: UserId,
) -> Result<Permission, ServerError> {
    Ok(workspace_permissions_and_admin(executor, user_id).await?.0)
}

/// Checks whether the user holds all bits in `perm` at workspace level.
pub async fn has_workspace_perm<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    user_id: UserId,
    perm: Permission,
) -> Result<bool, ServerError> {
    Ok(workspace_permissions(executor, user_id).await?.contains(perm))
}

/// Returns `ServerError::Forbidden` unless the user holds `perm` at workspace level.
pub async fn require_workspace_perm<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    user_id: UserId,
    perm: Permission,
) -> Result<(), ServerError> {
    if has_workspace_perm(executor, user_id, perm).await? {
        Ok(())
    } else {
        Err(ServerError::Forbidden("insufficient permissions".to_string()))
    }
}

/// Computes a user's effective permissions in a channel by combining base roles,
/// `channel_role_overrides`, and `channel_member_overrides` via `grid_proto::resolve_permissions`.
pub async fn effective_channel_perms(
    pool: &PgPool,
    user_id: UserId,
    channel_id: ChannelId,
) -> Result<Permission, ServerError> {
    let mut conn = pool.acquire().await?;
    effective_channel_perms_conn(&mut conn, user_id, channel_id).await
}

/// Transactional/connection variant of [`effective_channel_perms`].
pub async fn effective_channel_perms_conn(
    conn: &mut PgConnection,
    user_id: UserId,
    channel_id: ChannelId,
) -> Result<Permission, ServerError> {
    let role_rows = sqlx::query(
        "SELECT r.id, r.name, r.permissions \
         FROM role_assignments ra \
         JOIN roles r ON r.id = ra.role_id \
         WHERE ra.user_id = $1",
    )
    .bind(user_id.as_uuid())
    .fetch_all(&mut *conn)
    .await?;

    let mut role_ids: Vec<Uuid> = Vec::with_capacity(role_rows.len());
    let mut base_roles: Vec<Permission> = Vec::with_capacity(role_rows.len());
    for row in role_rows {
        let name: String = row.get("name");
        if name == "Admin" {
            return Ok(resolve_permissions(true, &[], &[], None));
        }
        let id: Uuid = row.get("id");
        let bits: i64 = row.get("permissions");
        role_ids.push(id);
        base_roles.push(Permission::from_bits_truncate(bits as u64));
    }

    let role_overrides = if role_ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query(
            "SELECT allow, deny \
             FROM channel_role_overrides \
             WHERE channel_id = $1 AND role_id = ANY($2)",
        )
        .bind(channel_id.as_uuid())
        .bind(&role_ids)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|row| PermissionOverride {
            allow: Permission::from_bits_truncate(row.get::<i64, _>("allow") as u64),
            deny: Permission::from_bits_truncate(row.get::<i64, _>("deny") as u64),
        })
        .collect()
    };

    let member_override = sqlx::query(
        "SELECT allow, deny \
         FROM channel_member_overrides \
         WHERE channel_id = $1 AND user_id = $2",
    )
    .bind(channel_id.as_uuid())
    .bind(user_id.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    .map(|row| PermissionOverride {
        allow: Permission::from_bits_truncate(row.get::<i64, _>("allow") as u64),
        deny: Permission::from_bits_truncate(row.get::<i64, _>("deny") as u64),
    });

    Ok(resolve_permissions(
        false,
        &base_roles,
        &role_overrides,
        member_override,
    ))
}

/// Checks whether the user holds all bits in `perm` within the given channel.
pub async fn has_channel_perm(
    pool: &PgPool,
    user_id: UserId,
    channel_id: ChannelId,
    perm: Permission,
) -> Result<bool, ServerError> {
    Ok(effective_channel_perms(pool, user_id, channel_id)
        .await?
        .contains(perm))
}
