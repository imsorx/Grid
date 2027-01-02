use crate::auth::middleware::{AuthUser, ClientIp};
use crate::error::ServerError;
use crate::routes::channels::{
    append_channel_frame, channel_event_scope, load_channel_access, parse_required_json,
    require_channel_not_archived,
};
use crate::services::audit::record_audit;
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use grid_proto::{
    validate_message_body, AttachmentId, ChannelId, ChannelKind, CreateMessageRequest,
    EncryptionMode, MentionDto, MentionKind, MessageDto, MessageEditDto, MessageId, Page,
    PageQuery, Permission, PinDto, ReactionCountDto, ReadStateDto, ServerFrame, ThreadResponse,
    UpdateMessageRequest, UpdateReadStateRequest, UserId,
};
use serde::Deserialize;
use sqlx::{PgConnection, Row};
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;
use uuid::Uuid;

const DEFAULT_MESSAGES_PAGE_LIMIT: u32 = 50;
const MAX_MESSAGES_PAGE_LIMIT: u32 = 100;
const MAX_CLIENT_NONCE_LEN: usize = 128;
const MAX_EMOJI_CHARS: usize = 64;
const MAX_ATTACHMENTS_PER_MESSAGE: usize = 20;

pub(crate) const MESSAGE_SELECT_COLS: &str =
    "id, channel_id, author_id, thread_root_id, reply_to_id, encryption::text AS encryption, \
     body, ciphertext, encryption_meta, client_nonce, pinned_at, pinned_by, edited_at, \
     deleted_at, deleted_by, created_at";

pub(crate) const MESSAGE_SELECT_COLS_M: &str =
    "m.id, m.channel_id, m.author_id, m.thread_root_id, m.reply_to_id, \
     m.encryption::text AS encryption, m.body, m.ciphertext, m.encryption_meta, \
     m.client_nonce, m.pinned_at, m.pinned_by, m.edited_at, m.deleted_at, m.deleted_by, \
     m.created_at";

#[derive(Debug, Default, Deserialize)]
pub struct RemoveReactionQuery {
    #[serde(default)]
    pub user_id: Option<UserId>,
}

fn parse_encryption_mode(raw: &str) -> Result<EncryptionMode, ServerError> {
    match raw {
        "none" => Ok(EncryptionMode::None),
        "e2ee_v1" => Ok(EncryptionMode::E2eeV1),
        other => Err(ServerError::Internal(format!(
            "unknown encryption_mode in database: {other}"
        ))),
    }
}

fn encryption_mode_str(mode: EncryptionMode) -> &'static str {
    match mode {
        EncryptionMode::None => "none",
        EncryptionMode::E2eeV1 => "e2ee_v1",
    }
}

fn parse_mention_kind(raw: &str) -> Result<MentionKind, ServerError> {
    match raw {
        "user" => Ok(MentionKind::User),
        "channel" => Ok(MentionKind::Channel),
        "here" => Ok(MentionKind::Here),
        "role" => Ok(MentionKind::Role),
        other => Err(ServerError::Internal(format!(
            "unknown mention_kind in database: {other}"
        ))),
    }
}

fn validate_emoji(raw: &str) -> Result<String, ServerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_EMOJI_CHARS {
        return Err(ServerError::Validation(format!(
            "emoji must be 1-{MAX_EMOJI_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_client_nonce(raw: Option<String>) -> Result<Option<String>, ServerError> {
    match raw {
        None => Ok(None),
        Some(nonce) => {
            if nonce.trim().is_empty() || nonce.len() > MAX_CLIENT_NONCE_LEN {
                return Err(ServerError::Validation(format!(
                    "client_nonce must be non-empty and at most {MAX_CLIENT_NONCE_LEN} bytes"
                )));
            }
            Ok(Some(nonce))
        }
    }
}

async fn is_user_timed_out(conn: &mut PgConnection, user_id: UserId) -> Result<bool, ServerError> {
    let timed_out: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 \
             FROM ( \
                 SELECT action, expires_at \
                 FROM moderation_actions \
                 WHERE target_user_id = $1 \
                   AND action IN ('timeout', 'untimeout') \
                 ORDER BY created_at DESC, id DESC \
                 LIMIT 1 \
             ) latest \
             WHERE latest.action = 'timeout' \
               AND latest.expires_at > now() \
         )",
    )
    .bind(user_id.as_uuid())
    .fetch_one(&mut *conn)
    .await?;
    Ok(timed_out)
}

pub(crate) async fn require_not_timed_out(
    conn: &mut PgConnection,
    user_id: UserId,
) -> Result<(), ServerError> {
    if is_user_timed_out(conn, user_id).await? {
        return Err(ServerError::Forbidden(
            "user is currently timed out".to_string(),
        ));
    }
    Ok(())
}

async fn enforce_slowmode(
    conn: &mut PgConnection,
    channel_id: ChannelId,
    author_id: UserId,
    slowmode_secs: i32,
    effective_perms: Permission,
    client_nonce: Option<&str>,
) -> Result<(), ServerError> {
    if slowmode_secs <= 0 || effective_perms.contains(Permission::MANAGE_MESSAGES) {
        return Ok(());
    }

    // Serialize concurrent posts by the same user in the same slowmode channel.
    let lock_key = format!("slowmode:{channel_id}:{author_id}");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&lock_key)
        .execute(&mut *conn)
        .await?;

    // Do not block idempotent retries for an already-persisted client_nonce.
    if let Some(nonce) = client_nonce {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS ( \
                 SELECT 1 FROM messages \
                 WHERE channel_id = $1 AND author_id = $2 AND client_nonce = $3 \
             )",
        )
        .bind(channel_id.as_uuid())
        .bind(author_id.as_uuid())
        .bind(nonce)
        .fetch_one(&mut *conn)
        .await?;
        if exists {
            return Ok(());
        }
    }

    let remaining_secs: Option<i64> = sqlx::query_scalar(
        "SELECT CEIL($3::double precision - EXTRACT(EPOCH FROM (now() - created_at)))::bigint \
         FROM messages \
         WHERE channel_id = $1 AND author_id = $2 \
         ORDER BY created_at DESC, id DESC \
         LIMIT 1",
    )
    .bind(channel_id.as_uuid())
    .bind(author_id.as_uuid())
    .bind(f64::from(slowmode_secs))
    .fetch_optional(&mut *conn)
    .await?;

    if let Some(wait) = remaining_secs.filter(|&w| w > 0) {
        return Err(ServerError::RateLimited {
            message: format!("slowmode is active; retry in {wait}s"),
            retry_after_secs: wait as u64,
        });
    }

    Ok(())
}

struct ParsedMentions {
    usernames: Vec<String>,
    here: bool,
    channel: bool,
}

fn is_mention_boundary_prev(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => !(c.is_ascii_alphanumeric() || c == '_' || c == '-'),
    }
}

