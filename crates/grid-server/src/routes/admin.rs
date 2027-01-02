use crate::admin::MAX_INVITE_HOURS;
use crate::auth::middleware::{AuthUser, ClientIp};
use crate::error::ServerError;
use crate::routes::auth::{
    is_unique_violation, load_user_profile, parse_account_state, parse_status_mode,
};
use crate::services::audit::record_audit;
use crate::services::permissions::{
    is_admin, lock_admin_guard, require_workspace_perm, workspace_permissions,
    workspace_permissions_and_admin,
};
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use grid_proto::{
    AccountState, AttachmentId, AuditLogDto, AuditLogQuery, ChannelId, ChannelKind,
    ChannelStorageUsageDto, CreateInviteRequest, CreateRoleRequest, DeviceId, InviteDto,
    InviteId, Page, Permission, RegistrationMode, RoleDto, RoleId, StorageStatsDto,
    UpdateRoleRequest, UpdateWorkspaceRequest, UserId, UserProfile, UserSummary,
    WorkspaceSettingsDto,
};
use rand::rngs::OsRng;
use rand::RngCore;
use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const MAX_WORKSPACE_NAME_CHARS: usize = 128;
const MAX_WORKSPACE_DESCRIPTION_CHARS: usize = 1024;
const MAX_ROLE_NAME_CHARS: usize = 64;
const MAX_ROLE_COLOR_CHARS: usize = 32;
const DEFAULT_AUDIT_PAGE_LIMIT: u32 = 50;
const MAX_AUDIT_PAGE_LIMIT: u32 = 200;

fn parse_registration_mode(raw: &str) -> Result<RegistrationMode, ServerError> {
    match raw {
        "invite_only" => Ok(RegistrationMode::InviteOnly),
        "admin_approval" => Ok(RegistrationMode::AdminApproval),
        "open" => Ok(RegistrationMode::Open),
        other => Err(ServerError::Internal(format!(
            "unknown registration_mode in database: {other}"
        ))),
    }
}

fn registration_mode_str(mode: RegistrationMode) -> &'static str {
    match mode {
        RegistrationMode::InviteOnly => "invite_only",
        RegistrationMode::AdminApproval => "admin_approval",
        RegistrationMode::Open => "open",
    }
}

fn row_to_workspace(row: &sqlx::postgres::PgRow) -> Result<WorkspaceSettingsDto, ServerError> {
    Ok(WorkspaceSettingsDto {
        name: row.get("name"),
        description: row.get("description"),
        icon_attachment_id: row
            .get::<Option<Uuid>, _>("icon_attachment_id")
            .map(AttachmentId::from_uuid),
        registration_mode: parse_registration_mode(&row.get::<String, _>("registration_mode"))?,
        max_upload_bytes: row.get("max_upload_bytes"),
        global_storage_quota_bytes: row.get("global_storage_quota_bytes"),
        retention_days: row.get("retention_days"),
        dm_retention_days: row.get("dm_retention_days"),
        audit_retention_days: row.get("audit_retention_days"),
        updated_at: row.get("updated_at"),
    })
}

fn row_to_role(row: &sqlx::postgres::PgRow) -> RoleDto {
    RoleDto {
        id: RoleId::from_uuid(row.get("id")),
        name: row.get("name"),
        color: row.get("color"),
        position: row.get("position"),
        permissions: Permission::from_bits_truncate(row.get::<i64, _>("permissions") as u64),
        is_default: row.get("is_default"),
        is_system: row.get("is_system"),
        created_at: row.get("created_at"),
    }
}

fn row_to_invite(row: &sqlx::postgres::PgRow) -> InviteDto {
    InviteDto {
        id: InviteId::from_uuid(row.get("id")),
        code: row.get("code"),
        created_by: UserId::from_uuid(row.get("created_by")),
        role_id: row.get::<Option<Uuid>, _>("role_id").map(RoleId::from_uuid),
        max_uses: row.get("max_uses"),
        uses: row.get("uses"),
        expires_at: row.get("expires_at"),
        revoked_at: row.get("revoked_at"),
        created_at: row.get("created_at"),
    }
}

