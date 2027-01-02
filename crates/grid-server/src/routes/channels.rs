use crate::auth::middleware::{AuthUser, ClientIp};
use crate::error::ServerError;
use crate::routes::auth::is_unique_violation;
use crate::services::audit::record_audit;
use crate::services::events::{append_event, StoredEvent};
use crate::services::permissions::{
    effective_channel_perms_conn, is_admin, lock_admin_guard, require_workspace_perm,
    workspace_permissions, workspace_permissions_and_admin,
};
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use grid_proto::{
    resolve_permissions, validate_channel_slug, CategoryDto, CategoryId, ChannelDto, ChannelId,
    ChannelKind, ChannelMemberDto, ChannelMemberOverrideDto, ChannelRoleOverrideDto,
    CreateCategoryRequest, CreateChannelRequest, CreateDmRequest, NotifyLevel, Permission,
    PermissionOverride, RoleId, ServerFrame, SetPermissionOverrideRequest, UpdateCategoryRequest,
    UpdateChannelMemberRequest, UpdateChannelRequest, UserId,
};
use sqlx::{PgConnection, Row};
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;
use uuid::Uuid;

const MAX_CATEGORY_NAME_CHARS: usize = 64;
const MAX_CHANNEL_NAME_CHARS: usize = 100;
const MAX_CHANNEL_TOPIC_CHARS: usize = 1024;
const MAX_SLOWMODE_SECS: i32 = 21_600;

const CHANNEL_SELECT_COLS: &str =
    "id, category_id, kind::text AS kind, slug, name, topic, position, \
     is_encrypted_default, storage_quota_bytes, slowmode_secs, archived_at, \
     created_by, created_at";

fn parse_channel_kind(raw: &str) -> Result<ChannelKind, ServerError> {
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

fn channel_kind_str(kind: ChannelKind) -> &'static str {
    match kind {
        ChannelKind::PublicText => "public_text",
        ChannelKind::PrivateText => "private_text",
        ChannelKind::Dm => "dm",
        ChannelKind::GroupDm => "group_dm",
        ChannelKind::VoiceStub => "voice_stub",
    }
}

fn parse_notify_level(raw: &str) -> Result<NotifyLevel, ServerError> {
    match raw {
        "all" => Ok(NotifyLevel::All),
        "mentions" => Ok(NotifyLevel::Mentions),
        "none" => Ok(NotifyLevel::None),
        other => Err(ServerError::Internal(format!(
            "unknown notify_level in database: {other}"
        ))),
    }
}

fn notify_level_str(level: NotifyLevel) -> &'static str {
    match level {
        NotifyLevel::All => "all",
        NotifyLevel::Mentions => "mentions",
        NotifyLevel::None => "none",
    }
}

fn row_to_category(row: &sqlx::postgres::PgRow) -> CategoryDto {
    CategoryDto {
        id: CategoryId::from_uuid(row.get("id")),
        name: row.get("name"),
        position: row.get("position"),
        created_at: row.get("created_at"),
    }
}

fn row_to_channel(row: &sqlx::postgres::PgRow) -> Result<ChannelDto, ServerError> {
    Ok(ChannelDto {
        id: ChannelId::from_uuid(row.get("id")),
        category_id: row
            .get::<Option<Uuid>, _>("category_id")
            .map(CategoryId::from_uuid),
        kind: parse_channel_kind(&row.get::<String, _>("kind"))?,
        slug: row.get("slug"),
        name: row.get("name"),
        topic: row.get("topic"),
        position: row.get("position"),
        is_encrypted_default: row.get("is_encrypted_default"),
        storage_quota_bytes: row.get("storage_quota_bytes"),
        slowmode_secs: row.get("slowmode_secs"),
        archived_at: row.get("archived_at"),
        created_by: UserId::from_uuid(row.get("created_by")),
        created_at: row.get("created_at"),
    })
}

fn row_to_channel_member(row: &sqlx::postgres::PgRow) -> Result<ChannelMemberDto, ServerError> {
    Ok(ChannelMemberDto {
        channel_id: ChannelId::from_uuid(row.get("channel_id")),
        user_id: UserId::from_uuid(row.get("user_id")),
        joined_at: row.get("joined_at"),
        notify_level: parse_notify_level(&row.get::<String, _>("notify_level"))?,
        muted_until: row.get("muted_until"),
    })
}

pub(crate) fn parse_required_json<T: serde::de::DeserializeOwned>(
    body: &Bytes,
    label: &str,
) -> Result<T, ServerError> {
    serde_json::from_slice(body)
        .map_err(|err| ServerError::Validation(format!("invalid {label} payload: {err}")))
}

fn parse_optional_json<T: Default + serde::de::DeserializeOwned>(
    body: &Bytes,
    label: &str,
) -> Result<T, ServerError> {
    if body.is_empty() {
        Ok(T::default())
    } else {
        parse_required_json(body, label)
    }
}

fn validate_trimmed_name(raw: &str, max_chars: usize, label: &str) -> Result<String, ServerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > max_chars {
        return Err(ServerError::Validation(format!(
            "{label} must be 1-{max_chars} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_topic(raw: Option<String>) -> Result<Option<String>, ServerError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else if trimmed.chars().count() > MAX_CHANNEL_TOPIC_CHARS {
                Err(ServerError::Validation(format!(
                    "channel topic must be at most {MAX_CHANNEL_TOPIC_CHARS} characters"
                )))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

fn validate_slowmode(secs: i32) -> Result<i32, ServerError> {
    if !(0..=MAX_SLOWMODE_SECS).contains(&secs) {
        return Err(ServerError::Validation(format!(
            "slowmode_secs must be between 0 and {MAX_SLOWMODE_SECS}"
        )));
    }
    Ok(secs)
}

fn dm_pair_key(a: Uuid, b: Uuid) -> String {
    if a <= b {
        format!("{a}:{b}")
    } else {
        format!("{b}:{a}")
    }
}

pub(crate) fn channel_event_scope(
    kind: ChannelKind,
    channel_uuid: Uuid,
) -> (&'static str, Option<Uuid>) {
    match kind {
        ChannelKind::PublicText | ChannelKind::VoiceStub => ("workspace", None),
        ChannelKind::PrivateText | ChannelKind::Dm | ChannelKind::GroupDm => {
            ("channel", Some(channel_uuid))
        }
    }
}

pub(crate) fn can_view_channel(
    kind: ChannelKind,
    is_member: bool,
    caller_is_admin: bool,
    effective_perms: Permission,
) -> bool {
    match kind {
        ChannelKind::PublicText | ChannelKind::VoiceStub => {
            effective_perms.contains(Permission::VIEW_CHANNEL)
        }
        ChannelKind::PrivateText => {
            caller_is_admin || (is_member && effective_perms.contains(Permission::VIEW_CHANNEL))
        }
        // DMs and group DMs stay strictly members-only even for workspace Admins.
        ChannelKind::Dm | ChannelKind::GroupDm => is_member,
    }
}

pub(crate) struct ChannelAccess {
    pub(crate) channel: ChannelDto,
    pub(crate) caller_is_admin: bool,
    pub(crate) effective_perms: Permission,
}

pub(crate) fn require_channel_not_archived(channel: &ChannelDto) -> Result<(), ServerError> {
    if channel.archived_at.is_some() {
        return Err(ServerError::Conflict("channel is archived".to_string()));
    }
    Ok(())
}

pub(crate) async fn load_channel_access(
    conn: &mut PgConnection,
    user_id: UserId,
    channel_id: ChannelId,
    for_update: bool,
) -> Result<ChannelAccess, ServerError> {
    let sql = if for_update {
        format!("SELECT {CHANNEL_SELECT_COLS} FROM channels WHERE id = $1 FOR UPDATE")
    } else {
        format!("SELECT {CHANNEL_SELECT_COLS} FROM channels WHERE id = $1")
    };
    let row = sqlx::query(&sql)
        .bind(channel_id.as_uuid())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ServerError::NotFound("channel not found".to_string()))?;

    let channel = row_to_channel(&row)?;
    let is_member: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM channel_members WHERE channel_id = $1 AND user_id = $2)",
    )
    .bind(channel_id.as_uuid())
    .bind(user_id.as_uuid())
    .fetch_one(&mut *conn)
    .await?;

    let caller_is_admin = is_admin(&mut *conn, user_id).await?;
    let effective_perms = effective_channel_perms_conn(conn, user_id, channel_id).await?;

    if !can_view_channel(channel.kind, is_member, caller_is_admin, effective_perms) {
        return Err(ServerError::NotFound("channel not found".to_string()));
    }

    Ok(ChannelAccess {
        channel,
        caller_is_admin,
        effective_perms,
    })
}

async fn ensure_category_exists(
    conn: &mut PgConnection,
    category_id: CategoryId,
) -> Result<(), ServerError> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_categories WHERE id = $1)")
            .bind(category_id.as_uuid())
            .fetch_one(&mut *conn)
            .await?;
    if !exists {
        return Err(ServerError::NotFound("category not found".to_string()));
    }
    Ok(())
}

