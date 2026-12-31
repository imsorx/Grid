use crate::auth::middleware::{AuthUser, ClientIp};
use crate::error::ServerError;
use crate::routes::auth::load_user_profile;
use crate::routes::channels::{
    load_channel_access, parse_required_json, require_channel_not_archived,
};
use crate::routes::messages::require_not_timed_out;
use crate::services::audit::record_audit;
use crate::storage::media::{
    content_disposition_value, generate_thumbnail_with_mime, is_safe_inline_image, sniff_mime,
    CONTENT_SECURITY_POLICY_SANDBOX, MAX_THUMB_INPUT_BYTES,
};
use crate::storage::{
    attachment_path, chunk_dir_path, chunk_file_path, new_storage_key, relative_chunk_dir,
    remove_dir_quietly, remove_file_quietly, sanitize_filename, temp_assemble_path,
    write_file_atomic, write_temp_sibling,
};
use crate::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream;
use grid_proto::{
    AttachmentId, ChannelId, CreateUploadRequest, EncryptionMode, MessageId, Permission,
    UploadChunkResponse, UploadSessionDto, UploadStatus, UserId, UserProfile,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use std::path::PathBuf;
use time::{Duration, OffsetDateTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// Advisory transaction lock key guarding upload quota checks, reservations, and completions.
/// Distinct from `BOOTSTRAP_ADVISORY_LOCK_KEY` (`7_123_456_789`) and
/// `ADMIN_GUARD_LOCK_KEY` (`7_123_456_790`).
pub const UPLOAD_QUOTA_LOCK_KEY: i64 = 7_123_456_791;

/// Maximum raw avatar body size accepted by `POST /api/v1/me/avatar` (5 MiB).
pub const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;

const SNIFF_HEADER_BYTES: usize = 8192;
const STREAM_BUF_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentDto {
    pub id: AttachmentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<ChannelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    pub uploader_id: UserId,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_mime: Option<String>,
    pub size_bytes: i64,
    pub sha256: String,
    pub encryption: EncryptionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_meta: Option<serde_json::Value>,
    pub has_thumbnail: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
    pub is_avatar: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

async fn lock_upload_quota(conn: &mut PgConnection) -> Result<(), ServerError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(UPLOAD_QUOTA_LOCK_KEY)
        .execute(conn)
        .await?;
    Ok(())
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

fn normalize_sha256_hex(raw: Option<String>) -> Result<Option<String>, ServerError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim().to_ascii_lowercase();
            if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ServerError::Validation(
                    "expected_sha256 must be a 64-character hex string".to_string(),
                ));
            }
            Ok(Some(trimmed))
        }
    }
}

fn calc_total_chunks(expected_size: i64, chunk_size_bytes: i64) -> Result<u32, ServerError> {
    if expected_size < 0 {
        return Err(ServerError::Validation(
            "expected_size must be non-negative".to_string(),
        ));
    }
    if chunk_size_bytes <= 0 {
        return Err(ServerError::Internal("invalid chunk_size_bytes".to_string()));
    }
    if expected_size == 0 {
        return Ok(0);
    }
    let chunks = (expected_size - 1) / chunk_size_bytes + 1;
    u32::try_from(chunks)
        .map_err(|_| ServerError::PayloadTooLarge("file requires too many chunks".to_string()))
}

fn upload_status(
    completed_attachment_id: Option<Uuid>,
    expires_at: OffsetDateTime,
) -> UploadStatus {
    if completed_attachment_id.is_some() {
        UploadStatus::Completed
    } else if expires_at <= OffsetDateTime::now_utc() {
        UploadStatus::Expired
    } else {
        UploadStatus::Pending
    }
}

fn row_to_attachment_dto(row: &sqlx::postgres::PgRow) -> Result<AttachmentDto, ServerError> {
    Ok(AttachmentDto {
        id: AttachmentId::from_uuid(row.get("id")),
        channel_id: row
            .get::<Option<Uuid>, _>("channel_id")
            .map(ChannelId::from_uuid),
        message_id: row
            .get::<Option<Uuid>, _>("message_id")
            .map(MessageId::from_uuid),
        uploader_id: UserId::from_uuid(row.get("uploader_id")),
        filename: row.get("filename"),
        detected_mime: row.get("detected_mime"),
        size_bytes: row.get("size_bytes"),
        sha256: row.get("sha256"),
        encryption: parse_encryption_mode(&row.get::<String, _>("encryption"))?,
        encryption_meta: row.get("encryption_meta"),
        has_thumbnail: row.get::<Option<String>, _>("thumb_storage_key").is_some(),
        width: row.get("width"),
        height: row.get("height"),
        is_avatar: row.get("is_avatar"),
        created_at: row.get("created_at"),
    })
}

async fn load_attachment_dto(
    conn: &mut PgConnection,
    attachment_id: Uuid,
) -> Result<AttachmentDto, ServerError> {
    let row = sqlx::query(
        "SELECT id, channel_id, message_id, uploader_id, filename, detected_mime, \
                size_bytes, sha256, encryption::text AS encryption, encryption_meta, \
                thumb_storage_key, width, height, is_avatar, created_at \
         FROM attachments \
         WHERE id = $1",
    )
    .bind(attachment_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("attachment not found".to_string()))?;
    row_to_attachment_dto(&row)
}