fn validate_role_name(raw: &str) -> Result<String, ServerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_ROLE_NAME_CHARS {
        return Err(ServerError::Validation(format!(
            "role name must be 1-{MAX_ROLE_NAME_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_role_color(raw: Option<String>) -> Result<Option<String>, ServerError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else if trimmed.chars().count() > MAX_ROLE_COLOR_CHARS {
                Err(ServerError::Validation(format!(
                    "role color must be at most {MAX_ROLE_COLOR_CHARS} characters"
                )))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

fn parse_required_json<T: serde::de::DeserializeOwned>(
    body: &Bytes,
    label: &str,
) -> Result<T, ServerError> {
    serde_json::from_slice(body)
        .map_err(|err| ServerError::Validation(format!("invalid {label} payload: {err}")))
}

pub async fn get_workspace(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<WorkspaceSettingsDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_WORKSPACE).await?;

    let row = sqlx::query(
        "SELECT name, description, icon_attachment_id, registration_mode::text AS registration_mode, \
                max_upload_bytes, global_storage_quota_bytes, retention_days, dm_retention_days, \
                audit_retention_days, updated_at \
         FROM workspace_settings \
         WHERE id = 1",
    )
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| ServerError::NotFound("workspace is not initialized".to_string()))?;

    Ok(Json(row_to_workspace(&row)?))
}

pub async fn update_workspace(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    body: Bytes,
) -> Result<Json<WorkspaceSettingsDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_WORKSPACE).await?;
    let req: UpdateWorkspaceRequest = parse_required_json(&body, "workspace update")?;

    let new_name = match req.name.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > MAX_WORKSPACE_NAME_CHARS {
                return Err(ServerError::Validation(format!(
                    "workspace name must be 1-{MAX_WORKSPACE_NAME_CHARS} characters"
                )));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    let new_description: Option<Option<String>> = match req.description {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Some(None)
            } else if trimmed.chars().count() > MAX_WORKSPACE_DESCRIPTION_CHARS {
                return Err(ServerError::Validation(format!(
                    "workspace description must be at most {MAX_WORKSPACE_DESCRIPTION_CHARS} characters"
                )));
            } else {
                Some(Some(trimmed.to_string()))
            }
        }
    };

    if let Some(max_upload) = req.max_upload_bytes {
        if max_upload <= 0 {
            return Err(ServerError::Validation(
                "max_upload_bytes must be greater than 0".to_string(),
            ));
        }
    }
    if let Some(Some(quota)) = req.global_storage_quota_bytes {
        if quota <= 0 {
            return Err(ServerError::Validation(
                "global_storage_quota_bytes must be greater than 0".to_string(),
            ));
        }
    }
    for (label, value) in [
        ("retention_days", req.retention_days),
        ("dm_retention_days", req.dm_retention_days),
        ("audit_retention_days", req.audit_retention_days),
    ] {
        if let Some(Some(days)) = value {
            if days <= 0 {
                return Err(ServerError::Validation(format!(
                    "{label} must be greater than 0"
                )));
            }
        }
    }

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::MANAGE_WORKSPACE).await?;
    let current = sqlx::query(
        "SELECT name, description, registration_mode::text AS registration_mode, \
                max_upload_bytes, global_storage_quota_bytes, retention_days, \
                dm_retention_days, audit_retention_days \
         FROM workspace_settings \
         WHERE id = 1 \
         FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("workspace is not initialized".to_string()))?;

    let name = new_name.unwrap_or_else(|| current.get("name"));
    let description: Option<String> = new_description.unwrap_or_else(|| current.get("description"));
    let registration_mode_sql = match req.registration_mode {
        Some(mode) => registration_mode_str(mode).to_string(),
        None => current.get("registration_mode"),
    };
    let max_upload_bytes = req
        .max_upload_bytes
        .unwrap_or_else(|| current.get("max_upload_bytes"));
    let global_storage_quota_bytes: Option<i64> = req
        .global_storage_quota_bytes
        .unwrap_or_else(|| current.get("global_storage_quota_bytes"));
    let retention_days: Option<i32> = req
        .retention_days
        .unwrap_or_else(|| current.get("retention_days"));
    let dm_retention_days: Option<i32> = req
        .dm_retention_days
        .unwrap_or_else(|| current.get("dm_retention_days"));
    let audit_retention_days: Option<i32> = req
        .audit_retention_days
        .unwrap_or_else(|| current.get("audit_retention_days"));

    let updated = sqlx::query(
        "UPDATE workspace_settings \
         SET name = $1, \
             description = $2, \
             registration_mode = $3::registration_mode, \
             max_upload_bytes = $4, \
             global_storage_quota_bytes = $5, \
             retention_days = $6, \
             dm_retention_days = $7, \
             audit_retention_days = $8, \
             updated_at = now() \
         WHERE id = 1 \
         RETURNING name, description, icon_attachment_id, registration_mode::text AS registration_mode, \
                   max_upload_bytes, global_storage_quota_bytes, retention_days, dm_retention_days, \
                   audit_retention_days, updated_at",
    )
    .bind(&name)
    .bind(&description)
    .bind(&registration_mode_sql)
    .bind(max_upload_bytes)
    .bind(global_storage_quota_bytes)
    .bind(retention_days)
    .bind(dm_retention_days)
    .bind(audit_retention_days)
    .fetch_one(&mut *tx)
    .await?;

    let dto = row_to_workspace(&updated)?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "workspace.updated",
        "workspace",
        Some("1".to_string()),
        serde_json::json!({
            "name": name,
            "registration_mode": registration_mode_sql,
            "max_upload_bytes": max_upload_bytes,
            "global_storage_quota_bytes": global_storage_quota_bytes,
            "retention_days": retention_days,
            "dm_retention_days": dm_retention_days,
            "audit_retention_days": audit_retention_days,
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(Json(dto))
}

pub async fn list_roles(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<RoleDto>>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_ROLES).await?;

    let rows = sqlx::query(
        "SELECT id, name, color, position, permissions, is_default, is_system, created_at \
         FROM roles \
         ORDER BY position DESC, name ASC",
    )
    .fetch_all(&state.pool)
    .await?;

    Ok(Json(rows.iter().map(row_to_role).collect()))
}

pub async fn create_role(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    body: Bytes,
) -> Result<(StatusCode, Json<RoleDto>), ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_ROLES).await?;
    let req: CreateRoleRequest = parse_required_json(&body, "create role")?;

    let name = validate_role_name(&req.name)?;
    let color = normalize_role_color(req.color)?;
    let position = req.position.unwrap_or(0);

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let caller_perms = workspace_permissions(&mut *tx, auth.user_id).await?;
    if !caller_perms.contains(Permission::MANAGE_ROLES) {
        return Err(ServerError::Forbidden("insufficient permissions".to_string()));
    }
    let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;
    if !caller_is_admin && (name == "Admin" || !caller_perms.contains(req.permissions)) {
        return Err(ServerError::Forbidden(
            "cannot create a role with permissions exceeding your own".to_string(),
        ));
    }

    let id = Uuid::now_v7();
    let row = sqlx::query(
        "INSERT INTO roles (id, name, color, position, permissions, is_default, is_system) \
         VALUES ($1, $2, $3, $4, $5, FALSE, FALSE) \
         RETURNING id, name, color, position, permissions, is_default, is_system, created_at",
    )
    .bind(id)
    .bind(&name)
    .bind(&color)
    .bind(position)
    .bind(req.permissions.bits() as i64)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| {
        if is_unique_violation(&err) {
            ServerError::Conflict(format!("role '{name}' already exists"))
        } else {
            ServerError::Database(err)
        }
    })?;

    let dto = row_to_role(&row);
    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "role.created",
        "role",
        Some(id.to_string()),
        serde_json::json!({
            "name": name,
            "position": position,
            "permissions": req.permissions.bits(),
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

pub async fn update_role(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(role_id): Path<RoleId>,
    body: Bytes,
) -> Result<Json<RoleDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_ROLES).await?;
    let req: UpdateRoleRequest = parse_required_json(&body, "update role")?;

    let new_name = match req.name.as_deref() {
        Some(raw) => Some(validate_role_name(raw)?),
        None => None,
    };
    let new_color: Option<Option<String>> = match req.color {
        None => None,
        Some(inner) => Some(normalize_role_color(inner)?),
    };

    let role_uuid = role_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let caller_perms = workspace_permissions(&mut *tx, auth.user_id).await?;
    if !caller_perms.contains(Permission::MANAGE_ROLES) {
        return Err(ServerError::Forbidden("insufficient permissions".to_string()));
    }
    let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;

    let current = sqlx::query(
        "SELECT name, color, position, permissions, is_system \
         FROM roles \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(role_uuid)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("role not found".to_string()))?;

    let current_name: String = current.get("name");
    let current_perms = Permission::from_bits_truncate(current.get::<i64, _>("permissions") as u64);
    let is_system: bool = current.get("is_system");

    if !caller_is_admin && (current_name == "Admin" || !caller_perms.contains(current_perms)) {
        return Err(ServerError::Forbidden(
            "cannot modify a role with permissions exceeding your own".to_string(),
        ));
    }
    if !caller_is_admin && new_name.as_deref() == Some("Admin") {
        return Err(ServerError::Forbidden(
            "cannot rename a role to Admin".to_string(),
        ));
    }

    if is_system {
        if let Some(ref candidate) = new_name {
            if candidate != &current_name {
                return Err(ServerError::Conflict(
                    "cannot rename a system role".to_string(),
                ));
            }
        }
    }

    if current_name == "Admin" {
        if let Some(perms) = req.permissions {
            if perms != Permission::admin_defaults() {
                return Err(ServerError::Conflict(
                    "cannot modify permissions of the Admin system role".to_string(),
                ));
            }
        }
    }

    if let Some(perms) = req.permissions {
        if !caller_is_admin && !caller_perms.contains(perms) {
            return Err(ServerError::Forbidden(
                "cannot grant permissions exceeding your own".to_string(),
            ));
        }
    }

    let name = new_name.unwrap_or(current_name);
    let color: Option<String> = new_color.unwrap_or_else(|| current.get("color"));
    let position = req.position.unwrap_or_else(|| current.get("position"));
    let permissions_bits = match req.permissions {
        Some(perms) => perms.bits() as i64,
        None => current.get("permissions"),
    };

    let updated = sqlx::query(
        "UPDATE roles \
         SET name = $1, color = $2, position = $3, permissions = $4 \
         WHERE id = $5 \
         RETURNING id, name, color, position, permissions, is_default, is_system, created_at",
    )
    .bind(&name)
    .bind(&color)
    .bind(position)
    .bind(permissions_bits)
    .bind(role_uuid)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| {
        if is_unique_violation(&err) {
            ServerError::Conflict(format!("role '{name}' already exists"))
        } else {
            ServerError::Database(err)
        }
    })?;

    let dto = row_to_role(&updated);
    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "role.updated",
        "role",
        Some(role_uuid.to_string()),
        serde_json::json!({
            "name": name,
            "position": position,
            "permissions": permissions_bits as u64,
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(Json(dto))
}

pub async fn delete_role(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(role_id): Path<RoleId>,
) -> Result<StatusCode, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_ROLES).await?;

    let role_uuid = role_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let caller_perms = workspace_permissions(&mut *tx, auth.user_id).await?;
    if !caller_perms.contains(Permission::MANAGE_ROLES) {
        return Err(ServerError::Forbidden("insufficient permissions".to_string()));
    }
    let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;

    let current = sqlx::query(
        "SELECT name, permissions, is_default, is_system FROM roles WHERE id = $1 FOR UPDATE",
    )
    .bind(role_uuid)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("role not found".to_string()))?;

    let name: String = current.get("name");
    let existing_perms = Permission::from_bits_truncate(current.get::<i64, _>("permissions") as u64);
    if !caller_is_admin && (name == "Admin" || !caller_perms.contains(existing_perms)) {
        return Err(ServerError::Forbidden(
            "cannot delete a role with permissions exceeding your own".to_string(),
        ));
    }

    let is_system: bool = current.get("is_system");
    let is_default: bool = current.get("is_default");
    if is_system || is_default {
        return Err(ServerError::Conflict(
            "cannot delete a system or default role".to_string(),
        ));
    }

    sqlx::query("DELETE FROM roles WHERE id = $1")
        .bind(role_uuid)
        .execute(&mut *tx)
        .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "role.deleted",
        "role",
        Some(role_uuid.to_string()),
        serde_json::json!({ "name": name }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_invites(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<InviteDto>>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let (caller_perms, caller_is_admin) =
        workspace_permissions_and_admin(&mut *conn, auth.user_id).await?;
    if !caller_perms.contains(Permission::MANAGE_INVITES) {
        return Err(ServerError::Forbidden("insufficient permissions".to_string()));
    }

    let rows = if caller_is_admin {
        sqlx::query(
            "SELECT id, code, created_by, role_id, max_uses, uses, expires_at, revoked_at, created_at \
             FROM invites \
             ORDER BY created_at DESC, id DESC",
        )
        .fetch_all(&mut *conn)
        .await?
    } else {
        // Filter out Admin and higher-privilege invites in SQL so plaintext codes
        // never leave the database for non-Admin callers.
        sqlx::query(
            "SELECT i.id, i.code, i.created_by, i.role_id, i.max_uses, i.uses, \
                    i.expires_at, i.revoked_at, i.created_at \
             FROM invites i \
             LEFT JOIN roles r ON r.id = i.role_id \
             WHERE i.role_id IS NULL \
                OR (r.name <> 'Admin' AND (r.permissions & $1) = r.permissions) \
             ORDER BY i.created_at DESC, i.id DESC",
        )
        .bind(caller_perms.bits() as i64)
        .fetch_all(&mut *conn)
        .await?
    };

    Ok(Json(rows.iter().map(row_to_invite).collect()))
}

pub async fn create_invite(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    body: Bytes,
) -> Result<(StatusCode, Json<InviteDto>), ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_INVITES).await?;

    let req: CreateInviteRequest = if body.is_empty() {
        CreateInviteRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|err| ServerError::Validation(format!("invalid invite payload: {err}")))?
    };

    if let Some(max_uses) = req.max_uses {
        if max_uses <= 0 {
            return Err(ServerError::Validation(
                "max_uses must be greater than 0".to_string(),
            ));
        }
    }
    let expires_at = match req.expires_in_hours {
        Some(0) => {
            return Err(ServerError::Validation(
                "expires_in_hours must be greater than 0".to_string(),
            ));
        }
        Some(hours) if hours > MAX_INVITE_HOURS => {
            return Err(ServerError::Validation(format!(
                "expires_in_hours must be at most {MAX_INVITE_HOURS}"
            )));
        }
        Some(hours) => Some(
            OffsetDateTime::now_utc()
                .checked_add(Duration::hours(i64::from(hours)))
                .ok_or_else(|| {
                    ServerError::Validation("expires_in_hours overflows timestamp range".to_string())
                })?,
        ),
        None => None,
    };

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let caller_perms = workspace_permissions(&mut *tx, auth.user_id).await?;
    if !caller_perms.contains(Permission::MANAGE_INVITES) {
        return Err(ServerError::Forbidden("insufficient permissions".to_string()));
    }
    let role_uuid = if let Some(role_id) = req.role_id {
        let row = sqlx::query("SELECT name, permissions FROM roles WHERE id = $1")
            .bind(role_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ServerError::NotFound("role not found".to_string()))?;

        let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;
        if !caller_is_admin {
            let role_name: String = row.get("name");
            let role_perms =
                Permission::from_bits_truncate(row.get::<i64, _>("permissions") as u64);
            if role_name == "Admin" || !caller_perms.contains(role_perms) {
                return Err(ServerError::Forbidden(
                    "cannot create an invite for a role with permissions exceeding your own"
                        .to_string(),
                ));
            }
        }
        Some(role_id.as_uuid())
    } else {
        None
    };

    let mut code_bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut code_bytes);
    let code = hex::encode(code_bytes);
    let invite_id = Uuid::now_v7();

    let row = sqlx::query(
        "INSERT INTO invites (id, code, created_by, role_id, max_uses, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         RETURNING id, code, created_by, role_id, max_uses, uses, expires_at, revoked_at, created_at",
    )
    .bind(invite_id)
    .bind(&code)
    .bind(auth.user_id.as_uuid())
    .bind(role_uuid)
    .bind(req.max_uses)
    .bind(expires_at)
    .fetch_one(&mut *tx)
    .await?;

    let dto = row_to_invite(&row);
    // Never store the plaintext invite code in audit_logs.metadata.
    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "invite.created",
        "invite",
        Some(invite_id.to_string()),
        serde_json::json!({
            "role_id": role_uuid.map(|u| u.to_string()),
            "max_uses": req.max_uses,
            "expires_in_hours": req.expires_in_hours,
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

pub async fn revoke_invite(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(invite_id): Path<InviteId>,
) -> Result<StatusCode, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_INVITES).await?;

    let invite_uuid = invite_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let caller_perms = workspace_permissions(&mut *tx, auth.user_id).await?;
    if !caller_perms.contains(Permission::MANAGE_INVITES) {
        return Err(ServerError::Forbidden("insufficient permissions".to_string()));
    }
    let caller_is_admin = is_admin(&mut *tx, auth.user_id).await?;

    let row = sqlx::query(
        "SELECT i.revoked_at, r.name AS role_name, r.permissions AS role_permissions \
         FROM invites i \
         LEFT JOIN roles r ON r.id = i.role_id \
         WHERE i.id = $1 \
         FOR UPDATE OF i",
    )
    .bind(invite_uuid)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("invite not found".to_string()))?;

    if !caller_is_admin {
        if let Some(role_name) = row.get::<Option<String>, _>("role_name") {
            let role_perms = Permission::from_bits_truncate(
                row.get::<Option<i64>, _>("role_permissions").unwrap_or(0) as u64,
            );
            if role_name == "Admin" || !caller_perms.contains(role_perms) {
                return Err(ServerError::Forbidden(
                    "cannot revoke an invite for a role with permissions exceeding your own"
                        .to_string(),
                ));
            }
        }
    }

    if row.get::<Option<OffsetDateTime>, _>("revoked_at").is_some() {
        return Err(ServerError::NotFound("invite not found".to_string()));
    }

    sqlx::query("UPDATE invites SET revoked_at = now() WHERE id = $1")
        .bind(invite_uuid)
        .execute(&mut *tx)
        .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "invite.revoked",
        "invite",
        Some(invite_uuid.to_string()),
        serde_json::json!({}),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_pending_users(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<UserSummary>>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::APPROVE_MEMBERS).await?;

    let rows = sqlx::query(
        "SELECT id, username::text AS username, display_name, avatar_attachment_id, \
                status_mode::text AS status_mode, custom_status, account_state::text AS account_state \
         FROM users \
         WHERE account_state = 'pending' \
         ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(&state.pool)
    .await?;

    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        items.push(UserSummary {
            id: UserId::from_uuid(row.get("id")),
            username: row.get("username"),
            display_name: row.get("display_name"),
            avatar_attachment_id: row
                .get::<Option<Uuid>, _>("avatar_attachment_id")
                .map(AttachmentId::from_uuid),
            status_mode: parse_status_mode(&row.get::<String, _>("status_mode"))?,
            custom_status: row.get("custom_status"),
            account_state: parse_account_state(&row.get::<String, _>("account_state"))?,
        });
    }

    Ok(Json(items))
}