fn is_mention_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn parse_mentions(body: &str) -> ParsedMentions {
    let chars: Vec<char> = body.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut in_fence = false;
    let mut in_inline_code = false;

    let mut seen_usernames = HashSet::new();
    let mut usernames = Vec::new();
    let mut here = false;
    let mut channel = false;

    while i < len {
        // Toggle fenced code blocks (```).
        if !in_inline_code
            && i + 2 < len
            && chars[i] == '`'
            && chars[i + 1] == '`'
            && chars[i + 2] == '`'
        {
            in_fence = !in_fence;
            i += 3;
            continue;
        }
        // Toggle inline code spans (`) when outside fenced blocks.
        if !in_fence && chars[i] == '`' {
            in_inline_code = !in_inline_code;
            i += 1;
            continue;
        }
        if in_fence || in_inline_code {
            i += 1;
            continue;
        }

        if chars[i] == '@' {
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            if is_mention_boundary_prev(prev) {
                let start = i + 1;
                let mut end = start;
                while end < len && is_mention_token_char(chars[end]) {
                    end += 1;
                }
                if end > start {
                    let token: String = chars[start..end].iter().collect();
                    let lower = token.to_ascii_lowercase();
                    match lower.as_str() {
                        "here" => here = true,
                        "channel" => channel = true,
                        _ => {
                            if seen_usernames.insert(lower.clone()) {
                                usernames.push(lower);
                            }
                        }
                    }
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }

    ParsedMentions {
        usernames,
        here,
        channel,
    }
}

async fn resolve_and_insert_mentions(
    conn: &mut PgConnection,
    message_uuid: Uuid,
    channel_id: ChannelId,
    channel_kind: ChannelKind,
    effective_perms: Permission,
    body: &str,
) -> Result<(), ServerError> {
    let parsed = parse_mentions(body);
    let allow_everyone = effective_perms.contains(Permission::MENTION_EVERYONE);

    if allow_everyone && parsed.here {
        sqlx::query(
            "INSERT INTO mentions (id, message_id, kind, target_id) VALUES ($1, $2, 'here', NULL)",
        )
        .bind(Uuid::now_v7())
        .bind(message_uuid)
        .execute(&mut *conn)
        .await?;
    }

    if allow_everyone && parsed.channel {
        sqlx::query(
            "INSERT INTO mentions (id, message_id, kind, target_id) VALUES ($1, $2, 'channel', NULL)",
        )
        .bind(Uuid::now_v7())
        .bind(message_uuid)
        .execute(&mut *conn)
        .await?;
    }

    if !parsed.usernames.is_empty() {
        let matched_ids: Vec<Uuid> = match channel_kind {
            ChannelKind::PrivateText | ChannelKind::Dm | ChannelKind::GroupDm => {
                sqlx::query_scalar(
                    "SELECT u.id \
                     FROM users u \
                     JOIN channel_members cm ON cm.user_id = u.id AND cm.channel_id = $2 \
                     WHERE u.username = ANY($1::text[]::citext[]) \
                       AND u.account_state = 'active'",
                )
                .bind(&parsed.usernames)
                .bind(channel_id.as_uuid())
                .fetch_all(&mut *conn)
                .await?
            }
            ChannelKind::PublicText | ChannelKind::VoiceStub => {
                sqlx::query_scalar(
                    "SELECT u.id \
                     FROM users u \
                     WHERE u.username = ANY($1::text[]::citext[]) \
                       AND u.account_state = 'active'",
                )
                .bind(&parsed.usernames)
                .fetch_all(&mut *conn)
                .await?
            }
        };

        let mut inserted = HashSet::with_capacity(matched_ids.len());
        for uid in matched_ids {
            if inserted.insert(uid) {
                sqlx::query(
                    "INSERT INTO mentions (id, message_id, kind, target_id) \
                     VALUES ($1, $2, 'user', $3)",
                )
                .bind(Uuid::now_v7())
                .bind(message_uuid)
                .bind(uid)
                .execute(&mut *conn)
                .await?;
            }
        }
    }

    Ok(())
}

pub(crate) async fn hydrate_messages(
    conn: &mut PgConnection,
    viewer_id: UserId,
    rows: &[sqlx::postgres::PgRow],
) -> Result<Vec<MessageDto>, ServerError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<Uuid> = rows.iter().map(|r| r.get("id")).collect();

    let reaction_rows = sqlx::query(
        "SELECT message_id, emoji, COUNT(*)::bigint AS count, BOOL_OR(user_id = $2) AS me \
         FROM reactions \
         WHERE message_id = ANY($1) \
         GROUP BY message_id, emoji \
         ORDER BY MIN(created_at) ASC, emoji ASC",
    )
    .bind(&ids)
    .bind(viewer_id.as_uuid())
    .fetch_all(&mut *conn)
    .await?;

    let mut reactions_map: HashMap<Uuid, Vec<ReactionCountDto>> = HashMap::new();
    for r in reaction_rows {
        let mid: Uuid = r.get("message_id");
        let count: i64 = r.get("count");
        reactions_map
            .entry(mid)
            .or_default()
            .push(ReactionCountDto {
                emoji: r.get("emoji"),
                count: count.max(0) as u32,
                me: r.get::<Option<bool>, _>("me").unwrap_or(false),
            });
    }

    let mention_rows = sqlx::query(
        "SELECT message_id, kind::text AS kind, target_id \
         FROM mentions \
         WHERE message_id = ANY($1) \
         ORDER BY id ASC",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;

    let mut mentions_map: HashMap<Uuid, Vec<MentionDto>> = HashMap::new();
    for r in mention_rows {
        let mid: Uuid = r.get("message_id");
        mentions_map.entry(mid).or_default().push(MentionDto {
            kind: parse_mention_kind(&r.get::<String, _>("kind"))?,
            target_id: r.get("target_id"),
        });
    }

    let att_rows = sqlx::query(
        "SELECT message_id, id \
         FROM attachments \
         WHERE message_id = ANY($1) AND deleted_at IS NULL \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;

    let mut attachments_map: HashMap<Uuid, Vec<AttachmentId>> = HashMap::new();
    for r in att_rows {
        let mid: Uuid = r.get("message_id");
        attachments_map
            .entry(mid)
            .or_default()
            .push(AttachmentId::from_uuid(r.get("id")));
    }

    let reply_rows = sqlx::query(
        "SELECT thread_root_id, COUNT(*)::bigint AS count \
         FROM messages \
         WHERE thread_root_id = ANY($1) AND deleted_at IS NULL \
         GROUP BY thread_root_id",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;

    let mut reply_counts: HashMap<Uuid, u32> = HashMap::new();
    for r in reply_rows {
        let root_id: Uuid = r.get("thread_root_id");
        let count: i64 = r.get("count");
        reply_counts.insert(root_id, count.max(0) as u32);
    }

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.get("id");
        let deleted_at: Option<OffsetDateTime> = row.get("deleted_at");
        let is_deleted = deleted_at.is_some();

        let (body, ciphertext, encryption_meta, mentions, attachment_ids) = if is_deleted {
            (None, None, None, Vec::new(), Vec::new())
        } else {
            let ct = row
                .get::<Option<Vec<u8>>, _>("ciphertext")
                .map(|bytes| BASE64.encode(bytes));
            (
                row.get("body"),
                ct,
                row.get("encryption_meta"),
                mentions_map.remove(&id).unwrap_or_default(),
                attachments_map.remove(&id).unwrap_or_default(),
            )
        };

        out.push(MessageDto {
            id: MessageId::from_uuid(id),
            channel_id: ChannelId::from_uuid(row.get("channel_id")),
            author_id: UserId::from_uuid(row.get("author_id")),
            thread_root_id: row
                .get::<Option<Uuid>, _>("thread_root_id")
                .map(MessageId::from_uuid),
            reply_to_id: row
                .get::<Option<Uuid>, _>("reply_to_id")
                .map(MessageId::from_uuid),
            encryption: parse_encryption_mode(&row.get::<String, _>("encryption"))?,
            body,
            ciphertext,
            encryption_meta,
            client_nonce: row.get("client_nonce"),
            reactions: if is_deleted {
                Vec::new()
            } else {
                reactions_map.remove(&id).unwrap_or_default()
            },
            mentions,
            attachment_ids,
            reply_count: reply_counts.get(&id).copied().unwrap_or(0),
            pinned_at: row.get("pinned_at"),
            pinned_by: row
                .get::<Option<Uuid>, _>("pinned_by")
                .map(UserId::from_uuid),
            edited_at: row.get("edited_at"),
            deleted_at,
            deleted_by: row
                .get::<Option<Uuid>, _>("deleted_by")
                .map(UserId::from_uuid),
            created_at: row.get("created_at"),
        });
    }

    Ok(out)
}

async fn load_message_meta(
    conn: &mut PgConnection,
    message_id: MessageId,
    for_update: bool,
) -> Result<(ChannelId, UserId, Option<MessageId>, EncryptionMode, Option<String>, Option<OffsetDateTime>), ServerError> {
    let sql = if for_update {
        "SELECT channel_id, author_id, thread_root_id, encryption::text AS encryption, body, deleted_at \
         FROM messages WHERE id = $1 FOR UPDATE"
    } else {
        "SELECT channel_id, author_id, thread_root_id, encryption::text AS encryption, body, deleted_at \
         FROM messages WHERE id = $1"
    };
    let row = sqlx::query(sql)
        .bind(message_id.as_uuid())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ServerError::NotFound("message not found".to_string()))?;

    Ok((
        ChannelId::from_uuid(row.get("channel_id")),
        UserId::from_uuid(row.get("author_id")),
        row.get::<Option<Uuid>, _>("thread_root_id")
            .map(MessageId::from_uuid),
        parse_encryption_mode(&row.get::<String, _>("encryption"))?,
        row.get("body"),
        row.get("deleted_at"),
    ))
}

async fn fetch_single_message_dto(
    conn: &mut PgConnection,
    viewer_id: UserId,
    message_uuid: Uuid,
) -> Result<MessageDto, ServerError> {
    let sql = format!("SELECT {MESSAGE_SELECT_COLS} FROM messages WHERE id = $1");
    let row = sqlx::query(&sql)
        .bind(message_uuid)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ServerError::NotFound("message not found".to_string()))?;
    let mut list = hydrate_messages(conn, viewer_id, &[row]).await?;
    list.pop()
        .ok_or_else(|| ServerError::NotFound("message not found".to_string()))
}

// --- Channel Messages ---

pub async fn list_messages(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(channel_id): Path<ChannelId>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Page<MessageDto>>, ServerError> {
    if query.before.is_some() && query.after.is_some() {
        return Err(ServerError::Validation(
            "cannot specify both before and after cursors".to_string(),
        ));
    }

    let limit = query.effective_limit(DEFAULT_MESSAGES_PAGE_LIMIT, MAX_MESSAGES_PAGE_LIMIT) as usize;
    let fetch_limit = (limit + 1) as i64;

    let mut conn = state.pool.acquire().await?;
    let _access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;

    let rows = if let Some(after) = query.after {
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLS} \
             FROM messages \
             WHERE channel_id = $1 AND thread_root_id IS NULL AND id > $2 \
             ORDER BY id ASC \
             LIMIT $3"
        );
        sqlx::query(&sql)
            .bind(channel_id.as_uuid())
            .bind(after)
            .bind(fetch_limit)
            .fetch_all(&mut *conn)
            .await?
    } else {
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLS} \
             FROM messages \
             WHERE channel_id = $1 AND thread_root_id IS NULL \
               AND ($2::uuid IS NULL OR id < $2) \
             ORDER BY id DESC \
             LIMIT $3"
        );
        sqlx::query(&sql)
            .bind(channel_id.as_uuid())
            .bind(query.before)
            .bind(fetch_limit)
            .fetch_all(&mut *conn)
            .await?
    };

    let has_more = rows.len() > limit;
    let slice = if has_more { &rows[..limit] } else { &rows[..] };
    let items = hydrate_messages(&mut conn, auth.user_id, slice).await?;
    let next_cursor = if has_more {
        items.last().map(|m| m.id.as_uuid())
    } else {
        None
    };

    Ok(Json(Page {
        items,
        has_more,
        next_cursor,
    }))
}