async fn check_upload_quota(
    conn: &mut PgConnection,
    channel_id: Option<ChannelId>,
    new_bytes: i64,
    exclude_session_id: Option<Uuid>,
) -> Result<(), ServerError> {
    let ws = sqlx::query(
        "SELECT max_upload_bytes, global_storage_quota_bytes \
         FROM workspace_settings \
         WHERE id = 1",
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("workspace is not initialized".to_string()))?;

    let max_upload_bytes: i64 = ws.get("max_upload_bytes");
    let global_quota: Option<i64> = ws.get("global_storage_quota_bytes");

    if new_bytes > max_upload_bytes {
        return Err(ServerError::PayloadTooLarge(format!(
            "file exceeds max_upload_bytes ({max_upload_bytes})"
        )));
    }

    if let Some(cid) = channel_id {
        let ch_quota: Option<i64> =
            sqlx::query_scalar("SELECT storage_quota_bytes FROM channels WHERE id = $1")
                .bind(cid.as_uuid())
                .fetch_optional(&mut *conn)
                .await?
                .flatten();

        if let Some(quota) = ch_quota {
            let used: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(size_bytes), 0)::bigint \
                 FROM attachments \
                 WHERE channel_id = $1 AND deleted_at IS NULL",
            )
            .bind(cid.as_uuid())
            .fetch_one(&mut *conn)
            .await?;

            let pending: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(expected_size), 0)::bigint \
                 FROM upload_sessions \
                 WHERE channel_id = $1 \
                   AND completed_attachment_id IS NULL \
                   AND expires_at > now() \
                   AND ($2::uuid IS NULL OR id <> $2)",
            )
            .bind(cid.as_uuid())
            .bind(exclude_session_id)
            .fetch_one(&mut *conn)
            .await?;

            if i128::from(used) + i128::from(pending) + i128::from(new_bytes) > i128::from(quota) {
                return Err(ServerError::PayloadTooLarge(
                    "channel storage quota exceeded".to_string(),
                ));
            }
        }
    }

    if let Some(quota) = global_quota {
        let used: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(size_bytes), 0)::bigint \
             FROM attachments \
             WHERE deleted_at IS NULL",
        )
        .fetch_one(&mut *conn)
        .await?;

        let pending: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(expected_size), 0)::bigint \
             FROM upload_sessions \
             WHERE completed_attachment_id IS NULL \
               AND expires_at > now() \
               AND ($1::uuid IS NULL OR id <> $1)",
        )
        .bind(exclude_session_id)
        .fetch_one(&mut *conn)
        .await?;

        if i128::from(used) + i128::from(pending) + i128::from(new_bytes) > i128::from(quota) {
            return Err(ServerError::PayloadTooLarge(
                "global storage quota exceeded".to_string(),
            ));
        }
    }

    Ok(())
}

fn row_to_session_dto(
    row: &sqlx::postgres::PgRow,
    received_chunks: Vec<u32>,
) -> Result<UploadSessionDto, ServerError> {
    let expected_size: i64 = row.get("expected_size");
    let chunk_size_bytes: i64 = row.get("chunk_size_bytes");
    let completed_attachment_id: Option<Uuid> = row.get("completed_attachment_id");
    let expires_at: OffsetDateTime = row.get("expires_at");
    let total_chunks = calc_total_chunks(expected_size, chunk_size_bytes)?;

    Ok(UploadSessionDto {
        id: row.get("id"),
        uploader_id: UserId::from_uuid(row.get("uploader_id")),
        channel_id: row
            .get::<Option<Uuid>, _>("channel_id")
            .map(ChannelId::from_uuid),
        filename: row.get("filename"),
        expected_size,
        expected_sha256: row.get("expected_sha256"),
        encryption: parse_encryption_mode(&row.get::<String, _>("encryption"))?,
        encryption_meta: row.get("encryption_meta"),
        chunk_size_bytes,
        total_chunks,
        received_bytes: row.get("received_bytes"),
        received_chunks,
        status: upload_status(completed_attachment_id, expires_at),
        completed_attachment_id: completed_attachment_id.map(AttachmentId::from_uuid),
        expires_at,
        created_at: row.get("created_at"),
    })
}