pub async fn approve_pending_user(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(target_id): Path<UserId>,
) -> Result<Json<UserProfile>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::APPROVE_MEMBERS).await?;

    let target_uuid = target_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::APPROVE_MEMBERS).await?;
    let current_raw: String = sqlx::query_scalar(
        "SELECT account_state::text FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(target_uuid)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    if parse_account_state(&current_raw)? != AccountState::Pending {
        return Err(ServerError::Conflict(
            "user is not pending approval".to_string(),
        ));
    }

    sqlx::query("UPDATE users SET account_state = 'active', updated_at = now() WHERE id = $1")
        .bind(target_uuid)
        .execute(&mut *tx)
        .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "user.approved",
        "user",
        Some(target_uuid.to_string()),
        serde_json::json!({}),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    let profile = load_user_profile(&mut tx, target_uuid).await?;
    tx.commit().await?;
    Ok(Json(profile))
}

pub async fn reject_pending_user(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(target_id): Path<UserId>,
) -> Result<StatusCode, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::APPROVE_MEMBERS).await?;

    let target_uuid = target_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::APPROVE_MEMBERS).await?;
    let current_raw: String = sqlx::query_scalar(
        "SELECT account_state::text FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(target_uuid)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    if parse_account_state(&current_raw)? != AccountState::Pending {
        return Err(ServerError::Conflict(
            "user is not pending approval".to_string(),
        ));
    }

    sqlx::query(
        "UPDATE users SET account_state = 'deactivated', updated_at = now() WHERE id = $1",
    )
    .bind(target_uuid)
    .execute(&mut *tx)
    .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "user.rejected",
        "user",
        Some(target_uuid.to_string()),
        serde_json::json!({}),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_audit_logs(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<AuditLogQuery>,
) -> Result<Json<Page<AuditLogDto>>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::VIEW_AUDIT_LOG).await?;

    if query.before.is_some() && query.after.is_some() {
        return Err(ServerError::Validation(
            "cannot specify both before and after cursors".to_string(),
        ));
    }

    let limit = query
        .limit
        .unwrap_or(DEFAULT_AUDIT_PAGE_LIMIT)
        .clamp(1, MAX_AUDIT_PAGE_LIMIT) as usize;
    let fetch_limit = (limit + 1) as i64;
    let actor_uuid = query.actor_id.map(|id| id.as_uuid());
    let action = query
        .action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let target_type = query
        .target_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let rows = if let Some(after) = query.after {
        sqlx::query(
            "SELECT id, actor_id, action, target_type, target_id, metadata, ip_addr, device_id, created_at \
             FROM audit_logs \
             WHERE ($1::uuid IS NULL OR actor_id = $1) \
               AND ($2::text IS NULL OR action = $2) \
               AND ($3::text IS NULL OR target_type = $3) \
               AND id > $4 \
             ORDER BY id ASC \
             LIMIT $5",
        )
        .bind(actor_uuid)
        .bind(action)
        .bind(target_type)
        .bind(after)
        .bind(fetch_limit)
        .fetch_all(&state.pool)
        .await?
    } else {
        sqlx::query(
            "SELECT id, actor_id, action, target_type, target_id, metadata, ip_addr, device_id, created_at \
             FROM audit_logs \
             WHERE ($1::uuid IS NULL OR actor_id = $1) \
               AND ($2::text IS NULL OR action = $2) \
               AND ($3::text IS NULL OR target_type = $3) \
               AND ($4::uuid IS NULL OR id < $4) \
             ORDER BY id DESC \
             LIMIT $5",
        )
        .bind(actor_uuid)
        .bind(action)
        .bind(target_type)
        .bind(query.before)
        .bind(fetch_limit)
        .fetch_all(&state.pool)
        .await?
    };

    let has_more = rows.len() > limit;
    let items: Vec<AuditLogDto> = rows
        .into_iter()
        .take(limit)
        .map(|row| AuditLogDto {
            id: row.get("id"),
            actor_id: row.get::<Option<Uuid>, _>("actor_id").map(UserId::from_uuid),
            action: row.get("action"),
            target_type: row.get("target_type"),
            target_id: row.get("target_id"),
            metadata: row.get("metadata"),
            ip_addr: row.get("ip_addr"),
            device_id: row
                .get::<Option<Uuid>, _>("device_id")
                .map(DeviceId::from_uuid),
            created_at: row.get("created_at"),
        })
        .collect();
    let next_cursor = if has_more {
        items.last().map(|entry| entry.id)
    } else {
        None
    };

    Ok(Json(Page {
        items,
        has_more,
        next_cursor,
    }))
}