pub async fn create_message(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(channel_id): Path<ChannelId>,
    body: Bytes,
) -> Result<(StatusCode, Json<MessageDto>), ServerError> {
    // Authorization checks run before JSON parsing so private channel existence is never leaked.
    let mut conn = state.pool.acquire().await?;
    let pre = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    if !pre.effective_perms.contains(Permission::SEND_MESSAGES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_not_timed_out(&mut conn, auth.user_id).await?;
    require_channel_not_archived(&pre.channel)?;
    drop(conn);

    let req: CreateMessageRequest = parse_required_json(&body, "create message")?;

    let encryption = req.encryption.unwrap_or(EncryptionMode::None);
    if !state.config.e2ee_enabled
        && (encryption == EncryptionMode::E2eeV1 || req.ciphertext.is_some())
    {
        return Err(ServerError::FeatureDisabled(
            "end-to-end encryption is disabled on this server".to_string(),
        ));
    }

    let (msg_body, msg_ciphertext, msg_enc_meta) = match encryption {
        EncryptionMode::None => {
            let text = req.body.ok_or_else(|| {
                ServerError::Validation("message body is required".to_string())
            })?;
            validate_message_body(&text)
                .map_err(|err| ServerError::Validation(err.to_string()))?;
            (Some(text), None, None)
        }
        EncryptionMode::E2eeV1 => {
            let b64 = req.ciphertext.ok_or_else(|| {
                ServerError::Validation("ciphertext is required for e2ee_v1".to_string())
            })?;
            let decoded = BASE64.decode(b64.as_bytes()).map_err(|_| {
                ServerError::Validation("ciphertext must be valid base64".to_string())
            })?;
            if decoded.is_empty() {
                return Err(ServerError::Validation(
                    "ciphertext must not be empty".to_string(),
                ));
            }
            (None, Some(decoded), req.encryption_meta)
        }
    };

    let client_nonce = validate_client_nonce(req.client_nonce)?;

    let mut seen_att = HashSet::new();
    let mut unique_attachment_ids = Vec::new();
    for att_id in req.attachment_ids {
        if seen_att.insert(att_id.as_uuid()) {
            unique_attachment_ids.push(att_id.as_uuid());
        }
    }
    if unique_attachment_ids.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(ServerError::Validation(format!(
            "at most {MAX_ATTACHMENTS_PER_MESSAGE} attachments allowed per message"
        )));
    }

    let mut tx = state.pool.begin().await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;
    if !access.effective_perms.contains(Permission::SEND_MESSAGES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    if req.thread_root_id.is_some()
        && !access.effective_perms.contains(Permission::SEND_IN_THREADS)
    {
        return Err(ServerError::Forbidden(
            "insufficient permissions to send in threads".to_string(),
        ));
    }
    require_not_timed_out(&mut tx, auth.user_id).await?;
    require_channel_not_archived(&access.channel)?;

    if let Some(reply_to_id) = req.reply_to_id {
        let reply_channel: Option<Uuid> =
            sqlx::query_scalar("SELECT channel_id FROM messages WHERE id = $1")
                .bind(reply_to_id.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        match reply_channel {
            Some(ch) if ch == channel_id.as_uuid() => {}
            _ => {
                return Err(ServerError::NotFound(
                    "reply target message not found".to_string(),
                ));
            }
        }
    }

    if let Some(thread_root_id) = req.thread_root_id {
        let root_row =
            sqlx::query("SELECT channel_id, thread_root_id FROM messages WHERE id = $1")
                .bind(thread_root_id.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        match root_row {
            Some(row) if row.get::<Uuid, _>("channel_id") == channel_id.as_uuid() => {
                let parent_root: Option<Uuid> = row.get("thread_root_id");
                if parent_root.is_some() {
                    return Err(ServerError::Validation(
                        "nested threads are not allowed".to_string(),
                    ));
                }
            }
            _ => {
                return Err(ServerError::NotFound(
                    "thread root message not found".to_string(),
                ));
            }
        }
    }

    enforce_slowmode(
        &mut tx,
        channel_id,
        auth.user_id,
        access.channel.slowmode_secs,
        access.effective_perms,
        client_nonce.as_deref(),
    )
    .await?;

    let message_uuid = Uuid::now_v7();
    let insert_sql = format!(
        "INSERT INTO messages \
             (id, channel_id, author_id, thread_root_id, reply_to_id, encryption, body, \
              ciphertext, encryption_meta, client_nonce) \
         VALUES ($1, $2, $3, $4, $5, $6::encryption_mode, $7, $8, $9, $10) \
         ON CONFLICT (channel_id, author_id, client_nonce) WHERE client_nonce IS NOT NULL \
             DO NOTHING \
         RETURNING {MESSAGE_SELECT_COLS}"
    );
    let inserted = sqlx::query(&insert_sql)
        .bind(message_uuid)
        .bind(channel_id.as_uuid())
        .bind(auth.user_id.as_uuid())
        .bind(req.thread_root_id.map(|id| id.as_uuid()))
        .bind(req.reply_to_id.map(|id| id.as_uuid()))
        .bind(encryption_mode_str(encryption))
        .bind(&msg_body)
        .bind(&msg_ciphertext)
        .bind(&msg_enc_meta)
        .bind(&client_nonce)
        .fetch_optional(&mut *tx)
        .await?;

    let (row, created) = match inserted {
        Some(r) => (r, true),
        None => {
            let select_sql = format!(
                "SELECT {MESSAGE_SELECT_COLS} \
                 FROM messages \
                 WHERE channel_id = $1 AND author_id = $2 AND client_nonce = $3"
            );
            let existing = sqlx::query(&select_sql)
                .bind(channel_id.as_uuid())
                .bind(auth.user_id.as_uuid())
                .bind(&client_nonce)
                .fetch_one(&mut *tx)
                .await?;
            (existing, false)
        }
    };

    if created {
        if !unique_attachment_ids.is_empty() {
            let linked = sqlx::query(
                "UPDATE attachments \
                 SET message_id = $1 \
                 WHERE id = ANY($2) \
                   AND uploader_id = $3 \
                   AND channel_id = $4 \
                   AND message_id IS NULL \
                   AND deleted_at IS NULL",
            )
            .bind(message_uuid)
            .bind(&unique_attachment_ids)
            .bind(auth.user_id.as_uuid())
            .bind(channel_id.as_uuid())
            .execute(&mut *tx)
            .await?
            .rows_affected();

            if linked as usize != unique_attachment_ids.len() {
                return Err(ServerError::NotFound(
                    "one or more attachments not found".to_string(),
                ));
            }
        }

        if let Some(ref text) = msg_body {
            resolve_and_insert_mentions(
                &mut tx,
                message_uuid,
                channel_id,
                access.channel.kind,
                access.effective_perms,
                text,
            )
            .await?;
        }
    }

    let mut hydrated = hydrate_messages(&mut tx, auth.user_id, &[row]).await?;
    let dto = hydrated
        .pop()
        .ok_or_else(|| ServerError::Internal("failed to hydrate created message".to_string()))?;

    let event = if created {
        let (scope, scope_id) = channel_event_scope(access.channel.kind, channel_id.as_uuid());
        Some(
            append_channel_frame(
                &mut tx,
                Some(channel_id),
                Some(channel_id),
                scope,
                scope_id,
                "message_created",
                &ServerFrame::MessageCreated {
                    message: dto.clone(),
                },
            )
            .await?,
        )
    } else {
        None
    };

    tx.commit().await?;
    if let Some(ev) = event {
        state.event_hub.publish(ev);
    }

    let status = if created {
        state.metrics.inc_messages_created();
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(dto)))
}

// --- Single Message, Edit, Edit History, Soft-Delete ---

pub async fn get_message(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(message_id): Path<MessageId>,
) -> Result<Json<MessageDto>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let (channel_id, _, _, _, _, _) = load_message_meta(&mut conn, message_id, false).await?;
    let _access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    let dto = fetch_single_message_dto(&mut conn, auth.user_id, message_id.as_uuid()).await?;
    Ok(Json(dto))
}

pub async fn update_message(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(message_id): Path<MessageId>,
    body: Bytes,
) -> Result<Json<MessageDto>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let (channel_id, author_id, _, encryption, _, deleted_at) =
        load_message_meta(&mut conn, message_id, false).await?;
    let pre_access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    require_not_timed_out(&mut conn, auth.user_id).await?;
    require_channel_not_archived(&pre_access.channel)?;
    if author_id != auth.user_id {
        return Err(ServerError::Forbidden(
            "only the message author can edit a message".to_string(),
        ));
    }
    if deleted_at.is_some() {
        return Err(ServerError::Conflict(
            "cannot edit a deleted message".to_string(),
        ));
    }
    drop(conn);

    let req: UpdateMessageRequest = parse_required_json(&body, "update message")?;
    if !state.config.e2ee_enabled
        && (req.ciphertext.is_some() || encryption == EncryptionMode::E2eeV1)
    {
        return Err(ServerError::FeatureDisabled(
            "end-to-end encryption is disabled on this server".to_string(),
        ));
    }

    let mut tx = state.pool.begin().await?;
    let (locked_channel_id, locked_author_id, _, locked_enc, old_body, locked_deleted_at) =
        load_message_meta(&mut tx, message_id, true).await?;
    let access = load_channel_access(&mut tx, auth.user_id, locked_channel_id, false).await?;
    require_not_timed_out(&mut tx, auth.user_id).await?;
    require_channel_not_archived(&access.channel)?;
    if locked_author_id != auth.user_id {
        return Err(ServerError::Forbidden(
            "only the message author can edit a message".to_string(),
        ));
    }
    if locked_deleted_at.is_some() {
        return Err(ServerError::Conflict(
            "cannot edit a deleted message".to_string(),
        ));
    }

    let (dto, event) = match locked_enc {
        EncryptionMode::None => {
            let new_body = req.body.ok_or_else(|| {
                ServerError::Validation("message body is required".to_string())
            })?;
            validate_message_body(&new_body)
                .map_err(|err| ServerError::Validation(err.to_string()))?;

            if old_body.as_deref() == Some(new_body.as_str()) {
                let dto =
                    fetch_single_message_dto(&mut tx, auth.user_id, message_id.as_uuid()).await?;
                tx.commit().await?;
                return Ok(Json(dto));
            }

            if let Some(prev) = old_body {
                sqlx::query(
                    "INSERT INTO message_edits (id, message_id, previous_body, edited_by) \
                     VALUES ($1, $2, $3, $4)",
                )
                .bind(Uuid::now_v7())
                .bind(message_id.as_uuid())
                .bind(prev)
                .bind(auth.user_id.as_uuid())
                .execute(&mut *tx)
                .await?;
            }

            sqlx::query("UPDATE messages SET body = $1, edited_at = now() WHERE id = $2")
                .bind(&new_body)
                .bind(message_id.as_uuid())
                .execute(&mut *tx)
                .await?;

            sqlx::query("DELETE FROM mentions WHERE message_id = $1")
                .bind(message_id.as_uuid())
                .execute(&mut *tx)
                .await?;

            resolve_and_insert_mentions(
                &mut tx,
                message_id.as_uuid(),
                locked_channel_id,
                access.channel.kind,
                access.effective_perms,
                &new_body,
            )
            .await?;

            let dto =
                fetch_single_message_dto(&mut tx, auth.user_id, message_id.as_uuid()).await?;
            let (scope, scope_id) =
                channel_event_scope(access.channel.kind, locked_channel_id.as_uuid());
            let event = append_channel_frame(
                &mut tx,
                Some(locked_channel_id),
                Some(locked_channel_id),
                scope,
                scope_id,
                "message_updated",
                &ServerFrame::MessageUpdated {
                    message: dto.clone(),
                },
            )
            .await?;
            (dto, event)
        }
        EncryptionMode::E2eeV1 => {
            let b64 = req.ciphertext.ok_or_else(|| {
                ServerError::Validation("ciphertext is required for e2ee_v1".to_string())
            })?;
            let decoded = BASE64.decode(b64.as_bytes()).map_err(|_| {
                ServerError::Validation("ciphertext must be valid base64".to_string())
            })?;
            if decoded.is_empty() {
                return Err(ServerError::Validation(
                    "ciphertext must not be empty".to_string(),
                ));
            }
            sqlx::query(
                "UPDATE messages \
                 SET ciphertext = $1, encryption_meta = $2, edited_at = now() \
                 WHERE id = $3",
            )
            .bind(&decoded)
            .bind(&req.encryption_meta)
            .bind(message_id.as_uuid())
            .execute(&mut *tx)
            .await?;

            let dto =
                fetch_single_message_dto(&mut tx, auth.user_id, message_id.as_uuid()).await?;
            let (scope, scope_id) =
                channel_event_scope(access.channel.kind, locked_channel_id.as_uuid());
            let event = append_channel_frame(
                &mut tx,
                Some(locked_channel_id),
                Some(locked_channel_id),
                scope,
                scope_id,
                "message_updated",
                &ServerFrame::MessageUpdated {
                    message: dto.clone(),
                },
            )
            .await?;
            (dto, event)
        }
    };

    tx.commit().await?;
    state.event_hub.publish(event);
    Ok(Json(dto))
}

