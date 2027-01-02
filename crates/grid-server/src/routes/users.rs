use crate::auth::middleware::{AuthUser, ClientIp};
use crate::error::ServerError;
use crate::routes::auth::{
    append_session_revoked_event, load_user_profile, parse_account_state, parse_status_mode,
};
use crate::services::audit::record_audit;
use crate::services::events::StoredEvent;
use crate::services::permissions::{
    count_active_admins, has_workspace_perm, is_admin, lock_admin_guard, require_workspace_perm,
    workspace_permissions,
};
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::Json;
use grid_proto::{
    AccountState, AttachmentId, ModerationActionDto, ModerationActionKind, ModerationRequest, Page,
    PageQuery, Permission, RoleId, UpdateUserRolesRequest, UserId, UserProfile, UserSummary,
};
use sqlx::{PgConnection, Row};
use std::collections::HashSet;
use time::OffsetDateTime;
use uuid::Uuid;

const DEFAULT_USERS_PAGE_LIMIT: u32 = 50;
const MAX_USERS_PAGE_LIMIT: u32 = 200;
const MAX_MODERATION_REASON_CHARS: usize = 512;

fn parse_optional_moderation_req(body: &Bytes) -> Result<ModerationRequest, ServerError> {
    if body.is_empty() {
        Ok(ModerationRequest::default())
    } else {
        serde_json::from_slice(body)
            .map_err(|err| ServerError::Validation(format!("invalid moderation payload: {err}")))
    }
}

fn parse_required_json<T: serde::de::DeserializeOwned>(
    body: &Bytes,
    label: &str,
) -> Result<T, ServerError> {
    serde_json::from_slice(body)
        .map_err(|err| ServerError::Validation(format!("invalid {label} payload: {err}")))
}

