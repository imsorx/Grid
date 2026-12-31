use crate::auth::middleware::AuthUser;
use crate::error::ServerError;
use crate::routes::channels::{can_view_channel, list_channels_with_access, load_channel_access};
use crate::routes::messages::{hydrate_messages, MESSAGE_SELECT_COLS_M};
use crate::services::permissions::{has_workspace_perm, is_admin};
use crate::AppState;
use axum::extract::{Query, State};
use axum::Json;
use grid_proto::{
    AttachmentId, ChannelId, EncryptionMode, MessageId, Page, Permission, SearchFileHitDto,
    SearchFilesQuery, SearchMessageHitDto, SearchMessagesQuery, UserId,
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

const DEFAULT_SEARCH_LIMIT: u32 = 25;
const MAX_SEARCH_LIMIT: u32 = 100;

async fn resolve_search_channels(
    conn: &mut PgConnection,
    user_id: UserId,
    channel_id: Option<ChannelId>,
) -> Result<Option<(Vec<Uuid>, bool)>, ServerError> {
    if let Some(cid) = channel_id {
        let access = load_channel_access(conn, user_id, cid, false).await?;
        if !access.effective_perms.contains(Permission::SEARCH_MESSAGES) {
            return Err(ServerError::Forbidden(
                "insufficient permissions".to_string(),
            ));
        }
        Ok(Some((vec![cid.as_uuid()], access.caller_is_admin)))
    } else {
        let caller_is_admin = is_admin(&mut *conn, user_id).await?;
        let channels = list_channels_with_access(conn, user_id).await?;
        let ids: Vec<Uuid> = channels
            .into_iter()
            .filter_map(|(ch, is_member, is_adm, perms)| {
                if can_view_channel(ch.kind, is_member, is_adm, perms)
                    && perms.contains(Permission::SEARCH_MESSAGES)
                {
                    Some(ch.id.as_uuid())
                } else {
                    None
                }
            })
            .collect();

        if ids.is_empty() {
            if !has_workspace_perm(&mut *conn, user_id, Permission::SEARCH_MESSAGES).await? {
                return Err(ServerError::Forbidden(
                    "insufficient permissions".to_string(),
                ));
            }
            return Ok(None);
        }

        Ok(Some((ids, caller_is_admin)))
    }
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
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

pub async fn search_messages(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<SearchMessagesQuery>,
) -> Result<Json<Page<SearchMessageHitDto>>, ServerError> {
    let trimmed_q = query.q.trim();
    if trimmed_q.is_empty() {
        return Err(ServerError::Validation(
            "search query must not be empty".to_string(),
        ));
    }
    if query.before.is_some() && query.after.is_some() {
        return Err(ServerError::Validation(
            "cannot specify both before and after cursors".to_string(),
        ));
    }

    let limit = query
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT) as usize;
    let fetch_limit = (limit + 1) as i64;

    let mut conn = state.pool.acquire().await?;
    let Some((accessible_channel_ids, caller_is_admin)) =
        resolve_search_channels(&mut conn, auth.user_id, query.channel_id).await?
    else {
        return Ok(Json(Page {
            items: Vec::new(),
            has_more: false,
            next_cursor: None,
        }));
    };

    let author_uuid = query.author_id.map(|id| id.as_uuid());

    let rows = if let Some(after) = query.after {
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLS_M}, \
                    c.name AS channel_name, \
                    u.username::text AS author_username, \
                    ts_rank(m.search_tsv, plainto_tsquery('simple', $1))::real AS rank \
             FROM messages m \
             JOIN channels c ON c.id = m.channel_id \
             JOIN users u ON u.id = m.author_id \
             WHERE m.channel_id = ANY($2) \
               AND ( \
                   c.kind IN ('public_text', 'voice_stub') \
                   OR EXISTS ( \
                       SELECT 1 FROM channel_members cm \
                       WHERE cm.channel_id = c.id AND cm.user_id = $3 \
                   ) \
                   OR ($4 AND c.kind = 'private_text') \
               ) \
               AND m.deleted_at IS NULL \
               AND m.encryption = 'none' \
               AND m.search_tsv @@ plainto_tsquery('simple', $1) \
               AND ($5::uuid IS NULL OR m.author_id = $5) \
               AND ($6::boolean IS NULL OR ( \
                   $6 = EXISTS ( \
                       SELECT 1 FROM attachments a \
                       WHERE a.message_id = m.id AND a.deleted_at IS NULL \
                   ) \
               )) \
               AND m.id > $7 \
             ORDER BY m.id ASC \
             LIMIT $8"
        );
        sqlx::query(&sql)
            .bind(trimmed_q)
            .bind(&accessible_channel_ids)
            .bind(auth.user_id.as_uuid())
            .bind(caller_is_admin)
            .bind(author_uuid)
            .bind(query.has_file)
            .bind(after)
            .bind(fetch_limit)
            .fetch_all(&mut *conn)
            .await?
    } else {
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLS_M}, \
                    c.name AS channel_name, \
                    u.username::text AS author_username, \
                    ts_rank(m.search_tsv, plainto_tsquery('simple', $1))::real AS rank \
             FROM messages m \
             JOIN channels c ON c.id = m.channel_id \
             JOIN users u ON u.id = m.author_id \
             WHERE m.channel_id = ANY($2) \
               AND ( \
                   c.kind IN ('public_text', 'voice_stub') \
                   OR EXISTS ( \
                       SELECT 1 FROM channel_members cm \
                       WHERE cm.channel_id = c.id AND cm.user_id = $3 \
                   ) \
                   OR ($4 AND c.kind = 'private_text') \
               ) \
               AND m.deleted_at IS NULL \
               AND m.encryption = 'none' \
               AND m.search_tsv @@ plainto_tsquery('simple', $1) \
               AND ($5::uuid IS NULL OR m.author_id = $5) \
               AND ($6::boolean IS NULL OR ( \
                   $6 = EXISTS ( \
                       SELECT 1 FROM attachments a \
                       WHERE a.message_id = m.id AND a.deleted_at IS NULL \
                   ) \
               )) \
               AND ($7::uuid IS NULL OR m.id < $7) \
             ORDER BY m.id DESC \
             LIMIT $8"
        );
        sqlx::query(&sql)
            .bind(trimmed_q)
            .bind(&accessible_channel_ids)
            .bind(auth.user_id.as_uuid())
            .bind(caller_is_admin)
            .bind(author_uuid)
            .bind(query.has_file)
            .bind(query.before)
            .bind(fetch_limit)
            .fetch_all(&mut *conn)
            .await?
    };

    let has_more = rows.len() > limit;
    let slice = if has_more { &rows[..limit] } else { &rows[..] };
    let messages = hydrate_messages(&mut conn, auth.user_id, slice).await?;

    let mut items = Vec::with_capacity(messages.len());
    for (row, message) in slice.iter().zip(messages.into_iter()) {
        items.push(SearchMessageHitDto {
            message,
            channel_name: row.get("channel_name"),
            author_username: row.get("author_username"),
            rank: row.get("rank"),
        });
    }

    let next_cursor = if has_more {
        items.last().map(|hit| hit.message.id.as_uuid())
    } else {
        None
    };

    Ok(Json(Page {
        items,
        has_more,
        next_cursor,
    }))
}