async fn fetch_active_usernames(
    conn: &mut PgConnection,
    user_uuids: &[Uuid],
) -> Result<HashMap<Uuid, String>, ServerError> {
    if user_uuids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT id, username::text AS username \
         FROM users \
         WHERE id = ANY($1) AND account_state = 'active'",
    )
    .bind(user_uuids)
    .fetch_all(&mut *conn)
    .await?;

    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        map.insert(row.get("id"), row.get("username"));
    }
    Ok(map)
}

async fn shares_channel_with(
    conn: &mut PgConnection,
    user_a: Uuid,
    user_b: Uuid,
) -> Result<bool, ServerError> {
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
             SELECT 1 \
             FROM channel_members a \
             JOIN channel_members b ON b.channel_id = a.channel_id \
             WHERE a.user_id = $1 AND b.user_id = $2 \
         )",
    )
    .bind(user_a)
    .bind(user_b)
    .fetch_one(&mut *conn)
    .await?;
    Ok(shared)
}

pub(crate) async fn append_channel_frame(
    conn: &mut PgConnection,
    db_channel_id: Option<ChannelId>,
    event_channel_id: Option<ChannelId>,
    scope: &str,
    scope_id: Option<Uuid>,
    event_type: &str,
    frame: &ServerFrame,
) -> Result<StoredEvent, ServerError> {
    let payload = serde_json::to_value(frame)
        .map_err(|err| ServerError::Internal(format!("failed to serialize {event_type}: {err}")))?;
    let seq = append_event(
        conn,
        db_channel_id,
        scope,
        scope_id,
        event_type,
        payload.clone(),
    )
    .await?;
    Ok(StoredEvent {
        seq,
        channel_id: event_channel_id,
        scope: scope.to_string(),
        scope_id,
        event_type: event_type.to_string(),
        payload,
    })
}

fn can_manage_other_members(access: &ChannelAccess, caller_id: UserId) -> bool {
    match access.channel.kind {
        ChannelKind::GroupDm => access.channel.created_by == caller_id,
        ChannelKind::Dm => false,
        ChannelKind::PrivateText => {
            access.channel.created_by == caller_id
                || access.effective_perms.contains(Permission::MANAGE_CHANNELS)
        }
        ChannelKind::PublicText | ChannelKind::VoiceStub => {
            access.effective_perms.contains(Permission::MANAGE_CHANNELS)
        }
    }
}

fn build_dm_default_name(usernames: &[String]) -> String {
    let joined = usernames.join(", ");
    if joined.chars().count() <= MAX_CHANNEL_NAME_CHARS {
        joined
    } else {
        joined.chars().take(MAX_CHANNEL_NAME_CHARS).collect()
    }
}

// --- Categories ---

pub async fn list_categories(
    State(state): State<AppState>,
    _auth: AuthUser,
) -> Result<Json<Vec<CategoryDto>>, ServerError> {
    let rows = sqlx::query(
        "SELECT id, name, position, created_at \
         FROM channel_categories \
         ORDER BY position ASC, name ASC, id ASC",
    )
    .fetch_all(&state.pool)
    .await?;

    Ok(Json(rows.iter().map(row_to_category).collect()))
}

pub async fn create_category(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    body: Bytes,
) -> Result<(StatusCode, Json<CategoryDto>), ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_CHANNELS).await?;
    let req: CreateCategoryRequest = parse_required_json(&body, "create category")?;
    let name = validate_trimmed_name(&req.name, MAX_CATEGORY_NAME_CHARS, "category name")?;
    let position = req.position.unwrap_or(0);

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::MANAGE_CHANNELS).await?;

    let id = Uuid::now_v7();
    let row = sqlx::query(
        "INSERT INTO channel_categories (id, name, position) \
         VALUES ($1, $2, $3) \
         RETURNING id, name, position, created_at",
    )
    .bind(id)
    .bind(&name)
    .bind(position)
    .fetch_one(&mut *tx)
    .await?;

    let dto = row_to_category(&row);
    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "category.created",
        "category",
        Some(id.to_string()),
        serde_json::json!({ "name": name, "position": position }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

pub async fn update_category(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(category_id): Path<CategoryId>,
    body: Bytes,
) -> Result<Json<CategoryDto>, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_CHANNELS).await?;
    let req: UpdateCategoryRequest = parse_required_json(&body, "update category")?;
    let new_name = match req.name.as_deref() {
        Some(raw) => Some(validate_trimmed_name(
            raw,
            MAX_CATEGORY_NAME_CHARS,
            "category name",
        )?),
        None => None,
    };

    let cat_uuid = category_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::MANAGE_CHANNELS).await?;

    let current = sqlx::query(
        "SELECT name, position FROM channel_categories WHERE id = $1 FOR UPDATE",
    )
    .bind(cat_uuid)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("category not found".to_string()))?;

    let name = new_name.unwrap_or_else(|| current.get("name"));
    let position = req.position.unwrap_or_else(|| current.get("position"));

    let updated = sqlx::query(
        "UPDATE channel_categories \
         SET name = $1, position = $2 \
         WHERE id = $3 \
         RETURNING id, name, position, created_at",
    )
    .bind(&name)
    .bind(position)
    .bind(cat_uuid)
    .fetch_one(&mut *tx)
    .await?;

    let dto = row_to_category(&updated);
    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "category.updated",
        "category",
        Some(cat_uuid.to_string()),
        serde_json::json!({ "name": name, "position": position }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(Json(dto))
}