pub async fn list_message_edits(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(message_id): Path<MessageId>,
) -> Result<Json<Vec<MessageEditDto>>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let (channel_id, author_id, _, _, _, _) = load_message_meta(&mut conn, message_id, false).await?;
    let access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;

    if author_id != auth.user_id && !access.effective_perms.contains(Permission::MANAGE_MESSAGES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    let rows = sqlx::query(
        "SELECT id, message_id, previous_body, edited_by, edited_at \
         FROM message_edits \
         WHERE message_id = $1 \
         ORDER BY edited_at DESC, id DESC",
    )
    .bind(message_id.as_uuid())
    .fetch_all(&mut *conn)
    .await?;

    let edits = rows
        .into_iter()
        .map(|row| MessageEditDto {
            id: row.get("id"),
            message_id: MessageId::from_uuid(row.get("message_id")),
            previous_body: row.get("previous_body"),
            edited_by: UserId::from_uuid(row.get("edited_by")),
            edited_at: row.get("edited_at"),
        })
        .collect();

    Ok(Json(edits))
}

pub async fn delete_message(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(message_id): Path<MessageId>,
) -> Result<StatusCode, ServerError> {
    let mut tx = state.pool.begin().await?;
    let (channel_id, author_id, _, _, _, deleted_at) =
        load_message_meta(&mut tx, message_id, true).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;

    if author_id != auth.user_id && !access.effective_perms.contains(Permission::MANAGE_MESSAGES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    if deleted_at.is_some() {
        tx.commit().await?;
        return Ok(StatusCode::NO_CONTENT);
    }

    sqlx::query(
        "UPDATE messages \
         SET body = NULL, ciphertext = NULL, encryption_meta = NULL, \
             deleted_at = now(), deleted_by = $2, pinned_at = NULL, pinned_by = NULL \
         WHERE id = $1",
    )
    .bind(message_id.as_uuid())
    .bind(auth.user_id.as_uuid())
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM message_edits WHERE message_id = $1")
        .bind(message_id.as_uuid())
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "UPDATE attachments \
         SET deleted_at = now() \
         WHERE message_id = $1 AND deleted_at IS NULL",
    )
    .bind(message_id.as_uuid())
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM mentions WHERE message_id = $1")
        .bind(message_id.as_uuid())
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM reactions WHERE message_id = $1")
        .bind(message_id.as_uuid())
        .execute(&mut *tx)
        .await?;

    let (scope, scope_id) = channel_event_scope(access.channel.kind, channel_id.as_uuid());
    let event = append_channel_frame(
        &mut tx,
        Some(channel_id),
        Some(channel_id),
        scope,
        scope_id,
        "message_deleted",
        &ServerFrame::MessageDeleted {
            channel_id,
            message_id,
            deleted_by: auth.user_id,
        },
    )
    .await?;

    if author_id != auth.user_id {
        record_audit(
            &mut *tx,
            Some(auth.user_id),
            "message.deleted",
            "message",
            Some(message_id.to_string()),
            serde_json::json!({
                "channel_id": channel_id.to_string(),
                "author_id": author_id.to_string(),
            }),
            ip_addr,
            Some(auth.device_id),
        )
        .await?;
    }

    tx.commit().await?;
    state.event_hub.publish(event);
    Ok(StatusCode::NO_CONTENT)
}