fn parse_channel_kind_admin(raw: &str) -> Result<ChannelKind, ServerError> {
    match raw {
        "public_text" => Ok(ChannelKind::PublicText),
        "private_text" => Ok(ChannelKind::PrivateText),
        "dm" => Ok(ChannelKind::Dm),
        "group_dm" => Ok(ChannelKind::GroupDm),
        "voice_stub" => Ok(ChannelKind::VoiceStub),
        other => Err(ServerError::Internal(format!(
            "unknown channel_kind in database: {other}"
        ))),
    }
}

pub async fn get_storage_stats(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<StorageStatsDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_WORKSPACE).await?;

    let mut conn = state.pool.acquire().await?;
    let global_storage_quota_bytes: Option<i64> = sqlx::query_scalar(
        "SELECT global_storage_quota_bytes FROM workspace_settings WHERE id = 1",
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("workspace is not initialized".to_string()))?;

    let att_totals = sqlx::query(
        "SELECT COALESCE(SUM(size_bytes), 0)::bigint AS used_bytes, COUNT(*)::bigint AS cnt \
         FROM attachments \
         WHERE deleted_at IS NULL",
    )
    .fetch_one(&mut *conn)
    .await?;

    let pending_totals = sqlx::query(
        "SELECT COALESCE(SUM(expected_size), 0)::bigint AS pending_bytes, COUNT(*)::bigint AS cnt \
         FROM upload_sessions \
         WHERE completed_attachment_id IS NULL AND expires_at > now()",
    )
    .fetch_one(&mut *conn)
    .await?;

    let ch_rows = sqlx::query(
        "SELECT c.id, c.name, c.kind::text AS kind, c.storage_quota_bytes, \
                COALESCE(att.attachment_count, 0)::bigint AS attachment_count, \
                COALESCE(att.used_bytes, 0)::bigint AS used_bytes, \
                COALESCE(pen.pending_bytes, 0)::bigint AS pending_upload_bytes \
         FROM channels c \
         LEFT JOIN ( \
             SELECT channel_id, COUNT(*)::bigint AS attachment_count, \
                    COALESCE(SUM(size_bytes), 0)::bigint AS used_bytes \
             FROM attachments \
             WHERE deleted_at IS NULL AND channel_id IS NOT NULL \
             GROUP BY channel_id \
         ) att ON att.channel_id = c.id \
         LEFT JOIN ( \
             SELECT channel_id, COALESCE(SUM(expected_size), 0)::bigint AS pending_bytes \
             FROM upload_sessions \
             WHERE completed_attachment_id IS NULL \
               AND expires_at > now() \
               AND channel_id IS NOT NULL \
             GROUP BY channel_id \
         ) pen ON pen.channel_id = c.id \
         WHERE c.kind NOT IN ('dm', 'group_dm') \
            OR EXISTS ( \
                SELECT 1 FROM channel_members cm \
                WHERE cm.channel_id = c.id AND cm.user_id = $1 \
            ) \
         ORDER BY (COALESCE(att.used_bytes, 0) + COALESCE(pen.pending_bytes, 0)) DESC, \
                  c.name ASC, c.id ASC",
    )
    .bind(auth.user_id.as_uuid())
    .fetch_all(&mut *conn)
    .await?;

    let mut channels = Vec::with_capacity(ch_rows.len());
    for row in ch_rows {
        channels.push(ChannelStorageUsageDto {
            channel_id: ChannelId::from_uuid(row.get("id")),
            channel_name: row.get("name"),
            channel_kind: parse_channel_kind_admin(&row.get::<String, _>("kind"))?,
            attachment_count: row.get("attachment_count"),
            used_bytes: row.get("used_bytes"),
            pending_upload_bytes: row.get("pending_upload_bytes"),
            storage_quota_bytes: row.get("storage_quota_bytes"),
        });
    }

    Ok(Json(StorageStatsDto {
        total_used_bytes: att_totals.get("used_bytes"),
        total_attachment_count: att_totals.get("cnt"),
        pending_upload_bytes: pending_totals.get("pending_bytes"),
        pending_upload_count: pending_totals.get("cnt"),
        global_storage_quota_bytes,
        channels,
    }))
}