pub async fn delete_category(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(category_id): Path<CategoryId>,
) -> Result<StatusCode, ServerError> {
    require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_CHANNELS).await?;

    let cat_uuid = category_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    require_workspace_perm(&mut *tx, auth.user_id, Permission::MANAGE_CHANNELS).await?;

    let name: String = sqlx::query_scalar(
        "SELECT name FROM channel_categories WHERE id = $1 FOR UPDATE",
    )
    .bind(cat_uuid)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("category not found".to_string()))?;

    let uncategorized_sql = format!(
        "UPDATE channels \
         SET category_id = NULL \
         WHERE category_id = $1 \
         RETURNING {CHANNEL_SELECT_COLS}"
    );
    let updated_rows = sqlx::query(&uncategorized_sql)
        .bind(cat_uuid)
        .fetch_all(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM channel_categories WHERE id = $1")
        .bind(cat_uuid)
        .execute(&mut *tx)
        .await?;

    let mut updated_events = Vec::with_capacity(updated_rows.len());
    for row in &updated_rows {
        let dto = row_to_channel(row)?;
        let (scope, scope_id) = channel_event_scope(dto.kind, dto.id.as_uuid());
        updated_events.push(
            append_channel_frame(
                &mut tx,
                Some(dto.id),
                Some(dto.id),
                scope,
                scope_id,
                "channel_updated",
                &ServerFrame::ChannelUpdated { channel: dto },
            )
            .await?,
        );
    }

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "category.deleted",
        "category",
        Some(cat_uuid.to_string()),
        serde_json::json!({ "name": name }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    for ev in updated_events {
        state.event_hub.publish(ev);
    }
    Ok(StatusCode::NO_CONTENT)
}

// --- Channels ---

pub(crate) async fn list_channels_with_access(
    conn: &mut PgConnection,
    user_id: UserId,
) -> Result<Vec<(ChannelDto, bool, bool, Permission)>, ServerError> {
    let role_rows = sqlx::query(
        "SELECT r.id, r.name, r.permissions \
         FROM role_assignments ra \
         JOIN roles r ON r.id = ra.role_id \
         WHERE ra.user_id = $1",
    )
    .bind(user_id.as_uuid())
    .fetch_all(&mut *conn)
    .await?;

    let mut caller_is_admin = false;
    let mut role_ids: Vec<Uuid> = Vec::with_capacity(role_rows.len());
    let mut base_roles: Vec<Permission> = Vec::with_capacity(role_rows.len());
    for row in role_rows {
        let name: String = row.get("name");
        if name == "Admin" {
            caller_is_admin = true;
        }
        role_ids.push(row.get("id"));
        base_roles.push(Permission::from_bits_truncate(
            row.get::<i64, _>("permissions") as u64,
        ));
    }

    let mut role_overrides_by_channel: HashMap<Uuid, Vec<PermissionOverride>> = HashMap::new();
    if !caller_is_admin && !role_ids.is_empty() {
        let rows = sqlx::query(
            "SELECT channel_id, allow, deny \
             FROM channel_role_overrides \
             WHERE role_id = ANY($1)",
        )
        .bind(&role_ids)
        .fetch_all(&mut *conn)
        .await?;
        for row in rows {
            let cid: Uuid = row.get("channel_id");
            role_overrides_by_channel
                .entry(cid)
                .or_default()
                .push(PermissionOverride {
                    allow: Permission::from_bits_truncate(row.get::<i64, _>("allow") as u64),
                    deny: Permission::from_bits_truncate(row.get::<i64, _>("deny") as u64),
                });
        }
    }

    let mut member_override_by_channel: HashMap<Uuid, PermissionOverride> = HashMap::new();
    if !caller_is_admin {
        let rows = sqlx::query(
            "SELECT channel_id, allow, deny \
             FROM channel_member_overrides \
             WHERE user_id = $1",
        )
        .bind(user_id.as_uuid())
        .fetch_all(&mut *conn)
        .await?;
        for row in rows {
            member_override_by_channel.insert(
                row.get("channel_id"),
                PermissionOverride {
                    allow: Permission::from_bits_truncate(row.get::<i64, _>("allow") as u64),
                    deny: Permission::from_bits_truncate(row.get::<i64, _>("deny") as u64),
                },
            );
        }
    }

    let channel_rows = sqlx::query(
        "SELECT c.id, c.category_id, c.kind::text AS kind, c.slug, c.name, c.topic, c.position, \
                c.is_encrypted_default, c.storage_quota_bytes, c.slowmode_secs, c.archived_at, \
                c.created_by, c.created_at, \
                (cm.user_id IS NOT NULL) AS is_member \
         FROM channels c \
         LEFT JOIN channel_members cm \
           ON cm.channel_id = c.id AND cm.user_id = $1 \
         ORDER BY c.position ASC, c.created_at ASC, c.id ASC",
    )
    .bind(user_id.as_uuid())
    .fetch_all(&mut *conn)
    .await?;

    let mut results = Vec::with_capacity(channel_rows.len());
    for row in &channel_rows {
        let ch = row_to_channel(row)?;
        let is_member: bool = row.get("is_member");
        let ch_uuid = ch.id.as_uuid();
        let role_ovs = role_overrides_by_channel
            .get(&ch_uuid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let member_ov = member_override_by_channel.get(&ch_uuid).copied();
        let effective = resolve_permissions(caller_is_admin, &base_roles, role_ovs, member_ov);
        results.push((ch, is_member, caller_is_admin, effective));
    }
    Ok(results)
}

pub async fn list_channels(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<ChannelDto>>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let all = list_channels_with_access(&mut conn, auth.user_id).await?;
    let visible = all
        .into_iter()
        .filter_map(|(ch, is_member, caller_is_admin, effective)| {
            if can_view_channel(ch.kind, is_member, caller_is_admin, effective) {
                Some(ch)
            } else {
                None
            }
        })
        .collect();
    Ok(Json(visible))
}

pub async fn create_channel(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    body: Bytes,
) -> Result<(StatusCode, Json<ChannelDto>), ServerError> {
    // Reject callers lacking any channel-creation capability before parsing JSON.
    let pre_perms = workspace_permissions(&state.pool, auth.user_id).await?;
    if !pre_perms.intersects(
        Permission::CREATE_PUBLIC_CHANNELS
            | Permission::CREATE_PRIVATE_CHANNELS
            | Permission::MANAGE_CHANNELS,
    ) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    let req: CreateChannelRequest = parse_required_json(&body, "create channel")?;
    let required_perm = match req.kind {
        ChannelKind::PublicText | ChannelKind::VoiceStub => Permission::CREATE_PUBLIC_CHANNELS,
        ChannelKind::PrivateText => Permission::CREATE_PRIVATE_CHANNELS,
        ChannelKind::Dm | ChannelKind::GroupDm => {
            return Err(ServerError::Validation(
                "use POST /api/v1/dms to create direct messages".to_string(),
            ));
        }
    };

    if !pre_perms.contains(required_perm) && !pre_perms.contains(Permission::MANAGE_CHANNELS) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    let name = validate_trimmed_name(&req.name, MAX_CHANNEL_NAME_CHARS, "channel name")?;
    let slug = match req.slug {
        Some(raw) => {
            validate_channel_slug(&raw).map_err(|err| ServerError::Validation(err.to_string()))?;
            Some(raw)
        }
        None => None,
    };
    let topic = normalize_topic(req.topic)?;
    let position = req.position.unwrap_or(0);
    let slowmode_secs = validate_slowmode(req.slowmode_secs.unwrap_or(0))?;

    let mut seen = HashSet::new();
    seen.insert(auth.user_id.as_uuid());
    let mut extra_member_uuids = Vec::new();
    for uid in req.member_ids {
        let raw = uid.as_uuid();
        if seen.insert(raw) {
            extra_member_uuids.push(raw);
        }
    }

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let caller_perms = workspace_permissions(&mut *tx, auth.user_id).await?;
    if !caller_perms.contains(required_perm) && !caller_perms.contains(Permission::MANAGE_CHANNELS)
    {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    if let Some(category_id) = req.category_id {
        ensure_category_exists(&mut tx, category_id).await?;
    }

    if !extra_member_uuids.is_empty() {
        let found = fetch_active_usernames(&mut tx, &extra_member_uuids).await?;
        if found.len() != extra_member_uuids.len() {
            return Err(ServerError::NotFound(
                "one or more users not found".to_string(),
            ));
        }
    }

    let channel_uuid = Uuid::now_v7();
    let kind_sql = channel_kind_str(req.kind);
    let insert_sql = format!(
        "INSERT INTO channels (id, category_id, kind, slug, name, topic, position, slowmode_secs, created_by) \
         VALUES ($1, $2, $3::channel_kind, $4, $5, $6, $7, $8, $9) \
         RETURNING {CHANNEL_SELECT_COLS}"
    );
    let row = sqlx::query(&insert_sql)
        .bind(channel_uuid)
        .bind(req.category_id.map(|id| id.as_uuid()))
        .bind(kind_sql)
        .bind(&slug)
        .bind(&name)
        .bind(&topic)
        .bind(position)
        .bind(slowmode_secs)
        .bind(auth.user_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| {
            if is_unique_violation(&err) {
                ServerError::Conflict("channel slug already exists".to_string())
            } else {
                ServerError::Database(err)
            }
        })?;

    let dto = row_to_channel(&row)?;

    sqlx::query("INSERT INTO channel_members (channel_id, user_id) VALUES ($1, $2)")
        .bind(channel_uuid)
        .bind(auth.user_id.as_uuid())
        .execute(&mut *tx)
        .await?;

    for member_uuid in &extra_member_uuids {
        sqlx::query(
            "INSERT INTO channel_members (channel_id, user_id) VALUES ($1, $2) \
             ON CONFLICT (channel_id, user_id) DO NOTHING",
        )
        .bind(channel_uuid)
        .bind(member_uuid)
        .execute(&mut *tx)
        .await?;
    }

    let (scope, scope_id) = channel_event_scope(dto.kind, channel_uuid);
    let created_event = append_channel_frame(
        &mut tx,
        Some(dto.id),
        Some(dto.id),
        scope,
        scope_id,
        "channel_created",
        &ServerFrame::ChannelCreated {
            channel: dto.clone(),
        },
    )
    .await?;

    // Omit private channel name, slug, and member list from audit metadata so
    // non-member Moderators with VIEW_AUDIT_LOG cannot infer private channel details.
    let audit_metadata = if dto.kind == ChannelKind::PrivateText {
        serde_json::json!({ "kind": kind_sql })
    } else {
        serde_json::json!({
            "kind": kind_sql,
            "slug": slug,
            "category_id": req.category_id.map(|id| id.to_string()),
        })
    };

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "channel.created",
        "channel",
        Some(channel_uuid.to_string()),
        audit_metadata,
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    state.event_hub.publish(created_event);
    Ok((StatusCode::CREATED, Json(dto)))
}

pub async fn get_channel(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(channel_id): Path<ChannelId>,
) -> Result<Json<ChannelDto>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    Ok(Json(access.channel))
}

pub async fn update_channel(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(channel_id): Path<ChannelId>,
    body: Bytes,
) -> Result<Json<ChannelDto>, ServerError> {
    // Check visibility and authorization before JSON parsing.
    let mut conn = state.pool.acquire().await?;
    let pre = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    drop(conn);
    authorize_channel_update(&pre, auth.user_id)?;

    let req: UpdateChannelRequest = parse_required_json(&body, "update channel")?;
    let new_name = match req.name.as_deref() {
        Some(raw) => Some(validate_trimmed_name(
            raw,
            MAX_CHANNEL_NAME_CHARS,
            "channel name",
        )?),
        None => None,
    };
    let new_slug: Option<Option<String>> = match req.slug {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => {
            validate_channel_slug(&raw).map_err(|err| ServerError::Validation(err.to_string()))?;
            Some(Some(raw))
        }
    };
    let new_topic: Option<Option<String>> = match req.topic {
        None => None,
        Some(inner) => Some(normalize_topic(inner)?),
    };
    let new_slowmode = match req.slowmode_secs {
        Some(secs) => Some(validate_slowmode(secs)?),
        None => None,
    };

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, true).await?;
    authorize_channel_update(&access, auth.user_id)?;

    if access.channel.kind == ChannelKind::GroupDm
        && (req.category_id.is_some()
            || new_slug.is_some()
            || req.position.is_some()
            || new_slowmode.is_some()
            || req.archived.is_some())
    {
        return Err(ServerError::Validation(
            "only name and topic can be updated on a group DM".to_string(),
        ));
    }

    if let Some(Some(category_id)) = req.category_id {
        ensure_category_exists(&mut tx, category_id).await?;
    }

    let category_id: Option<Uuid> = match req.category_id {
        None => access.channel.category_id.map(|id| id.as_uuid()),
        Some(None) => None,
        Some(Some(cid)) => Some(cid.as_uuid()),
    };
    let name = new_name.unwrap_or(access.channel.name);
    let slug: Option<String> = new_slug.unwrap_or(access.channel.slug);
    let topic: Option<String> = new_topic.unwrap_or(access.channel.topic);
    let position = req.position.unwrap_or(access.channel.position);
    let slowmode_secs = new_slowmode.unwrap_or(access.channel.slowmode_secs);
    let archived_at: Option<OffsetDateTime> = match req.archived {
        None => access.channel.archived_at,
        Some(true) => Some(access.channel.archived_at.unwrap_or_else(OffsetDateTime::now_utc)),
        Some(false) => None,
    };

    let update_sql = format!(
        "UPDATE channels \
         SET category_id = $1, name = $2, slug = $3, topic = $4, position = $5, \
             slowmode_secs = $6, archived_at = $7 \
         WHERE id = $8 \
         RETURNING {CHANNEL_SELECT_COLS}"
    );
    let row = sqlx::query(&update_sql)
        .bind(category_id)
        .bind(&name)
        .bind(&slug)
        .bind(&topic)
        .bind(position)
        .bind(slowmode_secs)
        .bind(archived_at)
        .bind(channel_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| {
            if is_unique_violation(&err) {
                ServerError::Conflict("channel slug already exists".to_string())
            } else {
                ServerError::Database(err)
            }
        })?;

    let dto = row_to_channel(&row)?;
    let (scope, scope_id) = channel_event_scope(dto.kind, channel_id.as_uuid());
    let updated_event = append_channel_frame(
        &mut tx,
        Some(dto.id),
        Some(dto.id),
        scope,
        scope_id,
        "channel_updated",
        &ServerFrame::ChannelUpdated {
            channel: dto.clone(),
        },
    )
    .await?;

    if dto.kind != ChannelKind::GroupDm {
        let metadata = if dto.kind == ChannelKind::PrivateText {
            serde_json::json!({
                "kind": channel_kind_str(dto.kind),
                "archived": dto.archived_at.is_some(),
            })
        } else {
            serde_json::json!({
                "kind": channel_kind_str(dto.kind),
                "slug": dto.slug,
                "category_id": dto.category_id.map(|id| id.to_string()),
                "archived": dto.archived_at.is_some(),
            })
        };
        record_audit(
            &mut *tx,
            Some(auth.user_id),
            "channel.updated",
            "channel",
            Some(channel_id.to_string()),
            metadata,
            ip_addr,
            Some(auth.device_id),
        )
        .await?;
    }

    tx.commit().await?;
    state.event_hub.publish(updated_event);
    Ok(Json(dto))
}

fn authorize_channel_update(access: &ChannelAccess, caller_id: UserId) -> Result<(), ServerError> {
    match access.channel.kind {
        ChannelKind::Dm => Err(ServerError::Forbidden(
            "cannot update a 1:1 DM".to_string(),
        )),
        ChannelKind::GroupDm => {
            if access.channel.created_by == caller_id {
                Ok(())
            } else {
                Err(ServerError::Forbidden(
                    "only the group DM host can update it".to_string(),
                ))
            }
        }
        ChannelKind::PublicText | ChannelKind::PrivateText | ChannelKind::VoiceStub => {
            if access.effective_perms.contains(Permission::MANAGE_CHANNELS) {
                Ok(())
            } else {
                Err(ServerError::Forbidden(
                    "insufficient permissions".to_string(),
                ))
            }
        }
    }
}

pub async fn delete_channel(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(channel_id): Path<ChannelId>,
) -> Result<StatusCode, ServerError> {
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, true).await?;

    match access.channel.kind {
        ChannelKind::Dm | ChannelKind::GroupDm => {
            return Err(ServerError::Forbidden(
                "cannot delete a direct message channel".to_string(),
            ));
        }
        ChannelKind::PublicText | ChannelKind::PrivateText | ChannelKind::VoiceStub => {
            if !access.effective_perms.contains(Permission::MANAGE_CHANNELS) {
                return Err(ServerError::Forbidden(
                    "insufficient permissions".to_string(),
                ));
            }
        }
    }

    let deleted_events = match access.channel.kind {
        ChannelKind::PrivateText | ChannelKind::Dm | ChannelKind::GroupDm => {
            let member_ids: Vec<Uuid> =
                sqlx::query_scalar("SELECT user_id FROM channel_members WHERE channel_id = $1")
                    .bind(channel_id.as_uuid())
                    .fetch_all(&mut *tx)
                    .await?;

            sqlx::query("DELETE FROM channels WHERE id = $1")
                .bind(channel_id.as_uuid())
                .execute(&mut *tx)
                .await?;

            // Store NULL in event_log.channel_id so the FK (ON DELETE CASCADE) does not
            // wipe out the channel_deleted record itself. Emit per-user events using the
            // snapshotted membership because the channel row is now gone.
            let mut events = Vec::with_capacity(member_ids.len());
            for member_id in member_ids {
                events.push(
                    append_channel_frame(
                        &mut tx,
                        None,
                        Some(channel_id),
                        "user",
                        Some(member_id),
                        "channel_deleted",
                        &ServerFrame::ChannelDeleted { channel_id },
                    )
                    .await?,
                );
            }
            events
        }
        ChannelKind::PublicText | ChannelKind::VoiceStub => {
            sqlx::query("DELETE FROM channels WHERE id = $1")
                .bind(channel_id.as_uuid())
                .execute(&mut *tx)
                .await?;

            // Store NULL in event_log.channel_id so the FK (ON DELETE CASCADE) does not
            // wipe out the channel_deleted record itself.
            let (scope, scope_id) = channel_event_scope(access.channel.kind, channel_id.as_uuid());
            vec![
                append_channel_frame(
                    &mut tx,
                    None,
                    Some(channel_id),
                    scope,
                    scope_id,
                    "channel_deleted",
                    &ServerFrame::ChannelDeleted { channel_id },
                )
                .await?,
            ]
        }
    };

    let metadata = if access.channel.kind == ChannelKind::PrivateText {
        serde_json::json!({ "kind": channel_kind_str(access.channel.kind) })
    } else {
        serde_json::json!({
            "kind": channel_kind_str(access.channel.kind),
            "slug": access.channel.slug,
        })
    };
    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "channel.deleted",
        "channel",
        Some(channel_id.to_string()),
        metadata,
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    for deleted_event in deleted_events {
        state.event_hub.publish(deleted_event);
    }
    Ok(StatusCode::NO_CONTENT)
}