// --- Threads ---

pub async fn get_thread(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(message_id): Path<MessageId>,
    Query(query): Query<PageQuery>,
) -> Result<Json<ThreadResponse>, ServerError> {
    if query.before.is_some() && query.after.is_some() {
        return Err(ServerError::Validation(
            "cannot specify both before and after cursors".to_string(),
        ));
    }

    let limit = query.effective_limit(DEFAULT_MESSAGES_PAGE_LIMIT, MAX_MESSAGES_PAGE_LIMIT) as usize;
    let fetch_limit = (limit + 1) as i64;

    let mut conn = state.pool.acquire().await?;
    let (channel_id, _, thread_root_id, _, _, _) =
        load_message_meta(&mut conn, message_id, false).await?;
    let _access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;

    if thread_root_id.is_some() {
        return Err(ServerError::Validation(
            "message is a thread reply, not a thread root".to_string(),
        ));
    }

    let root = fetch_single_message_dto(&mut conn, auth.user_id, message_id.as_uuid()).await?;

    let (rows, reverse) = if let Some(before) = query.before {
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLS} \
             FROM messages \
             WHERE thread_root_id = $1 AND id < $2 \
             ORDER BY id DESC \
             LIMIT $3"
        );
        let r = sqlx::query(&sql)
            .bind(message_id.as_uuid())
            .bind(before)
            .bind(fetch_limit)
            .fetch_all(&mut *conn)
            .await?;
        (r, true)
    } else {
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLS} \
             FROM messages \
             WHERE thread_root_id = $1 AND ($2::uuid IS NULL OR id > $2) \
             ORDER BY id ASC \
             LIMIT $3"
        );
        let r = sqlx::query(&sql)
            .bind(message_id.as_uuid())
            .bind(query.after)
            .bind(fetch_limit)
            .fetch_all(&mut *conn)
            .await?;
        (r, false)
    };

    let has_more = rows.len() > limit;
    let slice = if has_more { &rows[..limit] } else { &rows[..] };
    let mut items = hydrate_messages(&mut conn, auth.user_id, slice).await?;
    if reverse {
        items.reverse();
    }
    let next_cursor = if has_more {
        if reverse {
            items.first().map(|m| m.id.as_uuid())
        } else {
            items.last().map(|m| m.id.as_uuid())
        }
    } else {
        None
    };

    Ok(Json(ThreadResponse {
        root,
        replies: Page {
            items,
            has_more,
            next_cursor,
        },
    }))
}

