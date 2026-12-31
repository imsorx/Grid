use crate::auth::middleware::AuthUser;
use crate::error::ServerError;
use crate::routes::channels::{can_view_channel, list_channels_with_access, load_channel_access};
use crate::routes::messages::{hydrate_messages, MESSAGE_SELECT_COLS_M};
use crate::services::permissions::{has_workspace_perm, is_admin};
use crate::AppState;
use axum::extract::{Query, State};
use axum::Json;
use grid_proto::{Page, Permission, SearchMessageHitDto, SearchMessagesQuery};
use sqlx::Row;
use uuid::Uuid;

const DEFAULT_SEARCH_LIMIT: u32 = 25;
const MAX_SEARCH_LIMIT: u32 = 100;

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
    let (accessible_channel_ids, caller_is_admin) = if let Some(channel_id) = query.channel_id {
        let access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
        if !access.effective_perms.contains(Permission::SEARCH_MESSAGES) {
            return Err(ServerError::Forbidden(
                "insufficient permissions".to_string(),
            ));
        }
        (vec![channel_id.as_uuid()], access.caller_is_admin)
    } else {
        let caller_is_admin = is_admin(&mut *conn, auth.user_id).await?;
        let channels = list_channels_with_access(&mut conn, auth.user_id).await?;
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
            if !has_workspace_perm(&mut *conn, auth.user_id, Permission::SEARCH_MESSAGES).await? {
                return Err(ServerError::Forbidden(
                    "insufficient permissions".to_string(),
                ));
            }
            return Ok(Json(Page {
                items: Vec::new(),
                has_more: false,
                next_cursor: None,
            }));
        }

        (ids, caller_is_admin)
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