// --- Membership ---

pub async fn join_channel(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(channel_id): Path<ChannelId>,
) -> Result<Json<ChannelMemberDto>, ServerError> {
    let mut tx = state.pool.begin().await?;
    let _access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;

    let inserted = sqlx::query(
        "INSERT INTO channel_members (channel_id, user_id) \
         VALUES ($1, $2) \
         ON CONFLICT (channel_id, user_id) DO NOTHING \
         RETURNING channel_id, user_id, joined_at, notify_level::text AS notify_level, muted_until",
    )
    .bind(channel_id.as_uuid())
    .bind(auth.user_id.as_uuid())
    .fetch_optional(&mut *tx)
    .await?;

    let (dto, event) = match inserted {
        Some(row) => {
            let member = row_to_channel_member(&row)?;
            let ev = append_channel_frame(
                &mut tx,
                Some(channel_id),
                Some(channel_id),
                "channel",
                Some(channel_id.as_uuid()),
                "member_joined",
                &ServerFrame::MemberJoined {
                    channel_id,
                    user_id: auth.user_id,
                },
            )
            .await?;
            (member, Some(ev))
        }
        None => {
            let existing = sqlx::query(
                "SELECT channel_id, user_id, joined_at, notify_level::text AS notify_level, muted_until \
                 FROM channel_members \
                 WHERE channel_id = $1 AND user_id = $2",
            )
            .bind(channel_id.as_uuid())
            .bind(auth.user_id.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            (row_to_channel_member(&existing)?, None)
        }
    };

    tx.commit().await?;
    if let Some(ev) = event {
        state.event_hub.publish(ev);
    }
    Ok(Json(dto))
}

pub async fn leave_channel(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(channel_id): Path<ChannelId>,
) -> Result<StatusCode, ServerError> {
    let mut tx = state.pool.begin().await?;
    let _access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;

    let deleted = sqlx::query(
        "DELETE FROM channel_members WHERE channel_id = $1 AND user_id = $2",
    )
    .bind(channel_id.as_uuid())
    .bind(auth.user_id.as_uuid())
    .execute(&mut *tx)
    .await?;

    if deleted.rows_affected() == 0 {
        return Err(ServerError::NotFound("channel membership not found".to_string()));
    }

    let event = append_channel_frame(
        &mut tx,
        Some(channel_id),
        Some(channel_id),
        "channel",
        Some(channel_id.as_uuid()),
        "member_left",
        &ServerFrame::MemberLeft {
            channel_id,
            user_id: auth.user_id,
        },
    )
    .await?;

    tx.commit().await?;
    state.event_hub.publish(event);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_channel_member(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((channel_id, target_user_id)): Path<(ChannelId, UserId)>,
) -> Result<Json<ChannelMemberDto>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let _access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;

    let row = sqlx::query(
        "SELECT channel_id, user_id, joined_at, notify_level::text AS notify_level, muted_until \
         FROM channel_members \
         WHERE channel_id = $1 AND user_id = $2",
    )
    .bind(channel_id.as_uuid())
    .bind(target_user_id.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("channel membership not found".to_string()))?;

    Ok(Json(row_to_channel_member(&row)?))
}

pub async fn upsert_channel_member(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((channel_id, target_user_id)): Path<(ChannelId, UserId)>,
    body: Bytes,
) -> Result<Json<ChannelMemberDto>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let pre = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    drop(conn);

    let is_self = target_user_id == auth.user_id;
    if !is_self && !can_manage_other_members(&pre, auth.user_id) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    let req: UpdateChannelMemberRequest = parse_optional_json(&body, "channel member")?;

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;

    if !is_self && !can_manage_other_members(&access, auth.user_id) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    if !is_self {
        let active_target = fetch_active_usernames(&mut tx, &[target_user_id.as_uuid()]).await?;
        if active_target.is_empty() {
            return Err(ServerError::NotFound("user not found".to_string()));
        }
        if access.channel.kind == ChannelKind::GroupDm
            && is_guest_restricted(&mut tx, auth.user_id).await?
            && !shares_channel_with(&mut tx, auth.user_id.as_uuid(), target_user_id.as_uuid())
                .await?
        {
            return Err(ServerError::Forbidden(
                "guests cannot initiate direct messages with users outside shared channels"
                    .to_string(),
            ));
        }
    }

    let inserted = sqlx::query(
        "INSERT INTO channel_members (channel_id, user_id) \
         VALUES ($1, $2) \
         ON CONFLICT (channel_id, user_id) DO NOTHING \
         RETURNING channel_id, user_id, joined_at, notify_level::text AS notify_level, muted_until",
    )
    .bind(channel_id.as_uuid())
    .bind(target_user_id.as_uuid())
    .fetch_optional(&mut *tx)
    .await?;

    let joined_event = if inserted.is_some() {
        Some(
            append_channel_frame(
                &mut tx,
                Some(channel_id),
                Some(channel_id),
                "channel",
                Some(channel_id.as_uuid()),
                "member_joined",
                &ServerFrame::MemberJoined {
                    channel_id,
                    user_id: target_user_id,
                },
            )
            .await?,
        )
    } else {
        None
    };

    // Only allow a member to update their own notification preferences.
    let dto = if is_self && (req.notify_level.is_some() || req.muted_until.is_some()) {
        let current = sqlx::query(
            "SELECT notify_level::text AS notify_level, muted_until \
             FROM channel_members \
             WHERE channel_id = $1 AND user_id = $2 \
             FOR UPDATE",
        )
        .bind(channel_id.as_uuid())
        .bind(target_user_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;

        let notify_level_sql = match req.notify_level {
            Some(level) => notify_level_str(level).to_string(),
            None => current.get("notify_level"),
        };
        let muted_until: Option<OffsetDateTime> = req
            .muted_until
            .unwrap_or_else(|| current.get("muted_until"));

        let updated = sqlx::query(
            "UPDATE channel_members \
             SET notify_level = $1::notify_level, muted_until = $2 \
             WHERE channel_id = $3 AND user_id = $4 \
             RETURNING channel_id, user_id, joined_at, notify_level::text AS notify_level, muted_until",
        )
        .bind(&notify_level_sql)
        .bind(muted_until)
        .bind(channel_id.as_uuid())
        .bind(target_user_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        row_to_channel_member(&updated)?
    } else if let Some(row) = inserted {
        row_to_channel_member(&row)?
    } else {
        let existing = sqlx::query(
            "SELECT channel_id, user_id, joined_at, notify_level::text AS notify_level, muted_until \
             FROM channel_members \
             WHERE channel_id = $1 AND user_id = $2",
        )
        .bind(channel_id.as_uuid())
        .bind(target_user_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        row_to_channel_member(&existing)?
    };

    tx.commit().await?;
    if let Some(ev) = joined_event {
        state.event_hub.publish(ev);
    }
    Ok(Json(dto))
}

pub async fn remove_channel_member(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((channel_id, target_user_id)): Path<(ChannelId, UserId)>,
) -> Result<StatusCode, ServerError> {
    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;

    let is_self = target_user_id == auth.user_id;
    if !is_self && !can_manage_other_members(&access, auth.user_id) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    let deleted = sqlx::query(
        "DELETE FROM channel_members WHERE channel_id = $1 AND user_id = $2",
    )
    .bind(channel_id.as_uuid())
    .bind(target_user_id.as_uuid())
    .execute(&mut *tx)
    .await?;

    if deleted.rows_affected() == 0 {
        return Err(ServerError::NotFound(
            "channel membership not found".to_string(),
        ));
    }

    let event = append_channel_frame(
        &mut tx,
        Some(channel_id),
        Some(channel_id),
        "channel",
        Some(channel_id.as_uuid()),
        "member_left",
        &ServerFrame::MemberLeft {
            channel_id,
            user_id: target_user_id,
        },
    )
    .await?;

    tx.commit().await?;
    state.event_hub.publish(event);
    Ok(StatusCode::NO_CONTENT)
}

// --- Channel Overrides ---

async fn is_guest_restricted(
    conn: &mut PgConnection,
    user_id: UserId,
) -> Result<bool, ServerError> {
    let (caller_perms, caller_is_admin) =
        workspace_permissions_and_admin(&mut *conn, user_id).await?;
    Ok(!caller_is_admin
        && !caller_perms.intersects(
            Permission::CREATE_PUBLIC_CHANNELS | Permission::CREATE_PRIVATE_CHANNELS,
        ))
}

async fn caller_role_bounds(
    conn: &mut PgConnection,
    caller_id: UserId,
) -> Result<(Permission, i32), ServerError> {
    let row = sqlx::query(
        "SELECT \
             COALESCE(BIT_OR(r.permissions), 0::bigint) AS permissions, \
             MAX(r.position) AS max_position \
         FROM role_assignments ra \
         JOIN roles r ON r.id = ra.role_id \
         WHERE ra.user_id = $1",
    )
    .bind(caller_id.as_uuid())
    .fetch_one(&mut *conn)
    .await?;

    let bits: i64 = row.get("permissions");
    let max_pos: Option<i32> = row.get("max_position");
    Ok((
        Permission::from_bits_truncate(bits as u64),
        max_pos.unwrap_or(i32::MIN),
    ))
}

fn role_exceeds_caller(
    role_name: &str,
    role_perms: Permission,
    role_pos: i32,
    caller_ws_perms: Permission,
    caller_max_pos: i32,
) -> bool {
    role_name == "Admin" || !caller_ws_perms.contains(role_perms) || role_pos >= caller_max_pos
}

fn authorize_override_mutation(
    access: &ChannelAccess,
    req_override: Option<SetPermissionOverrideRequest>,
) -> Result<(), ServerError> {
    if matches!(access.channel.kind, ChannelKind::Dm | ChannelKind::GroupDm) {
        return Err(ServerError::Forbidden(
            "permission overrides are not allowed on direct messages".to_string(),
        ));
    }
    if !access.effective_perms.contains(Permission::MANAGE_CHANNELS) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    if let Some(req) = req_override {
        if !access.caller_is_admin {
            if !access.effective_perms.contains(req.allow) {
                return Err(ServerError::Forbidden(
                    "cannot grant permissions exceeding your own".to_string(),
                ));
            }
            if !access.effective_perms.contains(req.deny) {
                return Err(ServerError::Forbidden(
                    "cannot deny permissions exceeding your own".to_string(),
                ));
            }
        }
    }
    Ok(())
}

pub async fn set_role_override(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path((channel_id, role_id)): Path<(ChannelId, RoleId)>,
    body: Bytes,
) -> Result<Json<ChannelRoleOverrideDto>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let pre = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    drop(conn);
    authorize_override_mutation(&pre, None)?;

    let req: SetPermissionOverrideRequest = parse_required_json(&body, "role override")?;

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;
    authorize_override_mutation(&access, Some(req))?;

    let role_row = sqlx::query("SELECT name, permissions, position FROM roles WHERE id = $1")
        .bind(role_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::NotFound("role not found".to_string()))?;

    if !access.caller_is_admin {
        let (caller_ws_perms, caller_max_pos) = caller_role_bounds(&mut tx, auth.user_id).await?;
        let role_name: String = role_row.get("name");
        let role_perms = Permission::from_bits_truncate(role_row.get::<i64, _>("permissions") as u64);
        let role_pos: i32 = role_row.get("position");
        if role_exceeds_caller(&role_name, role_perms, role_pos, caller_ws_perms, caller_max_pos) {
            return Err(ServerError::Forbidden(
                "cannot modify overrides for a role at or above your privilege level".to_string(),
            ));
        }
    }

    sqlx::query(
        "INSERT INTO channel_role_overrides (channel_id, role_id, allow, deny) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (channel_id, role_id) \
         DO UPDATE SET allow = EXCLUDED.allow, deny = EXCLUDED.deny",
    )
    .bind(channel_id.as_uuid())
    .bind(role_id.as_uuid())
    .bind(req.allow.bits() as i64)
    .bind(req.deny.bits() as i64)
    .execute(&mut *tx)
    .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "channel.role_override_updated",
        "channel",
        Some(channel_id.to_string()),
        serde_json::json!({
            "role_id": role_id.to_string(),
            "allow": req.allow.bits(),
            "deny": req.deny.bits(),
        }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(Json(ChannelRoleOverrideDto {
        channel_id,
        role_id,
        allow: req.allow,
        deny: req.deny,
    }))
}

pub async fn set_member_override(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path((channel_id, target_user_id)): Path<(ChannelId, UserId)>,
    body: Bytes,
) -> Result<Json<ChannelMemberOverrideDto>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let pre = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    drop(conn);
    authorize_override_mutation(&pre, None)?;

    let req: SetPermissionOverrideRequest = parse_required_json(&body, "member override")?;

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;
    authorize_override_mutation(&access, Some(req))?;

    let user_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = $1)")
        .bind(target_user_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
    if !user_exists {
        return Err(ServerError::NotFound("user not found".to_string()));
    }

    if !access.caller_is_admin {
        let (caller_ws_perms, caller_max_pos) = caller_role_bounds(&mut tx, auth.user_id).await?;
        let target_roles = sqlx::query(
            "SELECT r.name, r.permissions, r.position \
             FROM role_assignments ra \
             JOIN roles r ON r.id = ra.role_id \
             WHERE ra.user_id = $1",
        )
        .bind(target_user_id.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        for row in target_roles {
            let role_name: String = row.get("name");
            let role_perms = Permission::from_bits_truncate(row.get::<i64, _>("permissions") as u64);
            let role_pos: i32 = row.get("position");
            if role_exceeds_caller(
                &role_name,
                role_perms,
                role_pos,
                caller_ws_perms,
                caller_max_pos,
            ) {
                return Err(ServerError::Forbidden(
                    "cannot modify overrides for a user at or above your privilege level"
                        .to_string(),
                ));
            }
        }
    }

    sqlx::query(
        "INSERT INTO channel_member_overrides (channel_id, user_id, allow, deny) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (channel_id, user_id) \
         DO UPDATE SET allow = EXCLUDED.allow, deny = EXCLUDED.deny",
    )
    .bind(channel_id.as_uuid())
    .bind(target_user_id.as_uuid())
    .bind(req.allow.bits() as i64)
    .bind(req.deny.bits() as i64)
    .execute(&mut *tx)
    .await?;

    let metadata = if access.channel.kind == ChannelKind::PrivateText {
        serde_json::json!({ "kind": channel_kind_str(access.channel.kind) })
    } else {
        serde_json::json!({
            "user_id": target_user_id.to_string(),
            "allow": req.allow.bits(),
            "deny": req.deny.bits(),
        })
    };
    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "channel.member_override_updated",
        "channel",
        Some(channel_id.to_string()),
        metadata,
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(Json(ChannelMemberOverrideDto {
        channel_id,
        user_id: target_user_id,
        allow: req.allow,
        deny: req.deny,
    }))
}

// --- Direct Messages & Group DMs ---

pub async fn create_dm(
    State(state): State<AppState>,
    auth: AuthUser,
    body: Bytes,
) -> Result<(StatusCode, Json<ChannelDto>), ServerError> {
    let req: CreateDmRequest = parse_required_json(&body, "create dm")?;

    let caller_uuid = auth.user_id.as_uuid();
    let mut seen = HashSet::new();
    seen.insert(caller_uuid);
    let mut recipient_uuids = Vec::with_capacity(req.recipient_ids.len());
    for uid in req.recipient_ids {
        let raw = uid.as_uuid();
        if seen.insert(raw) {
            recipient_uuids.push(raw);
        }
    }
    if recipient_uuids.is_empty() {
        return Err(ServerError::Validation(
            "at least one other recipient is required".to_string(),
        ));
    }

    let explicit_name = match req.name.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(validate_trimmed_name(
                    trimmed,
                    MAX_CHANNEL_NAME_CHARS,
                    "DM name",
                )?)
            }
        }
        None => None,
    };

    let mut tx = state.pool.begin().await?;
    lock_admin_guard(&mut tx).await?;

    // Guests (users without channel creation perms) cannot initiate DMs with
    // users who do not share at least one channel membership with them.
    // Check this before querying active usernames so nonexistent, inactive, and
    // active non-shared targets all return 403 uniformly.
    if is_guest_restricted(&mut tx, auth.user_id).await? {
        for uid in &recipient_uuids {
            if !shares_channel_with(&mut tx, caller_uuid, *uid).await? {
                return Err(ServerError::Forbidden(
                    "guests cannot initiate direct messages with users outside shared channels"
                        .to_string(),
                ));
            }
        }
    }

    let mut all_user_uuids = Vec::with_capacity(recipient_uuids.len() + 1);
    all_user_uuids.push(caller_uuid);
    all_user_uuids.extend_from_slice(&recipient_uuids);
    let usernames = fetch_active_usernames(&mut tx, &all_user_uuids).await?;
    for uid in &recipient_uuids {
        if !usernames.contains_key(uid) {
            return Err(ServerError::NotFound(
                "one or more recipients not found".to_string(),
            ));
        }
    }

    if recipient_uuids.len() == 1 {
        let other_uuid = recipient_uuids[0];
        let pair_key = dm_pair_key(caller_uuid, other_uuid);
        let mut pair_names = [
            usernames.get(&caller_uuid).cloned().unwrap_or_default(),
            usernames.get(&other_uuid).cloned().unwrap_or_default(),
        ];
        pair_names.sort();
        let name = explicit_name.unwrap_or_else(|| build_dm_default_name(&pair_names));

        let insert_sql = format!(
            "INSERT INTO channels (id, kind, name, position, dm_pair_key, created_by) \
             VALUES ($1, 'dm', $2, 0, $3, $4) \
             ON CONFLICT (dm_pair_key) WHERE dm_pair_key IS NOT NULL DO NOTHING \
             RETURNING {CHANNEL_SELECT_COLS}"
        );
        let inserted = sqlx::query(&insert_sql)
            .bind(Uuid::now_v7())
            .bind(&name)
            .bind(&pair_key)
            .bind(caller_uuid)
            .fetch_optional(&mut *tx)
            .await?;

        let (dto, created) = match inserted {
            Some(row) => (row_to_channel(&row)?, true),
            None => {
                let select_sql =
                    format!("SELECT {CHANNEL_SELECT_COLS} FROM channels WHERE dm_pair_key = $1");
                let existing = sqlx::query(&select_sql)
                    .bind(&pair_key)
                    .fetch_one(&mut *tx)
                    .await?;
                (row_to_channel(&existing)?, false)
            }
        };

        let mut joined_events = Vec::new();
        for member_uuid in [caller_uuid, other_uuid] {
            let readded: Option<Uuid> = sqlx::query_scalar(
                "INSERT INTO channel_members (channel_id, user_id) VALUES ($1, $2) \
                 ON CONFLICT (channel_id, user_id) DO NOTHING \
                 RETURNING user_id",
            )
            .bind(dto.id.as_uuid())
            .bind(member_uuid)
            .fetch_optional(&mut *tx)
            .await?;

            if !created {
                if let Some(joined_uuid) = readded {
                    joined_events.push(
                        append_channel_frame(
                            &mut tx,
                            Some(dto.id),
                            Some(dto.id),
                            "channel",
                            Some(dto.id.as_uuid()),
                            "member_joined",
                            &ServerFrame::MemberJoined {
                                channel_id: dto.id,
                                user_id: UserId::from_uuid(joined_uuid),
                            },
                        )
                        .await?,
                    );
                }
            }
        }

        let created_event = if created {
            Some(
                append_channel_frame(
                    &mut tx,
                    Some(dto.id),
                    Some(dto.id),
                    "channel",
                    Some(dto.id.as_uuid()),
                    "channel_created",
                    &ServerFrame::ChannelCreated {
                        channel: dto.clone(),
                    },
                )
                .await?,
            )
        } else {
            None
        };

        tx.commit().await?;
        if let Some(ev) = created_event {
            state.event_hub.publish(ev);
        }
        for ev in joined_events {
            state.event_hub.publish(ev);
        }
        let status = if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        Ok((status, Json(dto)))
    } else {
        let mut names: Vec<String> = all_user_uuids
            .iter()
            .filter_map(|uid| usernames.get(uid).cloned())
            .collect();
        names.sort();
        let name = explicit_name.unwrap_or_else(|| build_dm_default_name(&names));

        let channel_uuid = Uuid::now_v7();
        let insert_sql = format!(
            "INSERT INTO channels (id, kind, name, position, dm_pair_key, created_by) \
             VALUES ($1, 'group_dm', $2, 0, NULL, $3) \
             RETURNING {CHANNEL_SELECT_COLS}"
        );
        let row = sqlx::query(&insert_sql)
            .bind(channel_uuid)
            .bind(&name)
            .bind(caller_uuid)
            .fetch_one(&mut *tx)
            .await?;

        let dto = row_to_channel(&row)?;
        for member_uuid in &all_user_uuids {
            sqlx::query(
                "INSERT INTO channel_members (channel_id, user_id) VALUES ($1, $2) \
                 ON CONFLICT (channel_id, user_id) DO NOTHING",
            )
            .bind(channel_uuid)
            .bind(member_uuid)
            .execute(&mut *tx)
            .await?;
        }

        let created_event = append_channel_frame(
            &mut tx,
            Some(dto.id),
            Some(dto.id),
            "channel",
            Some(channel_uuid),
            "channel_created",
            &ServerFrame::ChannelCreated {
                channel: dto.clone(),
            },
        )
        .await?;

        tx.commit().await?;
        state.event_hub.publish(created_event);
        Ok((StatusCode::CREATED, Json(dto)))
    }
}