pub async fn search_files(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<SearchFilesQuery>,
) -> Result<Json<Page<SearchFileHitDto>>, ServerError> {
    if query.before.is_some() && query.after.is_some() {
        return Err(ServerError::Validation(
            "cannot specify both before and after cursors".to_string(),
        ));
    }

    let limit = query
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT) as usize;
    let fetch_limit = (limit + 1) as i64;

    let filename_pattern = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{}%", escape_like(s)));

    let (mime_exact, mime_prefix) = match query
        .mime
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => (None, None),
        Some(raw) => {
            let lower = raw.to_ascii_lowercase();
            if let Some(prefix) = lower.strip_suffix("/*") {
                (None, Some(format!("{}%", escape_like(&format!("{prefix}/")))))
            } else if lower.ends_with('/') {
                (None, Some(format!("{}%", escape_like(&lower))))
            } else {
                (Some(lower), None)
            }
        }
    };

    let mut conn = state.pool.acquire().await?;
    let Some((accessible_channel_ids, caller_is_admin)) =
        resolve_search_channels(&mut conn, auth.user_id, query.channel_id).await?
    else {
        return Ok(Json(Page {
            items: Vec::new(),
            has_more: false,
            next_cursor: None,
        }));
    };

    let rows = if let Some(after) = query.after {
        sqlx::query(
            "SELECT a.id, a.channel_id, c.name AS channel_name, a.message_id, \
                    a.uploader_id, u.username::text AS uploader_username, \
                    a.filename, a.detected_mime, a.size_bytes, a.sha256, \
                    a.encryption::text AS encryption, a.thumb_storage_key, \
                    a.width, a.height, a.created_at \
             FROM attachments a \
             JOIN channels c ON c.id = a.channel_id \
             JOIN users u ON u.id = a.uploader_id \
             LEFT JOIN messages m ON m.id = a.message_id \
             WHERE a.channel_id = ANY($1) \
               AND ( \
                   c.kind IN ('public_text', 'voice_stub') \
                   OR EXISTS ( \
                       SELECT 1 FROM channel_members cm \
                       WHERE cm.channel_id = c.id AND cm.user_id = $2 \
                   ) \
                   OR ($3 AND c.kind = 'private_text') \
               ) \
               AND a.is_avatar = FALSE \
               AND a.deleted_at IS NULL \
               AND ((a.message_id IS NULL AND a.uploader_id = $2) OR (a.message_id IS NOT NULL AND m.deleted_at IS NULL)) \
               AND ($4::text IS NULL OR a.filename ILIKE $4 ESCAPE '\\') \
               AND ($5::text IS NULL OR LOWER(a.detected_mime) = $5) \
               AND ($6::text IS NULL OR LOWER(a.detected_mime) LIKE $6 ESCAPE '\\') \
               AND a.id > $7 \
             ORDER BY a.id ASC \
             LIMIT $8",
        )
        .bind(&accessible_channel_ids)
        .bind(auth.user_id.as_uuid())
        .bind(caller_is_admin)
        .bind(&filename_pattern)
        .bind(&mime_exact)
        .bind(&mime_prefix)
        .bind(after)
        .bind(fetch_limit)
        .fetch_all(&mut *conn)
        .await?
    } else {
        sqlx::query(
            "SELECT a.id, a.channel_id, c.name AS channel_name, a.message_id, \
                    a.uploader_id, u.username::text AS uploader_username, \
                    a.filename, a.detected_mime, a.size_bytes, a.sha256, \
                    a.encryption::text AS encryption, a.thumb_storage_key, \
                    a.width, a.height, a.created_at \
             FROM attachments a \
             JOIN channels c ON c.id = a.channel_id \
             JOIN users u ON u.id = a.uploader_id \
             LEFT JOIN messages m ON m.id = a.message_id \
             WHERE a.channel_id = ANY($1) \
               AND ( \
                   c.kind IN ('public_text', 'voice_stub') \
                   OR EXISTS ( \
                       SELECT 1 FROM channel_members cm \
                       WHERE cm.channel_id = c.id AND cm.user_id = $2 \
                   ) \
                   OR ($3 AND c.kind = 'private_text') \
               ) \
               AND a.is_avatar = FALSE \
               AND a.deleted_at IS NULL \
               AND ((a.message_id IS NULL AND a.uploader_id = $2) OR (a.message_id IS NOT NULL AND m.deleted_at IS NULL)) \
               AND ($4::text IS NULL OR a.filename ILIKE $4 ESCAPE '\\') \
               AND ($5::text IS NULL OR LOWER(a.detected_mime) = $5) \
               AND ($6::text IS NULL OR LOWER(a.detected_mime) LIKE $6 ESCAPE '\\') \
               AND ($7::uuid IS NULL OR a.id < $7) \
             ORDER BY a.id DESC \
             LIMIT $8",
        )
        .bind(&accessible_channel_ids)
        .bind(auth.user_id.as_uuid())
        .bind(caller_is_admin)
        .bind(&filename_pattern)
        .bind(&mime_exact)
        .bind(&mime_prefix)
        .bind(query.before)
        .bind(fetch_limit)
        .fetch_all(&mut *conn)
        .await?
    };

    let has_more = rows.len() > limit;
    let slice = if has_more { &rows[..limit] } else { &rows[..] };
    let mut items = Vec::with_capacity(slice.len());
    for row in slice {
        items.push(SearchFileHitDto {
            id: AttachmentId::from_uuid(row.get("id")),
            channel_id: row
                .get::<Option<Uuid>, _>("channel_id")
                .map(ChannelId::from_uuid),
            channel_name: row.get("channel_name"),
            message_id: row
                .get::<Option<Uuid>, _>("message_id")
                .map(MessageId::from_uuid),
            uploader_id: UserId::from_uuid(row.get("uploader_id")),
            uploader_username: row.get("uploader_username"),
            filename: row.get("filename"),
            detected_mime: row.get("detected_mime"),
            size_bytes: row.get("size_bytes"),
            sha256: row.get("sha256"),
            encryption: parse_encryption_mode(&row.get::<String, _>("encryption"))?,
            has_thumbnail: row.get::<Option<String>, _>("thumb_storage_key").is_some(),
            width: row.get("width"),
            height: row.get("height"),
            created_at: row.get("created_at"),
        });
    }

    let next_cursor = if has_more {
        items.last().map(|hit| hit.id.as_uuid())
    } else {
        None
    };

    Ok(Json(Page {
        items,
        has_more,
        next_cursor,
    }))
}