fn normalize_reason(reason: Option<String>) -> Result<Option<String>, ServerError> {
    match reason {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else if trimmed.chars().count() > MAX_MODERATION_REASON_CHARS {
                Err(ServerError::Validation(format!(
                    "reason must be at most {MAX_MODERATION_REASON_CHARS} characters"
                )))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

fn row_to_user_summary(row: &sqlx::postgres::PgRow) -> Result<UserSummary, ServerError> {
    Ok(UserSummary {
        id: UserId::from_uuid(row.get("id")),
        username: row.get("username"),
        display_name: row.get("display_name"),
        avatar_attachment_id: row
            .get::<Option<Uuid>, _>("avatar_attachment_id")
            .map(AttachmentId::from_uuid),
        status_mode: parse_status_mode(&row.get::<String, _>("status_mode"))?,
        custom_status: row.get("custom_status"),
        account_state: parse_account_state(&row.get::<String, _>("account_state"))?,
    })
}

async fn insert_moderation_action(
    conn: &mut PgConnection,
    action: ModerationActionKind,
    action_sql: &str,
    target_user_id: UserId,
    actor_id: UserId,
    reason: Option<String>,
    expires_at: Option<OffsetDateTime>,
) -> Result<ModerationActionDto, ServerError> {
    let id = Uuid::now_v7();
    let created_at: OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO moderation_actions (id, action, target_user_id, actor_id, reason, expires_at) \
         VALUES ($1, $2::moderation_action_kind, $3, $4, $5, $6) \
         RETURNING created_at",
    )
    .bind(id)
    .bind(action_sql)
    .bind(target_user_id.as_uuid())
    .bind(actor_id.as_uuid())
    .bind(&reason)
    .bind(expires_at)
    .fetch_one(&mut *conn)
    .await?;

    Ok(ModerationActionDto {
        id,
        action,
        target_user_id,
        actor_id,
        reason,
        expires_at,
        created_at,
    })
}

async fn revoke_all_user_sessions(
    conn: &mut PgConnection,
    user_uuid: Uuid,
    reason: &str,
) -> Result<Vec<StoredEvent>, ServerError> {
    let revoked_ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE sessions \
         SET revoked_at = now() \
         WHERE user_id = $1 AND revoked_at IS NULL \
         RETURNING id",
    )
    .bind(user_uuid)
    .fetch_all(&mut *conn)
    .await?;

    let mut events = Vec::with_capacity(revoked_ids.len());
    for sid in revoked_ids {
        events.push(append_session_revoked_event(conn, user_uuid, sid, reason).await?);
    }
    Ok(events)
}

async fn lock_target_account_state(
    conn: &mut PgConnection,
    target_uuid: Uuid,
) -> Result<AccountState, ServerError> {
    let raw: String = sqlx::query_scalar(
        "SELECT account_state::text \
         FROM users \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(target_uuid)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    parse_account_state(&raw)
}

pub async fn list_users(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<PageQuery>,
) -> Result<Json<Page<UserSummary>>, ServerError> {
    if query.before.is_some() && query.after.is_some() {
        return Err(ServerError::Validation(
            "cannot specify both before and after cursors".to_string(),
        ));
    }

    let limit = query.effective_limit(DEFAULT_USERS_PAGE_LIMIT, MAX_USERS_PAGE_LIMIT) as usize;
    let fetch_limit = (limit + 1) as i64;

    let caller_perms = workspace_permissions(&state.pool, auth.user_id).await?;
    let include_all = caller_perms.intersects(
        Permission::MANAGE_WORKSPACE
            | Permission::MANAGE_ROLES
            | Permission::APPROVE_MEMBERS
            | Permission::KICK_MEMBERS
            | Permission::BAN_MEMBERS
            | Permission::VIEW_AUDIT_LOG,
    );

    let rows = if let Some(before) = query.before {
        sqlx::query(
            "SELECT id, username::text AS username, display_name, avatar_attachment_id, \
                    status_mode::text AS status_mode, custom_status, account_state::text AS account_state \
             FROM users \
             WHERE ($1 OR account_state = 'active') \
               AND id < $2 \
             ORDER BY id DESC \
             LIMIT $3",
        )
        .bind(include_all)
        .bind(before)
        .bind(fetch_limit)
        .fetch_all(&state.pool)
        .await?
    } else {
        sqlx::query(
            "SELECT id, username::text AS username, display_name, avatar_attachment_id, \
                    status_mode::text AS status_mode, custom_status, account_state::text AS account_state \
             FROM users \
             WHERE ($1 OR account_state = 'active') \
               AND ($2::uuid IS NULL OR id > $2) \
             ORDER BY id ASC \
             LIMIT $3",
        )
        .bind(include_all)
        .bind(query.after)
        .bind(fetch_limit)
        .fetch_all(&state.pool)
        .await?
    };

    let has_more = rows.len() > limit;
    let mut items = Vec::with_capacity(rows.len().min(limit));
    for row in rows.into_iter().take(limit) {
        items.push(row_to_user_summary(&row)?);
    }
    let next_cursor = if has_more {
        items.last().map(|u| u.id.as_uuid())
    } else {
        None
    };

    Ok(Json(Page {
        items,
        has_more,
        next_cursor,
    }))
}

pub async fn get_user(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(target_id): Path<UserId>,
) -> Result<Json<UserProfile>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let mut profile = load_user_profile(&mut conn, target_id.as_uuid()).await?;
    if auth.user_id != target_id
        && !has_workspace_perm(&mut *conn, auth.user_id, Permission::MANAGE_WORKSPACE).await?
    {
        profile.email = None;
    }
    Ok(Json(profile))
}

pub async fn update_user_roles(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(target_id): Path<UserId>,
    body: Bytes,
) -> Result<Json<UserProfile>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_ROLES).await?;
    let req: UpdateUserRolesRequest = parse_required_json(&body, "update user roles")?;

    let mut seen = HashSet::new();
    let mut role_uuids: Vec<Uuid> = Vec::with_capacity(req.role_ids.len());
    for rid in req.role_ids {
        let raw = rid.as_uuid();
        if seen.insert(raw) {
            role_uuids.push(raw);
        }
    }

    let target_uuid = target_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    // Acquire advisory lock before any users row lock to prevent deadlocks.
    lock_admin_guard(&mut tx).await?;
    let caller_perms = workspace_permissions(&mut *tx, auth.user_id).await?;
    if !caller_perms.contains(Permission::MANAGE_ROLES) {
        return Err(ServerError::Forbidden("insufficient permissions".to_string()));
    }

    let target_state = lock_target_account_state(&mut tx, target_uuid).await?;
    let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;
    let target_is_admin = is_admin(&mut *tx, target_id).await?;
    if target_is_admin && !caller_is_admin {
        return Err(ServerError::Forbidden(
            "only an Admin may modify roles of an Admin user".to_string(),
        ));
    }

    let previous_role_rows = sqlx::query(
        "SELECT r.id, r.name, r.permissions \
         FROM role_assignments ra \
         JOIN roles r ON r.id = ra.role_id \
         WHERE ra.user_id = $1",
    )
    .bind(target_uuid)
    .fetch_all(&mut *tx)
    .await?;

    if !caller_is_admin {
        for row in &previous_role_rows {
            let name: String = row.get("name");
            let perms = Permission::from_bits_truncate(row.get::<i64, _>("permissions") as u64);
            if name == "Admin" || !caller_perms.contains(perms) {
                return Err(ServerError::Forbidden(
                    "cannot modify roles of a user holding permissions exceeding your own"
                        .to_string(),
                ));
            }
        }
    }

    let admin_role_id: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE name = 'Admin'")
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::Internal("Admin role is missing".to_string()))?;

    if !role_uuids.is_empty() {
        let found_roles = sqlx::query(
            "SELECT id, name, permissions FROM roles WHERE id = ANY($1)",
        )
        .bind(&role_uuids)
        .fetch_all(&mut *tx)
        .await?;

        if found_roles.len() != role_uuids.len() {
            return Err(ServerError::NotFound(
                "one or more roles not found".to_string(),
            ));
        }

        if !caller_is_admin {
            for row in found_roles {
                let name: String = row.get("name");
                let perms = Permission::from_bits_truncate(row.get::<i64, _>("permissions") as u64);
                if name == "Admin" || !caller_perms.contains(perms) {
                    return Err(ServerError::Forbidden(
                        "cannot assign a role with permissions exceeding your own".to_string(),
                    ));
                }
            }
        }
    }

    let keeps_admin = role_uuids.contains(&admin_role_id);
    if target_is_admin
        && target_state == AccountState::Active
        && !keeps_admin
        && count_active_admins(&mut *tx).await? <= 1
    {
        return Err(ServerError::LastAdminProtected(
            "cannot remove Admin role from the last active Admin".to_string(),
        ));
    }

    let previous_role_ids: Vec<Uuid> = previous_role_rows
        .into_iter()
        .map(|row| row.get("id"))
        .collect();

    sqlx::query("DELETE FROM role_assignments WHERE user_id = $1")
        .bind(target_uuid)
        .execute(&mut *tx)
        .await?;

    for role_uuid in &role_uuids {
        sqlx::query("INSERT INTO role_assignments (user_id, role_id) VALUES ($1, $2)")
            .bind(target_uuid)
            .bind(role_uuid)
            .execute(&mut *tx)
            .await?;
    }

    let previous_ids_str: Vec<String> = previous_role_ids.iter().map(Uuid::to_string).collect();
    let new_ids_str: Vec<String> = role_uuids
        .iter()
        .copied()
        .map(RoleId::from_uuid)
        .map(|id| id.to_string())
        .collect();

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "user.roles_updated",
        "user",
        Some(target_uuid.to_string()),
        serde_json::json!({
            "previous_role_ids": previous_ids_str,
            "new_role_ids": new_ids_str,
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    let profile = load_user_profile(&mut tx, target_uuid).await?;
    tx.commit().await?;
    Ok(Json(profile))
}

pub async fn kick_user(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(target_id): Path<UserId>,
    body: Bytes,
) -> Result<Json<ModerationActionDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::KICK_MEMBERS).await?;
    let req = parse_optional_moderation_req(&body)?;
    let reason = normalize_reason(req.reason)?;

    let target_uuid = target_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::KICK_MEMBERS).await?;

    let target_state = lock_target_account_state(&mut tx, target_uuid).await?;
    let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;
    let target_is_admin = is_admin(&mut *tx, target_id).await?;
    if target_is_admin && !caller_is_admin {
        return Err(ServerError::Forbidden(
            "only an Admin may kick an Admin user".to_string(),
        ));
    }
    if target_is_admin
        && target_state == AccountState::Active
        && count_active_admins(&mut *tx).await? <= 1
    {
        return Err(ServerError::LastAdminProtected(
            "cannot kick the last active Admin".to_string(),
        ));
    }

    let events = revoke_all_user_sessions(&mut tx, target_uuid, "kicked").await?;
    let dto = insert_moderation_action(
        &mut tx,
        ModerationActionKind::Kick,
        "kick",
        target_id,
        auth.user_id,
        reason.clone(),
        None,
    )
    .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "moderation.kick",
        "user",
        Some(target_uuid.to_string()),
        serde_json::json!({
            "reason": reason,
            "revoked_sessions": events.len(),
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    for ev in events {
        state.event_hub.publish(ev);
    }
    Ok(Json(dto))
}

pub async fn ban_user(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(target_id): Path<UserId>,
    body: Bytes,
) -> Result<Json<ModerationActionDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::BAN_MEMBERS).await?;
    let req = parse_optional_moderation_req(&body)?;
    let reason = normalize_reason(req.reason)?;
    if let Some(expires_at) = req.expires_at {
        if expires_at <= OffsetDateTime::now_utc() {
            return Err(ServerError::Validation(
                "ban expires_at must be in the future".to_string(),
            ));
        }
    }

    let target_uuid = target_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::BAN_MEMBERS).await?;

    let target_state = lock_target_account_state(&mut tx, target_uuid).await?;
    let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;
    let target_is_admin = is_admin(&mut *tx, target_id).await?;
    if target_is_admin && !caller_is_admin {
        return Err(ServerError::Forbidden(
            "only an Admin may ban an Admin user".to_string(),
        ));
    }
    if target_is_admin
        && target_state == AccountState::Active
        && count_active_admins(&mut *tx).await? <= 1
    {
        return Err(ServerError::LastAdminProtected(
            "cannot ban the last active Admin".to_string(),
        ));
    }

    sqlx::query("UPDATE users SET account_state = 'banned', updated_at = now() WHERE id = $1")
        .bind(target_uuid)
        .execute(&mut *tx)
        .await?;

    let events = revoke_all_user_sessions(&mut tx, target_uuid, "banned").await?;
    let dto = insert_moderation_action(
        &mut tx,
        ModerationActionKind::Ban,
        "ban",
        target_id,
        auth.user_id,
        reason.clone(),
        req.expires_at,
    )
    .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "moderation.ban",
        "user",
        Some(target_uuid.to_string()),
        serde_json::json!({
            "reason": reason,
            "expires_at": req.expires_at.map(|t| t.to_string()),
            "revoked_sessions": events.len(),
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    for ev in events {
        state.event_hub.publish(ev);
    }
    Ok(Json(dto))
}

pub async fn unban_user(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(target_id): Path<UserId>,
) -> Result<Json<ModerationActionDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::BAN_MEMBERS).await?;

    let target_uuid = target_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::BAN_MEMBERS).await?;
    let target_state = lock_target_account_state(&mut tx, target_uuid).await?;
    if target_state != AccountState::Banned {
        return Err(ServerError::Conflict("user is not banned".to_string()));
    }

    sqlx::query("UPDATE users SET account_state = 'active', updated_at = now() WHERE id = $1")
        .bind(target_uuid)
        .execute(&mut *tx)
        .await?;

    let dto = insert_moderation_action(
        &mut tx,
        ModerationActionKind::Unban,
        "unban",
        target_id,
        auth.user_id,
        None,
        None,
    )
    .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "moderation.unban",
        "user",
        Some(target_uuid.to_string()),
        serde_json::json!({}),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(Json(dto))
}