pub async fn create_upload(
    State(state): State<AppState>,
    auth: AuthUser,
    body: Bytes,
) -> Result<(StatusCode, Json<UploadSessionDto>), ServerError> {
    // Reject timed-out callers before parsing the JSON payload.
    let mut conn = state.pool.acquire().await?;
    require_not_timed_out(&mut conn, auth.user_id).await?;
    drop(conn);

    let req: CreateUploadRequest = parse_required_json(&body, "create upload")?;
    let channel_id = req.channel_id.ok_or_else(|| {
        ServerError::Validation("channel_id is required for uploads".to_string())
    })?;

    // Check channel visibility and ATTACH_FILES before validating remaining fields so
    // private/DM channel existence is never leaked via 422 errors.
    let mut conn = state.pool.acquire().await?;
    let pre = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    if !pre.effective_perms.contains(Permission::ATTACH_FILES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_channel_not_archived(&pre.channel)?;
    drop(conn);

    let encryption = req.encryption.unwrap_or(EncryptionMode::None);
    if !state.config.e2ee_enabled && encryption == EncryptionMode::E2eeV1 {
        return Err(ServerError::FeatureDisabled(
            "end-to-end encryption is disabled on this server".to_string(),
        ));
    }

    let filename = sanitize_filename(&req.filename)?;
    let expected_sha256 = normalize_sha256_hex(req.expected_sha256)?;
    let chunk_size_bytes = i64::try_from(state.config.upload_chunk_bytes)
        .map_err(|_| ServerError::Internal("upload_chunk_bytes overflows i64".to_string()))?;
    let ttl_secs = i64::try_from(state.config.upload_session_ttl_secs)
        .map_err(|_| ServerError::Internal("upload_session_ttl_secs overflows i64".to_string()))?;
    let _total_chunks = calc_total_chunks(req.expected_size, chunk_size_bytes)?;

    let expires_at = OffsetDateTime::now_utc()
        .checked_add(Duration::seconds(ttl_secs))
        .ok_or_else(|| ServerError::Internal("upload expiry overflows timestamp".to_string()))?;

    let mut tx = state.pool.begin().await?;
    lock_upload_quota(&mut tx).await?;

    let access = load_channel_access(&mut tx, auth.user_id, channel_id, false).await?;
    if !access.effective_perms.contains(Permission::ATTACH_FILES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_not_timed_out(&mut tx, auth.user_id).await?;
    require_channel_not_archived(&access.channel)?;
    check_upload_quota(&mut tx, Some(channel_id), req.expected_size, None).await?;

    let session_id = Uuid::now_v7();
    let chunk_dir = relative_chunk_dir(session_id);
    let row = sqlx::query(
        "INSERT INTO upload_sessions \
             (id, uploader_id, channel_id, filename, expected_size, expected_sha256, \
              encryption, encryption_meta, received_bytes, chunk_dir, chunk_size_bytes, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7::encryption_mode, $8, 0, $9, $10, $11) \
         RETURNING id, uploader_id, channel_id, filename, expected_size, expected_sha256, \
                   encryption::text AS encryption, encryption_meta, chunk_size_bytes, \
                   received_bytes, expires_at, completed_attachment_id, created_at",
    )
    .bind(session_id)
    .bind(auth.user_id.as_uuid())
    .bind(channel_id.as_uuid())
    .bind(&filename)
    .bind(req.expected_size)
    .bind(&expected_sha256)
    .bind(encryption_mode_str(encryption))
    .bind(&req.encryption_meta)
    .bind(&chunk_dir)
    .bind(chunk_size_bytes)
    .bind(expires_at)
    .fetch_one(&mut *tx)
    .await?;

    let dto = row_to_session_dto(&row, Vec::new())?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

pub async fn get_upload(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(session_id): Path<Uuid>,
) -> Result<Json<UploadSessionDto>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let row = sqlx::query(
        "SELECT id, uploader_id, channel_id, filename, expected_size, expected_sha256, \
                encryption::text AS encryption, encryption_meta, chunk_size_bytes, \
                received_bytes, expires_at, completed_attachment_id, created_at \
         FROM upload_sessions \
         WHERE id = $1",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;

    let uploader_id = UserId::from_uuid(row.get("uploader_id"));
    if uploader_id != auth.user_id {
        return Err(ServerError::NotFound("upload session not found".to_string()));
    }
    if let Some(ch_uuid) = row.get::<Option<Uuid>, _>("channel_id") {
        let _access =
            load_channel_access(&mut conn, auth.user_id, ChannelId::from_uuid(ch_uuid), false)
                .await?;
    }

    let chunk_indices: Vec<i32> = sqlx::query_scalar(
        "SELECT chunk_index \
         FROM upload_session_chunks \
         WHERE session_id = $1 \
         ORDER BY chunk_index ASC",
    )
    .bind(session_id)
    .fetch_all(&mut *conn)
    .await?;
    let received_chunks: Vec<u32> = chunk_indices
        .into_iter()
        .filter_map(|i| u32::try_from(i).ok())
        .collect();

    Ok(Json(row_to_session_dto(&row, received_chunks)?))
}

pub async fn put_upload_chunk(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((session_id, chunk_index)): Path<(Uuid, u32)>,
    body: Bytes,
) -> Result<Json<UploadChunkResponse>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let pre = sqlx::query(
        "SELECT uploader_id, channel_id, expected_size, chunk_size_bytes, \
                expires_at, completed_attachment_id \
         FROM upload_sessions \
         WHERE id = $1",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;

    if UserId::from_uuid(pre.get("uploader_id")) != auth.user_id {
        return Err(ServerError::NotFound("upload session not found".to_string()));
    }
    let channel_id = pre
        .get::<Option<Uuid>, _>("channel_id")
        .map(ChannelId::from_uuid)
        .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;
    let access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;
    if !access.effective_perms.contains(Permission::ATTACH_FILES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_not_timed_out(&mut conn, auth.user_id).await?;

    let expected_size: i64 = pre.get("expected_size");
    let chunk_size_bytes: i64 = pre.get("chunk_size_bytes");
    let expires_at: OffsetDateTime = pre.get("expires_at");
    let completed: Option<Uuid> = pre.get("completed_attachment_id");
    drop(conn);

    if completed.is_some() {
        return Err(ServerError::Conflict(
            "upload session is already completed".to_string(),
        ));
    }
    if expires_at <= OffsetDateTime::now_utc() {
        return Err(ServerError::Conflict(
            "upload session has expired".to_string(),
        ));
    }

    let total_chunks = calc_total_chunks(expected_size, chunk_size_bytes)?;
    if chunk_index >= total_chunks {
        return Err(ServerError::Validation(
            "chunk index out of range".to_string(),
        ));
    }
    let chunk_len = i64::try_from(body.len())
        .map_err(|_| ServerError::PayloadTooLarge("chunk exceeds size limit".to_string()))?;
    if chunk_len > chunk_size_bytes {
        return Err(ServerError::PayloadTooLarge(
            "chunk exceeds configured chunk size".to_string(),
        ));
    }
    let expected_chunk_len = if chunk_index + 1 < total_chunks {
        chunk_size_bytes
    } else {
        expected_size - i64::from(chunk_index) * chunk_size_bytes
    };
    if chunk_len > expected_chunk_len {
        return Err(ServerError::PayloadTooLarge(
            "chunk exceeds expected upload size".to_string(),
        ));
    }
    if chunk_len != expected_chunk_len {
        return Err(ServerError::Validation(format!(
            "chunk {chunk_index} must be exactly {expected_chunk_len} bytes"
        )));
    }

    let chunk_sha256 = hex::encode(Sha256::digest(&body));
    let chunk_path = chunk_file_path(&state.config.data_dir, session_id, chunk_index);
    let tmp_path = write_temp_sibling(&chunk_path, &body).await?;

    let result = commit_upload_chunk(
        &state,
        auth.user_id,
        session_id,
        chunk_index,
        chunk_len,
        &chunk_sha256,
        total_chunks,
        &tmp_path,
        &chunk_path,
    )
    .await;
    if result.is_err() {
        remove_file_quietly(&tmp_path).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn commit_upload_chunk(
    state: &AppState,
    user_id: UserId,
    session_id: Uuid,
    chunk_index: u32,
    chunk_len: i64,
    chunk_sha256: &str,
    total_chunks: u32,
    tmp_path: &std::path::Path,
    chunk_path: &std::path::Path,
) -> Result<Json<UploadChunkResponse>, ServerError> {
    let chunk_idx_i32 = i32::try_from(chunk_index)
        .map_err(|_| ServerError::Validation("chunk index out of range".to_string()))?;

    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "SELECT uploader_id, channel_id, expires_at, completed_attachment_id \
         FROM upload_sessions \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;

    if UserId::from_uuid(row.get("uploader_id")) != user_id {
        return Err(ServerError::NotFound("upload session not found".to_string()));
    }
    let channel_id = row
        .get::<Option<Uuid>, _>("channel_id")
        .map(ChannelId::from_uuid)
        .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;
    let access = load_channel_access(&mut tx, user_id, channel_id, false).await?;
    if !access.effective_perms.contains(Permission::ATTACH_FILES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_not_timed_out(&mut tx, user_id).await?;

    if row.get::<Option<Uuid>, _>("completed_attachment_id").is_some() {
        return Err(ServerError::Conflict(
            "upload session is already completed".to_string(),
        ));
    }
    if row.get::<OffsetDateTime, _>("expires_at") <= OffsetDateTime::now_utc() {
        return Err(ServerError::Conflict(
            "upload session has expired".to_string(),
        ));
    }

    let existing = sqlx::query(
        "SELECT size_bytes, sha256 \
         FROM upload_session_chunks \
         WHERE session_id = $1 AND chunk_index = $2",
    )
    .bind(session_id)
    .bind(chunk_idx_i32)
    .fetch_optional(&mut *tx)
    .await?;

    let already_uploaded = if let Some(ex) = existing {
        let ex_size: i64 = ex.get("size_bytes");
        let ex_sha: String = ex.get("sha256");
        ex_size == chunk_len && ex_sha == chunk_sha256
    } else {
        false
    };

    if !already_uploaded {
        tokio::fs::rename(tmp_path, chunk_path)
            .await
            .map_err(|err| ServerError::Internal(format!("failed to commit chunk file: {err}")))?;

        sqlx::query(
            "INSERT INTO upload_session_chunks (session_id, chunk_index, size_bytes, sha256) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (session_id, chunk_index) \
             DO UPDATE SET size_bytes = EXCLUDED.size_bytes, sha256 = EXCLUDED.sha256, created_at = now()",
        )
        .bind(session_id)
        .bind(chunk_idx_i32)
        .bind(chunk_len)
        .bind(chunk_sha256)
        .execute(&mut *tx)
        .await?;
    } else {
        remove_file_quietly(tmp_path).await;
    }

    let received_bytes: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(size_bytes), 0)::bigint \
         FROM upload_session_chunks \
         WHERE session_id = $1",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query("UPDATE upload_sessions SET received_bytes = $1 WHERE id = $2")
        .bind(received_bytes)
        .bind(session_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;

    Ok(Json(UploadChunkResponse {
        session_id,
        chunk_index,
        size_bytes: chunk_len,
        sha256: chunk_sha256.to_string(),
        received_bytes,
        total_chunks,
        already_uploaded,
    }))
}

struct AssembledUpload {
    tmp_path: PathBuf,
    total_bytes: i64,
    sha256_hex: String,
    header_bytes: Vec<u8>,
}

async fn assemble_chunks(
    data_dir: &std::path::Path,
    session_id: Uuid,
    total_chunks: u32,
    expected_size: i64,
) -> Result<AssembledUpload, ServerError> {
    let dir = chunk_dir_path(data_dir, session_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|err| ServerError::Internal(format!("failed to prepare chunk dir: {err}")))?;
    let tmp_path = temp_assemble_path(data_dir, session_id);

    let res = async {
        let mut out = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(|err| ServerError::Internal(format!("failed to create assembly file: {err}")))?;
        let mut hasher = Sha256::new();
        let mut header_bytes = Vec::with_capacity(SNIFF_HEADER_BYTES);
        let mut buf = vec![0u8; STREAM_BUF_BYTES];
        let mut total_bytes: i64 = 0;

        for idx in 0..total_chunks {
            let chunk_path = chunk_file_path(data_dir, session_id, idx);
            let mut chunk_file = tokio::fs::File::open(&chunk_path).await.map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    ServerError::Conflict(
                        "missing chunk data on disk; please re-upload".to_string(),
                    )
                } else {
                    ServerError::Internal(format!("failed to read chunk file: {err}"))
                }
            })?;

            loop {
                let n = chunk_file
                    .read(&mut buf)
                    .await
                    .map_err(|err| ServerError::Internal(format!("failed to read chunk: {err}")))?;
                if n == 0 {
                    break;
                }
                let slice = &buf[..n];
                let n_i64 = i64::try_from(n).map_err(|_| {
                    ServerError::PayloadTooLarge("assembled file exceeds size limit".to_string())
                })?;
                total_bytes = total_bytes.checked_add(n_i64).ok_or_else(|| {
                    ServerError::PayloadTooLarge("assembled file exceeds size limit".to_string())
                })?;
                if total_bytes > expected_size {
                    return Err(ServerError::Validation(
                        "assembled upload exceeds expected_size".to_string(),
                    ));
                }
                if header_bytes.len() < SNIFF_HEADER_BYTES {
                    let take = (SNIFF_HEADER_BYTES - header_bytes.len()).min(n);
                    header_bytes.extend_from_slice(&slice[..take]);
                }
                hasher.update(slice);
                out.write_all(slice)
                    .await
                    .map_err(|err| ServerError::Internal(format!("failed to write assembly: {err}")))?;
            }
        }

        out.sync_data()
            .await
            .map_err(|err| ServerError::Internal(format!("failed to sync assembly: {err}")))?;

        if total_bytes != expected_size {
            return Err(ServerError::Validation(format!(
                "assembled size ({total_bytes}) does not match expected_size ({expected_size})"
            )));
        }

        Ok(AssembledUpload {
            tmp_path: tmp_path.clone(),
            total_bytes,
            sha256_hex: hex::encode(hasher.finalize()),
            header_bytes,
        })
    }
    .await;

    if res.is_err() {
        remove_file_quietly(&tmp_path).await;
    }
    res
}

pub async fn complete_upload(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(session_id): Path<Uuid>,
) -> Result<(StatusCode, Json<AttachmentDto>), ServerError> {
    let mut conn = state.pool.acquire().await?;
    let session_row = sqlx::query(
        "SELECT uploader_id, channel_id, filename, expected_size, expected_sha256, \
                encryption::text AS encryption, encryption_meta, chunk_size_bytes, \
                expires_at, completed_attachment_id \
         FROM upload_sessions \
         WHERE id = $1",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;

    if UserId::from_uuid(session_row.get("uploader_id")) != auth.user_id {
        return Err(ServerError::NotFound("upload session not found".to_string()));
    }
    let channel_id = session_row
        .get::<Option<Uuid>, _>("channel_id")
        .map(ChannelId::from_uuid)
        .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;
    let access = load_channel_access(&mut conn, auth.user_id, channel_id, false).await?;

    if let Some(existing_att_id) = session_row.get::<Option<Uuid>, _>("completed_attachment_id") {
        let dto = load_attachment_dto(&mut conn, existing_att_id).await?;
        return Ok((StatusCode::OK, Json(dto)));
    }

    if !access.effective_perms.contains(Permission::ATTACH_FILES) {
        return Err(ServerError::Forbidden(
            "insufficient permissions".to_string(),
        ));
    }
    require_not_timed_out(&mut conn, auth.user_id).await?;

    let expires_at: OffsetDateTime = session_row.get("expires_at");
    if expires_at <= OffsetDateTime::now_utc() {
        return Err(ServerError::Conflict(
            "upload session has expired".to_string(),
        ));
    }

    let filename: String = session_row.get("filename");
    let expected_size: i64 = session_row.get("expected_size");
    let expected_sha256: Option<String> = session_row.get("expected_sha256");
    let encryption = parse_encryption_mode(&session_row.get::<String, _>("encryption"))?;
    let encryption_meta: Option<serde_json::Value> = session_row.get("encryption_meta");
    let chunk_size_bytes: i64 = session_row.get("chunk_size_bytes");
    let total_chunks = calc_total_chunks(expected_size, chunk_size_bytes)?;

    let chunk_indices: Vec<i32> = sqlx::query_scalar(
        "SELECT chunk_index \
         FROM upload_session_chunks \
         WHERE session_id = $1 \
         ORDER BY chunk_index ASC",
    )
    .bind(session_id)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);

    if chunk_indices.len() != total_chunks as usize {
        return Err(ServerError::Validation(
            "upload is incomplete; missing chunks".to_string(),
        ));
    }
    for (expected_idx, actual_idx) in chunk_indices.into_iter().enumerate() {
        if actual_idx != expected_idx as i32 {
            return Err(ServerError::Validation(
                "upload is incomplete; missing chunks".to_string(),
            ));
        }
    }

    let assembled = assemble_chunks(
        &state.config.data_dir,
        session_id,
        total_chunks,
        expected_size,
    )
    .await?;

    if let Some(ref expected) = expected_sha256 {
        if assembled.sha256_hex != *expected {
            remove_file_quietly(&assembled.tmp_path).await;
            return Err(ServerError::Validation(
                "SHA-256 checksum mismatch".to_string(),
            ));
        }
    }

    let (detected_mime, thumb_result) = if encryption == EncryptionMode::None {
        let sniffed = sniff_mime(&assembled.header_bytes).map(str::to_string);
        let thumb = if let Some(ref mime) = sniffed {
            if is_safe_inline_image(mime) && assembled.total_bytes <= MAX_THUMB_INPUT_BYTES {
                match tokio::fs::read(&assembled.tmp_path).await {
                    Ok(raw_bytes) => {
                        let mime_owned = mime.clone();
                        let max_dim = state.config.thumb_max_dim;
                        match tokio::task::spawn_blocking(move || {
                            generate_thumbnail_with_mime(raw_bytes, &mime_owned, max_dim)
                        })
                        .await
                        {
                            Ok(res) => res,
                            Err(err) => {
                                tracing::warn!(error = %err, "thumbnail task failed");
                                None
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to read assembled image for thumbnail");
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        (sniffed, thumb)
    } else {
        (None, None)
    };

    let storage_key = new_storage_key();
    let final_path = attachment_path(&state.config.data_dir, &storage_key)?;
    let (thumb_storage_key, thumb_bytes, width, height) = match thumb_result {
        Some((png_bytes, w, h)) => (
            Some(new_storage_key()),
            Some(png_bytes),
            i32::try_from(w).ok(),
            i32::try_from(h).ok(),
        ),
        None => (None, None, None, None),
    };
    let thumb_path = match thumb_storage_key.as_deref() {
        Some(key) => Some(attachment_path(&state.config.data_dir, key)?),
        None => None,
    };

    let mut placed_final = false;
    let mut placed_thumb = false;

    let tx_result = async {
        let mut tx = state.pool.begin().await?;
        lock_upload_quota(&mut tx).await?;

        let locked = sqlx::query(
            "SELECT uploader_id, channel_id, expires_at, completed_attachment_id \
             FROM upload_sessions \
             WHERE id = $1 \
             FOR UPDATE",
        )
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;

        if UserId::from_uuid(locked.get("uploader_id")) != auth.user_id {
            return Err(ServerError::NotFound("upload session not found".to_string()));
        }
        let locked_ch_id = locked
            .get::<Option<Uuid>, _>("channel_id")
            .map(ChannelId::from_uuid)
            .ok_or_else(|| ServerError::NotFound("upload session not found".to_string()))?;
        let access = load_channel_access(&mut tx, auth.user_id, locked_ch_id, false).await?;

        if let Some(existing_att_id) = locked.get::<Option<Uuid>, _>("completed_attachment_id") {
            let dto = load_attachment_dto(&mut tx, existing_att_id).await?;
            tx.commit().await?;
            return Ok((StatusCode::OK, dto, false));
        }

        if !access.effective_perms.contains(Permission::ATTACH_FILES) {
            return Err(ServerError::Forbidden(
                "insufficient permissions".to_string(),
            ));
        }
        require_not_timed_out(&mut tx, auth.user_id).await?;
        if locked.get::<OffsetDateTime, _>("expires_at") <= OffsetDateTime::now_utc() {
            return Err(ServerError::Conflict(
                "upload session has expired".to_string(),
            ));
        }

        check_upload_quota(
            &mut tx,
            Some(locked_ch_id),
            assembled.total_bytes,
            Some(session_id),
        )
        .await?;

        if let (Some(ref tp), Some(ref bytes)) = (&thumb_path, &thumb_bytes) {
            write_file_atomic(tp, bytes).await?;
            placed_thumb = true;
        }
        if let Some(parent) = final_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|err| {
                ServerError::Internal(format!("failed to create upload dir: {err}"))
            })?;
        }
        tokio::fs::rename(&assembled.tmp_path, &final_path)
            .await
            .map_err(|err| ServerError::Internal(format!("failed to finalize upload file: {err}")))?;
        placed_final = true;

        let attachment_uuid = Uuid::now_v7();
        let inserted = sqlx::query(
            "INSERT INTO attachments \
                 (id, channel_id, message_id, uploader_id, filename, detected_mime, \
                  size_bytes, sha256, encryption, encryption_meta, storage_key, \
                  thumb_storage_key, width, height, is_avatar) \
             VALUES ($1, $2, NULL, $3, $4, $5, $6, $7, $8::encryption_mode, $9, $10, $11, $12, $13, FALSE) \
             RETURNING id, channel_id, message_id, uploader_id, filename, detected_mime, \
                       size_bytes, sha256, encryption::text AS encryption, encryption_meta, \
                       thumb_storage_key, width, height, is_avatar, created_at",
        )
        .bind(attachment_uuid)
        .bind(locked_ch_id.as_uuid())
        .bind(auth.user_id.as_uuid())
        .bind(&filename)
        .bind(&detected_mime)
        .bind(assembled.total_bytes)
        .bind(&assembled.sha256_hex)
        .bind(encryption_mode_str(encryption))
        .bind(&encryption_meta)
        .bind(&storage_key)
        .bind(&thumb_storage_key)
        .bind(width)
        .bind(height)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE upload_sessions \
             SET completed_attachment_id = $1, received_bytes = $2 \
             WHERE id = $3",
        )
        .bind(attachment_uuid)
        .bind(assembled.total_bytes)
        .bind(session_id)
        .execute(&mut *tx)
        .await?;

        record_audit(
            &mut *tx,
            Some(auth.user_id),
            "attachment.uploaded",
            "attachment",
            Some(attachment_uuid.to_string()),
            serde_json::json!({
                "channel_id": locked_ch_id.to_string(),
                "size_bytes": assembled.total_bytes,
                "detected_mime": detected_mime,
                "encryption": encryption_mode_str(encryption),
            }),
            ip_addr,
            Some(auth.device_id),
        )
        .await?;

        let dto = row_to_attachment_dto(&inserted)?;
        tx.commit().await?;
        Ok((StatusCode::CREATED, dto, true))
    }
    .await;

    match tx_result {
        Ok((status, dto, just_completed)) => {
            if just_completed {
                state.metrics.inc_uploads_completed();
                remove_dir_quietly(&chunk_dir_path(&state.config.data_dir, session_id)).await;
            } else {
                remove_file_quietly(&assembled.tmp_path).await;
            }
            Ok((status, Json(dto)))
        }
        Err(err) => {
            if placed_final {
                remove_file_quietly(&final_path).await;
            } else {
                remove_file_quietly(&assembled.tmp_path).await;
            }
            if placed_thumb {
                if let Some(ref tp) = thumb_path {
                    remove_file_quietly(tp).await;
                }
            }
            Err(err)
        }
    }
}

struct DownloadRow {
    filename: String,
    detected_mime: Option<String>,
    encryption: EncryptionMode,
    storage_key: String,
    thumb_storage_key: Option<String>,
    width: Option<i32>,
}

async fn load_authorized_attachment(
    conn: &mut PgConnection,
    viewer_id: UserId,
    attachment_id: AttachmentId,
) -> Result<DownloadRow, ServerError> {
    let row = sqlx::query(
        "SELECT a.channel_id, a.uploader_id, a.filename, a.detected_mime, \
                a.encryption::text AS encryption, a.storage_key, a.thumb_storage_key, \
                a.width, a.is_avatar \
         FROM attachments a \
         LEFT JOIN messages m ON m.id = a.message_id \
         WHERE a.id = $1 \
           AND a.deleted_at IS NULL \
           AND (a.message_id IS NULL OR m.deleted_at IS NULL)",
    )
    .bind(attachment_id.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("attachment not found".to_string()))?;

    let is_avatar: bool = row.get("is_avatar");
    if !is_avatar {
        if let Some(ch_uuid) = row.get::<Option<Uuid>, _>("channel_id") {
            let _access =
                load_channel_access(conn, viewer_id, ChannelId::from_uuid(ch_uuid), false).await?;
        } else if UserId::from_uuid(row.get("uploader_id")) != viewer_id {
            return Err(ServerError::NotFound("attachment not found".to_string()));
        }
    }

    Ok(DownloadRow {
        filename: row.get("filename"),
        detected_mime: row.get("detected_mime"),
        encryption: parse_encryption_mode(&row.get::<String, _>("encryption"))?,
        storage_key: row.get("storage_key"),
        thumb_storage_key: row.get("thumb_storage_key"),
        width: row.get("width"),
    })
}

fn build_safe_file_response(
    bytes: Vec<u8>,
    content_type: &str,
    disposition: &str,
) -> Result<Response, ServerError> {
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .map_err(|_| ServerError::Internal("invalid content-type header".to_string()))?,
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(disposition)
            .map_err(|_| ServerError::Internal("invalid content-disposition header".to_string()))?,
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY_SANDBOX),
    );
    Ok(response)
}

fn build_safe_stream_response(
    file: tokio::fs::File,
    content_length: u64,
    content_type: &str,
    disposition: &str,
) -> Result<Response, ServerError> {
    let body_stream = stream::unfold(
        (file, vec![0u8; STREAM_BUF_BYTES]),
        |(mut file, mut buf)| async move {
            match file.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    let chunk = Bytes::copy_from_slice(&buf[..n]);
                    Some((Ok::<Bytes, std::io::Error>(chunk), (file, buf)))
                }
                Err(err) => Some((Err(err), (file, buf))),
            }
        },
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_str(content_type)
                .map_err(|_| ServerError::Internal("invalid content-type header".to_string()))?,
        )
        .header(header::CONTENT_LENGTH, HeaderValue::from(content_length))
        .header(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(disposition).map_err(|_| {
                ServerError::Internal("invalid content-disposition header".to_string())
            })?,
        )
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        )
        .header(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CONTENT_SECURITY_POLICY_SANDBOX),
        )
        .body(Body::from_stream(body_stream))
        .map_err(|err| ServerError::Internal(format!("failed to build response: {err}")))
}

pub async fn get_attachment(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(attachment_id): Path<AttachmentId>,
) -> Result<Response, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let att = load_authorized_attachment(&mut conn, auth.user_id, attachment_id).await?;
    drop(conn);

    let path = attachment_path(&state.config.data_dir, &att.storage_key)?;
    let file = tokio::fs::File::open(&path).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ServerError::NotFound("attachment not found".to_string())
        } else {
            ServerError::Internal(format!("failed to open attachment: {err}"))
        }
    })?;
    let content_length = file
        .metadata()
        .await
        .map_err(|err| ServerError::Internal(format!("failed to stat attachment: {err}")))?
        .len();

    let serve_inline = att.encryption == EncryptionMode::None
        && att.width.is_some()
        && att
            .detected_mime
            .as_deref()
            .is_some_and(is_safe_inline_image);

    let (content_type, disposition) = if serve_inline {
        let mime = att.detected_mime.as_deref().unwrap_or("application/octet-stream");
        (mime, content_disposition_value("inline", &att.filename))
    } else {
        (
            "application/octet-stream",
            content_disposition_value("attachment", &att.filename),
        )
    };

    build_safe_stream_response(file, content_length, content_type, &disposition)
}