// --- Reactions ---

pub async fn add_reaction(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((message_id, raw_emoji)): Path<(MessageId, String)>,
) -> Result<StatusCode, ServerError> {
    let emoji = validate_emoji(&raw_emoji)?;

    let mut tx = state.pool.begin().await?;
    let (channel_id, _, _, _, _, deleted_at) =
        load_message_meta(&mut tx, message_id, false).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;
    if !access.effective_perms.contains(Permission::ADD_REACTIONS) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_not_timed_out(&mut tx, auth.user_id).await?;
    require_channel_not_archived(&access.channel)?;
    if deleted_at.is_some() {
        return Err(ServerError::Conflict(
            "cannot react to a deleted message".to_string(),
        ));
    }

    let inserted: Option<OffsetDateTime> = sqlx::query_scalar(
        "INSERT INTO reactions (message_id, user_id, emoji) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (message_id, user_id, emoji) DO NOTHING \
         RETURNING created_at",
    )
    .bind(message_id.as_uuid())
    .bind(auth.user_id.as_uuid())
    .bind(&emoji)
    .fetch_optional(&mut *tx)
    .await?;

    let event = if inserted.is_some() {
        let (scope, scope_id) = channel_event_scope(access.channel.kind, channel_id.as_uuid());
        Some(
            append_channel_frame(
                &mut tx,
                Some(channel_id),
                Some(channel_id),
                scope,
                scope_id,
                "reaction_added",
                &ServerFrame::ReactionAdded {
                    channel_id,
                    message_id,
                    user_id: auth.user_id,
                    emoji,
                },
            )
            .await?,
        )
    } else {
        None
    };

    tx.commit().await?;
    if let Some(ev) = event {
        state.event_hub.publish(ev);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove_reaction(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((message_id, raw_emoji)): Path<(MessageId, String)>,
    Query(query): Query<RemoveReactionQuery>,
) -> Result<StatusCode, ServerError> {
    let emoji = validate_emoji(&raw_emoji)?;
    let target_user_id = query.user_id.unwrap_or(auth.user_id);

    let mut tx = state.pool.begin().await?;
    let (channel_id, _, _, _, _, _) = load_message_meta(&mut tx, message_id, false).await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;

    if target_user_id != auth.user_id
        && !access.effective_perms.contains(Permission::MANAGE_MESSAGES)
    {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }

    let result = sqlx::query(
        "DELETE FROM reactions WHERE message_id = $1 AND user_id = $2 AND emoji = $3",
    )
    .bind(message_id.as_uuid())
    .bind(target_user_id.as_uuid())
    .bind(&emoji)
    .execute(&mut *tx)
    .await?;

    let event = if result.rows_affected() > 0 {
        let (scope, scope_id) = channel_event_scope(access.channel.kind, channel_id.as_uuid());
        Some(
            append_channel_frame(
                &mut tx,
                Some(channel_id),
                Some(channel_id),
                scope,
                scope_id,
                "reaction_removed",
                &ServerFrame::ReactionRemoved {
                    channel_id,
                    message_id,
                    user_id: target_user_id,
                    emoji,
                },
            )
            .await?,
        )
    } else {
        None
    };

    tx.commit().await?;
    if let Some(ev) = event {
        state.event_hub.publish(ev);
    }
    Ok(StatusCode::NO_CONTENT)
}

// --- Pins ---

pub async fn list_pins(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(channel_id): Path<ChannelId>,
) -> Result<Json<Vec<PinDto>>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let _access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;

    let sql = format!(
        "SELECT {MESSAGE_SELECT_COLS} \
         FROM messages \
         WHERE channel_id = $1 AND pinned_at IS NOT NULL AND deleted_at IS NULL \
         ORDER BY pinned_at DESC, id DESC"
    );
    let rows = sqlx::query(&sql)
        .bind(channel_id.as_uuid())
        .fetch_all(&mut *conn)
        .await?;
    let messages = hydrate_messages(&mut conn, auth.user_id, &rows).await?;

    let pins = messages
        .into_iter()
        .filter_map(|message| {
            let pinned_at = message.pinned_at?;
            let pinned_by = message.pinned_by?;
            Some(PinDto {
                message,
                pinned_at,
                pinned_by,
            })
        })
        .collect();

    Ok(Json(pins))
}

pub async fn pin_message(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((channel_id, message_id)): Path<(ChannelId, MessageId)>,
) -> Result<Json<PinDto>, ServerError> {
    let mut tx = state.pool.begin().await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;
    if !access.effective_perms.contains(Permission::MANAGE_MESSAGES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_channel_not_archived(&access.channel)?;

    let row = sqlx::query(
        "SELECT channel_id, pinned_at, deleted_at FROM messages WHERE id = $1 FOR UPDATE",
    )
    .bind(message_id.as_uuid())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("message not found".to_string()))?;

    let msg_channel: Uuid = row.get("channel_id");
    if msg_channel != channel_id.as_uuid() {
        return Err(ServerError::NotFound("message not found".to_string()));
    }
    let deleted_at: Option<OffsetDateTime> = row.get("deleted_at");
    if deleted_at.is_some() {
        return Err(ServerError::Conflict(
            "cannot pin a deleted message".to_string(),
        ));
    }

    let existing_pinned_at: Option<OffsetDateTime> = row.get("pinned_at");
    let event = if existing_pinned_at.is_none() {
        sqlx::query("UPDATE messages SET pinned_at = now(), pinned_by = $2 WHERE id = $1")
            .bind(message_id.as_uuid())
            .bind(auth.user_id.as_uuid())
            .execute(&mut *tx)
            .await?;

        let (scope, scope_id) = channel_event_scope(access.channel.kind, channel_id.as_uuid());
        Some(
            append_channel_frame(
                &mut tx,
                Some(channel_id),
                Some(channel_id),
                scope,
                scope_id,
                "message_pinned",
                &ServerFrame::MessagePinned {
                    channel_id,
                    message_id,
                    pinned: true,
                    actor_id: auth.user_id,
                },
            )
            .await?,
        )
    } else {
        None
    };

    let dto = fetch_single_message_dto(&mut tx, auth.user_id, message_id.as_uuid()).await?;
    let pinned_at = dto
        .pinned_at
        .ok_or_else(|| ServerError::Internal("pinned_at missing after pin".to_string()))?;
    let pinned_by = dto
        .pinned_by
        .ok_or_else(|| ServerError::Internal("pinned_by missing after pin".to_string()))?;

    tx.commit().await?;
    if let Some(ev) = event {
        state.event_hub.publish(ev);
    }

    Ok(Json(PinDto {
        message: dto,
        pinned_at,
        pinned_by,
    }))
}

pub async fn unpin_message(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((channel_id, message_id)): Path<(ChannelId, MessageId)>,
) -> Result<StatusCode, ServerError> {
    let mut tx = state.pool.begin().await?;
    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;
    if !access.effective_perms.contains(Permission::MANAGE_MESSAGES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_channel_not_archived(&access.channel)?;

    let row = sqlx::query("SELECT channel_id, pinned_at FROM messages WHERE id = $1 FOR UPDATE")
        .bind(message_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::NotFound("message not found".to_string()))?;

    let msg_channel: Uuid = row.get("channel_id");
    if msg_channel != channel_id.as_uuid() {
        return Err(ServerError::NotFound("message not found".to_string()));
    }

    let existing_pinned_at: Option<OffsetDateTime> = row.get("pinned_at");
    let event = if existing_pinned_at.is_some() {
        sqlx::query("UPDATE messages SET pinned_at = NULL, pinned_by = NULL WHERE id = $1")
            .bind(message_id.as_uuid())
            .execute(&mut *tx)
            .await?;

        let (scope, scope_id) = channel_event_scope(access.channel.kind, channel_id.as_uuid());
        Some(
            append_channel_frame(
                &mut tx,
                Some(channel_id),
                Some(channel_id),
                scope,
                scope_id,
                "message_pinned",
                &ServerFrame::MessagePinned {
                    channel_id,
                    message_id,
                    pinned: false,
                    actor_id: auth.user_id,
                },
            )
            .await?,
        )
    } else {
        None
    };

    tx.commit().await?;
    if let Some(ev) = event {
        state.event_hub.publish(ev);
    }
    Ok(StatusCode::NO_CONTENT)
}

// --- Read States ---

pub async fn update_read_state(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(channel_id): Path<ChannelId>,
    body: Bytes,
) -> Result<Json<ReadStateDto>, ServerError> {
    // Check channel access before JSON parsing.
    let mut conn = state.pool.acquire().await?;
    let _access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    drop(conn);

    let req: UpdateReadStateRequest = parse_required_json(&body, "read state")?;

    let mut tx = state.pool.begin().await?;
    let _access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;

    let msg_row = sqlx::query("SELECT channel_id, thread_root_id FROM messages WHERE id = $1")
        .bind(req.last_read_message_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::NotFound("message not found".to_string()))?;

    let msg_channel: Uuid = msg_row.get("channel_id");
    let msg_thread_root: Option<Uuid> = msg_row.get("thread_root_id");
    if msg_channel != channel_id.as_uuid() {
        return Err(ServerError::NotFound("message not found".to_string()));
    }

    let role_ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT role_id FROM role_assignments WHERE user_id = $1")
            .bind(auth.user_id.as_uuid())
            .fetch_all(&mut *tx)
            .await?;

    let (effective_last_read, mention_count, unread_count, updated_at) =
        if let Some(thread_root_id) = req.thread_root_id {
            let root_row =
                sqlx::query("SELECT channel_id, thread_root_id FROM messages WHERE id = $1")
                    .bind(thread_root_id.as_uuid())
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| {
                        ServerError::NotFound("thread root message not found".to_string())
                    })?;
            let root_ch: Uuid = root_row.get("channel_id");
            let root_parent: Option<Uuid> = root_row.get("thread_root_id");
            if root_ch != channel_id.as_uuid() {
                return Err(ServerError::NotFound(
                    "thread root message not found".to_string(),
                ));
            }
            if root_parent.is_some() {
                return Err(ServerError::Validation(
                    "thread_root_id must reference a top-level message".to_string(),
                ));
            }
            if req.last_read_message_id != thread_root_id
                && msg_thread_root != Some(thread_root_id.as_uuid())
            {
                return Err(ServerError::Validation(
                    "last_read_message_id does not belong to this thread".to_string(),
                ));
            }

            let upserted = sqlx::query(
                "INSERT INTO thread_read_states \
                     (thread_root_id, user_id, last_read_message_id, mention_count, updated_at) \
                 VALUES ($1, $2, $3, 0, now()) \
                 ON CONFLICT (thread_root_id, user_id) DO UPDATE SET \
                     last_read_message_id = CASE \
                         WHEN thread_read_states.last_read_message_id IS NULL \
                              OR EXCLUDED.last_read_message_id > thread_read_states.last_read_message_id \
                         THEN EXCLUDED.last_read_message_id \
                         ELSE thread_read_states.last_read_message_id \
                     END, \
                     updated_at = now() \
                 RETURNING last_read_message_id, updated_at",
            )
            .bind(thread_root_id.as_uuid())
            .bind(auth.user_id.as_uuid())
            .bind(req.last_read_message_id.as_uuid())
            .fetch_one(&mut *tx)
            .await?;

            let eff_id: Uuid = upserted.get("last_read_message_id");
            let updated_at: OffsetDateTime = upserted.get("updated_at");

            let unread: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) \
                 FROM messages \
                 WHERE thread_root_id = $1 AND deleted_at IS NULL \
                   AND id > $2 AND author_id <> $3",
            )
            .bind(thread_root_id.as_uuid())
            .bind(eff_id)
            .bind(auth.user_id.as_uuid())
            .fetch_one(&mut *tx)
            .await?;

            let mentions: i64 = sqlx::query_scalar(
                "SELECT COUNT(DISTINCT m.id) \
                 FROM messages m \
                 JOIN mentions mn ON mn.message_id = m.id \
                 WHERE m.thread_root_id = $1 AND m.deleted_at IS NULL \
                   AND m.id > $2 AND m.author_id <> $3 \
                   AND ( \
                       (mn.kind = 'user' AND mn.target_id = $3) \
                       OR mn.kind IN ('here', 'channel') \
                       OR (mn.kind = 'role' AND mn.target_id = ANY($4)) \
                   )",
            )
            .bind(thread_root_id.as_uuid())
            .bind(eff_id)
            .bind(auth.user_id.as_uuid())
            .bind(&role_ids)
            .fetch_one(&mut *tx)
            .await?;

            let mention_i32 = mentions.clamp(0, i32::MAX as i64) as i32;
            sqlx::query(
                "UPDATE thread_read_states \
                 SET mention_count = $1 \
                 WHERE thread_root_id = $2 AND user_id = $3",
            )
            .bind(mention_i32)
            .bind(thread_root_id.as_uuid())
            .bind(auth.user_id.as_uuid())
            .execute(&mut *tx)
            .await?;

            (MessageId::from_uuid(eff_id), mention_i32, unread, updated_at)
        } else {
            if msg_thread_root.is_some() {
                return Err(ServerError::Validation(
                    "thread replies cannot be used as channel last_read_message_id without thread_root_id"
                        .to_string(),
                ));
            }

            let upserted = sqlx::query(
                "INSERT INTO read_states \
                     (channel_id, user_id, last_read_message_id, mention_count, updated_at) \
                 VALUES ($1, $2, $3, 0, now()) \
                 ON CONFLICT (channel_id, user_id) DO UPDATE SET \
                     last_read_message_id = CASE \
                         WHEN read_states.last_read_message_id IS NULL \
                              OR EXCLUDED.last_read_message_id > read_states.last_read_message_id \
                         THEN EXCLUDED.last_read_message_id \
                         ELSE read_states.last_read_message_id \
                     END, \
                     updated_at = now() \
                 RETURNING last_read_message_id, updated_at",
            )
            .bind(channel_id.as_uuid())
            .bind(auth.user_id.as_uuid())
            .bind(req.last_read_message_id.as_uuid())
            .fetch_one(&mut *tx)
            .await?;

            let eff_id: Uuid = upserted.get("last_read_message_id");
            let updated_at: OffsetDateTime = upserted.get("updated_at");

            let unread: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) \
                 FROM messages \
                 WHERE channel_id = $1 AND thread_root_id IS NULL AND deleted_at IS NULL \
                   AND id > $2 AND author_id <> $3",
            )
            .bind(channel_id.as_uuid())
            .bind(eff_id)
            .bind(auth.user_id.as_uuid())
            .fetch_one(&mut *tx)
            .await?;

            let mentions: i64 = sqlx::query_scalar(
                "SELECT COUNT(DISTINCT m.id) \
                 FROM messages m \
                 JOIN mentions mn ON mn.message_id = m.id \
                 WHERE m.channel_id = $1 AND m.thread_root_id IS NULL AND m.deleted_at IS NULL \
                   AND m.id > $2 AND m.author_id <> $3 \
                   AND ( \
                       (mn.kind = 'user' AND mn.target_id = $3) \
                       OR mn.kind IN ('here', 'channel') \
                       OR (mn.kind = 'role' AND mn.target_id = ANY($4)) \
                   )",
            )
            .bind(channel_id.as_uuid())
            .bind(eff_id)
            .bind(auth.user_id.as_uuid())
            .bind(&role_ids)
            .fetch_one(&mut *tx)
            .await?;

            let mention_i32 = mentions.clamp(0, i32::MAX as i64) as i32;
            sqlx::query(
                "UPDATE read_states \
                 SET mention_count = $1 \
                 WHERE channel_id = $2 AND user_id = $3",
            )
            .bind(mention_i32)
            .bind(channel_id.as_uuid())
            .bind(auth.user_id.as_uuid())
            .execute(&mut *tx)
            .await?;

            (MessageId::from_uuid(eff_id), mention_i32, unread, updated_at)
        };

    let event = append_channel_frame(
        &mut tx,
        Some(channel_id),
        Some(channel_id),
        "user",
        Some(auth.user_id.as_uuid()),
        "read_state_updated",
        &ServerFrame::ReadStateUpdated {
            channel_id,
            thread_root_id: req.thread_root_id,
            user_id: auth.user_id,
            last_read_message_id: effective_last_read,
        },
    )
    .await?;

    tx.commit().await?;
    state.event_hub.publish(event);

    Ok(Json(ReadStateDto {
        channel_id,
        thread_root_id: req.thread_root_id,
        user_id: auth.user_id,
        last_read_message_id: Some(effective_last_read),
        mention_count,
        unread_count: Some(unread_count),
        updated_at,
    }))
}