pub async fn timeout_user(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(target_id): Path<UserId>,
    body: Bytes,
) -> Result<Json<ModerationActionDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::TIMEOUT_MEMBERS).await?;
    let req: ModerationRequest = parse_required_json(&body, "timeout")?;
    let expires_at = req.expires_at.ok_or_else(|| {
        ServerError::Validation("timeout expires_at is required".to_string())
    })?;
    if expires_at <= OffsetDateTime::now_utc() {
        return Err(ServerError::Validation(
            "timeout expires_at must be in the future".to_string(),
        ));
    }
    let reason = normalize_reason(req.reason)?;

    let target_uuid = target_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::TIMEOUT_MEMBERS).await?;

    let _target_state = lock_target_account_state(&mut tx, target_uuid).await?;
    let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;
    let target_is_admin = is_admin(&mut *tx, target_id).await?;
    if target_is_admin && !caller_is_admin {
        return Err(ServerError::Forbidden(
            "only an Admin may timeout an Admin user".to_string(),
        ));
    }

    let dto = insert_moderation_action(
        &mut tx,
        ModerationActionKind::Timeout,
        "timeout",
        target_id,
        auth.user_id,
        reason.clone(),
        Some(expires_at),
    )
    .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "moderation.timeout",
        "user",
        Some(target_uuid.to_string()),
        serde_json::json!({
            "reason": reason,
            "expires_at": expires_at.to_string(),
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(Json(dto))
}