pub async fn get_attachment_thumb(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(attachment_id): Path<AttachmentId>,
) -> Result<Response, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let att = load_authorized_attachment(&mut conn, auth.user_id, attachment_id).await?;
    drop(conn);

    let thumb_key = att
        .thumb_storage_key
        .as_deref()
        .ok_or_else(|| ServerError::NotFound("thumbnail not found".to_string()))?;
    let path = attachment_path(&state.config.data_dir, thumb_key)?;
    let bytes = tokio::fs::read(&path).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ServerError::NotFound("thumbnail not found".to_string())
        } else {
            ServerError::Internal(format!("failed to read thumbnail: {err}"))
        }
    })?;

    build_safe_file_response(
        bytes,
        "image/png",
        &content_disposition_value("inline", "thumb.png"),
    )
}

pub async fn upload_avatar(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    body: Bytes,
) -> Result<Json<UserProfile>, ServerError> {
    if body.is_empty() {
        return Err(ServerError::Validation(
            "avatar image body must not be empty".to_string(),
        ));
    }
    if body.len() > MAX_AVATAR_BYTES {
        return Err(ServerError::PayloadTooLarge(
            "avatar exceeds 5 MiB limit".to_string(),
        ));
    }

    let sniffed = sniff_mime(&body).ok_or_else(|| {
        ServerError::Validation("avatar must be a valid PNG, JPEG, WebP, or GIF image".to_string())
    })?;
    if !is_safe_inline_image(sniffed) {
        return Err(ServerError::Validation(
            "avatar must be a valid PNG, JPEG, WebP, or GIF image".to_string(),
        ));
    }

    let raw_vec = body.to_vec();
    let mime_owned = sniffed.to_string();
    let avatar_max_dim = state.config.thumb_max_dim;
    let (png_bytes, orig_w, orig_h) = tokio::task::spawn_blocking(move || {
        generate_thumbnail_with_mime(raw_vec, &mime_owned, avatar_max_dim)
    })
    .await
    .map_err(|err| ServerError::Internal(format!("avatar processing failed: {err}")))?
    .ok_or_else(|| ServerError::Validation("invalid or unsupported avatar image".to_string()))?;

    let size_bytes = i64::try_from(png_bytes.len())
        .map_err(|_| ServerError::PayloadTooLarge("processed avatar exceeds limit".to_string()))?;
    let sha256_hex = hex::encode(Sha256::digest(&png_bytes));
    let storage_key = new_storage_key();
    let thumb_key = new_storage_key();
    let main_path = attachment_path(&state.config.data_dir, &storage_key)?;
    let thumb_path = attachment_path(&state.config.data_dir, &thumb_key)?;

    let mut wrote_main = false;
    let mut wrote_thumb = false;

    let result = async {
        let mut tx = state.pool.begin().await?;
        lock_upload_quota(&mut tx).await?;
        check_upload_quota(&mut tx, None, size_bytes, None).await?;

        let old_avatar_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT avatar_attachment_id FROM users WHERE id = $1 FOR UPDATE",
        )
        .bind(auth.user_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

        write_file_atomic(&main_path, &png_bytes).await?;
        wrote_main = true;
        write_file_atomic(&thumb_path, &png_bytes).await?;
        wrote_thumb = true;

        let att_uuid = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO attachments \
                 (id, channel_id, message_id, uploader_id, filename, detected_mime, \
                  size_bytes, sha256, encryption, encryption_meta, storage_key, \
                  thumb_storage_key, width, height, is_avatar) \
             VALUES ($1, NULL, NULL, $2, 'avatar.png', 'image/png', $3, $4, 'none', NULL, $5, $6, $7, $8, TRUE)",
        )
        .bind(att_uuid)
        .bind(auth.user_id.as_uuid())
        .bind(size_bytes)
        .bind(&sha256_hex)
        .bind(&storage_key)
        .bind(&thumb_key)
        .bind(i32::try_from(orig_w).ok())
        .bind(i32::try_from(orig_h).ok())
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE users SET avatar_attachment_id = $1, updated_at = now() WHERE id = $2",
        )
        .bind(att_uuid)
        .bind(auth.user_id.as_uuid())
        .execute(&mut *tx)
        .await?;

        if let Some(prev_id) = old_avatar_id {
            sqlx::query(
                "UPDATE attachments \
                 SET deleted_at = now() \
                 WHERE id = $1 AND uploader_id = $2 AND is_avatar = TRUE AND deleted_at IS NULL",
            )
            .bind(prev_id)
            .bind(auth.user_id.as_uuid())
            .execute(&mut *tx)
            .await?;
        }

        record_audit(
            &mut *tx,
            Some(auth.user_id),
            "user.avatar_updated",
            "user",
            Some(auth.user_id.to_string()),
            serde_json::json!({ "attachment_id": att_uuid.to_string() }),
            ip_addr,
            Some(auth.device_id),
        )
        .await?;

        let profile = load_user_profile(&mut tx, auth.user_id.as_uuid()).await?;
        tx.commit().await?;
        Ok(profile)
    }
    .await;

    match result {
        Ok(profile) => Ok(Json(profile)),
        Err(err) => {
            if wrote_main {
                remove_file_quietly(&main_path).await;
            }
            if wrote_thumb {
                remove_file_quietly(&thumb_path).await;
            }
            Err(err)
        }
    }
}
