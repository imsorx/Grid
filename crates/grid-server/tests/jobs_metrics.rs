mod common;

use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::TestDb;
use futures_util::{SinkExt, StreamExt};
use grid_proto::{
    ChannelDto, ChannelKind, ClientFrame, CreateChannelRequest, CreateMessageRequest,
    CreateUploadRequest, DeviceInfoInput, LoginRequest, LoginResponse, MessageDto, RegisterRequest,
    RegisterResponse, ServerEnvelope, ServerFrame, UploadSessionDto, WS_PROTOCOL_VERSION,
};
use grid_server::admin::create_invite;
use grid_server::services::events::append_event;
use grid_server::services::jobs::{run_maintenance_cycle, run_maintenance_cycle_with_grace, spawn_maintenance_loop};
use grid_server::storage::{attachment_path, chunk_dir_path, new_storage_key};
use grid_server::{bootstrap_workspace, build_router, AppState, BootstrapAdmin, Config};
use serde::Serialize;
use sqlx::PgPool;
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use time::OffsetDateTime;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;
use uuid::Uuid;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn test_config(data_dir: &Path, metrics_enabled: bool) -> Config {
    let env = HashMap::from([
        (
            "GRID_DATABASE_URL".to_string(),
            "postgres://grid:unused@127.0.0.1:5432/grid".to_string(),
        ),
        (
            "GRID_JWT_SECRET".to_string(),
            "test-jwt-secret-for-jobs-metrics-suite".to_string(),
        ),
        ("GRID_MASTER_KEY".to_string(), "7c".repeat(32)),
    ]);
    let mut cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned())
        .expect("build test config");
    cfg.data_dir = data_dir.to_path_buf();
    cfg.metrics_enabled = metrics_enabled;
    cfg.rate_limit_enabled = false;
    cfg.upload_chunk_bytes = 64 * 1024;
    cfg.job_interval_secs = 1;
    cfg
}

fn device(name: &str) -> DeviceInfoInput {
    DeviceInfoInput {
        name: name.to_string(),
        platform: "linux".to_string(),
    }
}

async fn setup_workspace(pool: &PgPool) -> (Uuid, Uuid) {
    let outcome = bootstrap_workspace(
        pool,
        "Jobs Lab",
        Some(BootstrapAdmin {
            username: "admin_root".to_string(),
            password: "admin-password-123".to_string(),
            display_name: Some("Root Admin".to_string()),
        }),
    )
    .await
    .expect("bootstrap workspace");
    (outcome.admin_user_id.as_uuid(), outcome.general_channel_id.as_uuid())
}

async fn send_request<T: Serialize>(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    peer: Option<SocketAddr>,
    extra_headers: &[(&str, &str)],
    body: Option<&T>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let req_body = match body {
        Some(val) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(val).expect("serialize request body"))
        }
        None => Body::empty(),
    };
    let mut req = builder.body(req_body).expect("build request");
    if let Some(addr) = peer {
        req.extensions_mut().insert(ConnectInfo(addr));
    }
    let res = app.clone().oneshot(req).await.expect("dispatch request");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = to_bytes(res.into_body(), 2 * 1024 * 1024)
        .await
        .expect("read response body");
    (status, headers, bytes.to_vec())
}

async fn send_bytes(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    bytes: Vec<u8>,
) -> StatusCode {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let req = builder.body(Body::from(bytes)).expect("build request");
    app.clone().oneshot(req).await.expect("dispatch request").status()
}

async fn login_admin(app: &Router) -> String {
    let (status, _, body) = send_request(
        app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some("127.0.0.1:40001".parse().unwrap()),
        &[],
        Some(&LoginRequest {
            username: "admin_root".to_string(),
            password: "admin-password-123".to_string(),
            device: device("admin-cli"),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let resp: LoginResponse = serde_json::from_slice(&body).expect("parse login response");
    resp.tokens.expect("login tokens").access_token
}

async fn register_member(pool: &PgPool, app: &Router, username: &str) -> (Uuid, String) {
    let invite = create_invite(pool, Some("Member"), Some(1), Some(24))
        .await
        .expect("create invite");
    let (status, _, body) = send_request(
        app,
        Method::POST,
        "/api/v1/auth/register",
        None,
        Some("127.0.0.1:40002".parse().unwrap()),
        &[],
        Some(&RegisterRequest {
            username: username.to_string(),
            display_name: Some(username.to_string()),
            email: None,
            password: "member-password-123".to_string(),
            invite_code: Some(invite),
            device: device(username),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let resp: RegisterResponse = serde_json::from_slice(&body).expect("parse register response");
    (
        resp.user.id.as_uuid(),
        resp.tokens.expect("register tokens").access_token,
    )
}

async fn create_attachment_with_files(
    pool: &PgPool,
    data_dir: &Path,
    channel_id: Option<Uuid>,
    message_id: Option<Uuid>,
    uploader_id: Uuid,
    deleted_days_ago: Option<i64>,
    is_avatar: bool,
) -> (Uuid, PathBuf, PathBuf) {
    let att_id = Uuid::now_v7();
    let storage_key = new_storage_key();
    let thumb_key = new_storage_key();
    let main_path = attachment_path(data_dir, &storage_key).expect("main path");
    let thumb_path = attachment_path(data_dir, &thumb_key).expect("thumb path");
    fs::create_dir_all(main_path.parent().unwrap()).expect("create main dir");
    fs::create_dir_all(thumb_path.parent().unwrap()).expect("create thumb dir");
    fs::write(&main_path, b"attachment-body").expect("write main file");
    fs::write(&thumb_path, b"thumb-body").expect("write thumb file");

    let deleted_at = deleted_days_ago.map(|secs_or_days| {
        OffsetDateTime::now_utc() - time::Duration::seconds(secs_or_days)
    });

    sqlx::query(
        "INSERT INTO attachments \
             (id, channel_id, message_id, uploader_id, filename, detected_mime, \
              size_bytes, sha256, encryption, storage_key, thumb_storage_key, is_avatar, deleted_at) \
         VALUES ($1, $2, $3, $4, $5, 'image/png', 15, $6, 'none', $7, $8, $9, $10)",
    )
    .bind(att_id)
    .bind(channel_id)
    .bind(message_id)
    .bind(uploader_id)
    .bind(format!("{att_id}.png"))
    .bind("00".repeat(32))
    .bind(&storage_key)
    .bind(&thumb_key)
    .bind(is_avatar)
    .bind(deleted_at)
    .execute(pool)
    .await
    .expect("insert attachment");

    (att_id, main_path, thumb_path)
}

async fn insert_message(
    pool: &PgPool,
    channel_id: Uuid,
    author_id: Uuid,
    body: &str,
    age_days: i64,
    pinned: bool,
    thread_root_id: Option<Uuid>,
) -> Uuid {
    let id = Uuid::now_v7();
    let created_at = OffsetDateTime::now_utc() - time::Duration::days(age_days);
    let pinned_at = pinned.then_some(created_at);
    sqlx::query(
        "INSERT INTO messages \
             (id, channel_id, author_id, thread_root_id, encryption, body, pinned_at, created_at) \
         VALUES ($1, $2, $3, $4, 'none', $5, $6, $7)",
    )
    .bind(id)
    .bind(channel_id)
    .bind(author_id)
    .bind(thread_root_id)
    .bind(body)
    .bind(pinned_at)
    .bind(created_at)
    .execute(pool)
    .await
    .expect("insert message");
    id
}

async fn insert_audit_log(pool: &PgPool, actor_id: Uuid, action: &str, age_days: i64) -> Uuid {
    let id = Uuid::now_v7();
    let created_at = OffsetDateTime::now_utc() - time::Duration::days(age_days);
    sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, created_at) \
         VALUES ($1, $2, $3, 'test', $4)",
    )
    .bind(id)
    .bind(actor_id)
    .bind(action)
    .bind(created_at)
    .execute(pool)
    .await
    .expect("insert audit log");
    id
}

async fn message_exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM messages WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("check message exists")
}

async fn attachment_exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM attachments WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("check attachment exists")
}

async fn audit_exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM audit_logs WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("check audit exists")
}

fn parse_metric(body: &str, metric_name: &str) -> u64 {
    for line in body.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let (Some(name), Some(val)) = (parts.next(), parts.next()) {
            if name == metric_name {
                return val.parse::<u64>().expect("parse metric value");
            }
        }
    }
    panic!("metric {metric_name} not found in:\n{body}");
}

#[tokio::test]
async fn maintenance_cleans_expired_upload_sessions_and_chunk_dirs() {
    let db = TestDb::new().await;
    let temp = TempDirGuard::new("grid_jobs_uploads");
    let sentinel_dir = TempDirGuard::new("grid_jobs_sentinel");
    let sentinel_file = sentinel_dir.path().join("keep.txt");
    fs::write(&sentinel_file, b"do-not-delete").expect("write sentinel");

    let (admin_id, general_id) = setup_workspace(&db.pool).await;

    // Expired uncompleted session with a poisoned DB `chunk_dir`.
    let expired_id = Uuid::now_v7();
    let expired_chunk_dir = chunk_dir_path(temp.path(), expired_id);
    fs::create_dir_all(&expired_chunk_dir).expect("create expired chunk dir");
    fs::write(expired_chunk_dir.join("00000000"), b"chunk").expect("write expired chunk");

    sqlx::query(
        "INSERT INTO upload_sessions \
             (id, uploader_id, channel_id, filename, expected_size, received_bytes, \
              chunk_dir, chunk_size_bytes, expires_at) \
         VALUES ($1, $2, $3, 'expired.bin', 100, 5, $4, 1024, now() - interval '2 hours')",
    )
    .bind(expired_id)
    .bind(admin_id)
    .bind(general_id)
    .bind(sentinel_dir.path().to_string_lossy().as_ref())
    .execute(&db.pool)
    .await
    .expect("insert expired session");

    // Active uncompleted session must survive.
    let active_id = Uuid::now_v7();
    let active_chunk_dir = chunk_dir_path(temp.path(), active_id);
    fs::create_dir_all(&active_chunk_dir).expect("create active chunk dir");
    fs::write(active_chunk_dir.join("00000000"), b"chunk").expect("write active chunk");

    sqlx::query(
        "INSERT INTO upload_sessions \
             (id, uploader_id, channel_id, filename, expected_size, received_bytes, \
              chunk_dir, chunk_size_bytes, expires_at) \
         VALUES ($1, $2, $3, 'active.bin', 100, 5, 'ignored', 1024, now() + interval '2 hours')",
    )
    .bind(active_id)
    .bind(admin_id)
    .bind(general_id)
    .execute(&db.pool)
    .await
    .expect("insert active session");

    // Expired completed session must survive.
    let (completed_att_id, _, _) =
        create_attachment_with_files(&db.pool, temp.path(), Some(general_id), None, admin_id, None, false).await;
    let completed_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO upload_sessions \
             (id, uploader_id, channel_id, filename, expected_size, received_bytes, \
              chunk_dir, chunk_size_bytes, expires_at, completed_attachment_id) \
         VALUES ($1, $2, $3, 'done.bin', 15, 15, 'ignored', 1024, now() - interval '2 hours', $4)",
    )
    .bind(completed_id)
    .bind(admin_id)
    .bind(general_id)
    .bind(completed_att_id)
    .execute(&db.pool)
    .await
    .expect("insert completed session");

    // Expired uncompleted session whose chunk_dir cannot be removed as a directory (ENOTDIR)
    // must keep its DB row so a future cycle retries after the filesystem issue is cleared.
    let failing_id = Uuid::now_v7();
    let failing_chunk_path = chunk_dir_path(temp.path(), failing_id);
    fs::create_dir_all(failing_chunk_path.parent().unwrap()).expect("create chunks parent");
    fs::write(&failing_chunk_path, b"not-a-directory").expect("write blocking file");
    sqlx::query(
        "INSERT INTO upload_sessions \
             (id, uploader_id, channel_id, filename, expected_size, received_bytes, \
              chunk_dir, chunk_size_bytes, expires_at) \
         VALUES ($1, $2, $3, 'failing.bin', 100, 5, 'ignored', 1024, now() - interval '2 hours')",
    )
    .bind(failing_id)
    .bind(admin_id)
    .bind(general_id)
    .execute(&db.pool)
    .await
    .expect("insert failing session");

    let report = run_maintenance_cycle(&db.pool, temp.path(), 50_000)
        .await
        .expect("run maintenance cycle");

    assert_eq!(report.expired_upload_sessions_deleted, 1);
    assert!(!expired_chunk_dir.exists(), "real chunk dir must be removed");
    assert!(sentinel_file.exists(), "poisoned chunk_dir must NEVER be touched");
    assert!(active_chunk_dir.exists(), "active chunk dir must survive");
    assert!(
        failing_chunk_path.exists(),
        "unremovable path must remain for inspection/retry"
    );

    let remaining_ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM upload_sessions ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .expect("query sessions");
    assert!(!remaining_ids.contains(&expired_id));
    assert!(
        remaining_ids.contains(&failing_id),
        "DB row must be retained when chunk dir removal fails"
    );
    assert!(remaining_ids.contains(&active_id));
    assert!(remaining_ids.contains(&completed_id));

    // Once the filesystem path becomes a normal directory, the next cycle cleans both disk and DB.
    fs::remove_file(&failing_chunk_path).expect("remove blocking file");
    fs::create_dir_all(&failing_chunk_path).expect("create failing chunk dir");
    fs::write(failing_chunk_path.join("00000000"), b"chunk").expect("write chunk");
    let retry_report = run_maintenance_cycle(&db.pool, temp.path(), 50_000)
        .await
        .expect("run retry maintenance cycle");
    assert_eq!(retry_report.expired_upload_sessions_deleted, 1);
    assert!(!failing_chunk_path.exists());
    let after_retry_ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM upload_sessions ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .expect("query sessions after retry");
    assert!(!after_retry_ids.contains(&failing_id));
    assert!(after_retry_ids.contains(&active_id));
    assert!(after_retry_ids.contains(&completed_id));

    db.cleanup().await;
}

#[tokio::test]
async fn maintenance_cleans_soft_deleted_attachments_respecting_grace_and_avatar_refs() {
    let db = TestDb::new().await;
    let temp = TempDirGuard::new("grid_jobs_soft_att");
    let sentinel_dir = TempDirGuard::new("grid_jobs_att_sentinel");
    let sentinel_file = sentinel_dir.path().join("secret.txt");
    fs::write(&sentinel_file, b"secret").expect("write sentinel");

    let (admin_id, general_id) = setup_workspace(&db.pool).await;

    let (old_id, old_main, old_thumb) = create_attachment_with_files(
        &db.pool,
        temp.path(),
        Some(general_id),
        None,
        admin_id,
        Some(7200),
        false,
    )
    .await;
    let (recent_id, recent_main, recent_thumb) = create_attachment_with_files(
        &db.pool,
        temp.path(),
        Some(general_id),
        None,
        admin_id,
        Some(300),
        false,
    )
    .await;
    let (avatar_id, avatar_main, avatar_thumb) = create_attachment_with_files(
        &db.pool,
        temp.path(),
        None,
        None,
        admin_id,
        Some(7200),
        true,
    )
    .await;
    sqlx::query("UPDATE users SET avatar_attachment_id = $1 WHERE id = $2")
        .bind(avatar_id)
        .bind(admin_id)
        .execute(&db.pool)
        .await
        .expect("set user avatar");

    let (icon_id, icon_main, icon_thumb) = create_attachment_with_files(
        &db.pool,
        temp.path(),
        None,
        None,
        admin_id,
        Some(7200),
        true,
    )
    .await;
    sqlx::query("UPDATE workspace_settings SET icon_attachment_id = $1 WHERE id = 1")
        .bind(icon_id)
        .execute(&db.pool)
        .await
        .expect("set workspace icon");

    let bad_att_id = Uuid::now_v7();
    let bad_key = format!("../../../{}", sentinel_file.display().to_string().trim_start_matches('/'));
    sqlx::query(
        "INSERT INTO attachments \
             (id, channel_id, uploader_id, filename, size_bytes, sha256, encryption, storage_key, deleted_at) \
         VALUES ($1, $2, $3, 'evil.txt', 6, $4, 'none', $5, now() - interval '2 hours')",
    )
    .bind(bad_att_id)
    .bind(general_id)
    .bind(admin_id)
    .bind("11".repeat(32))
    .bind(&bad_key)
    .execute(&db.pool)
    .await
    .expect("insert traversal attachment");

    let report = run_maintenance_cycle(&db.pool, temp.path(), 50_000)
        .await
        .expect("run maintenance");
    assert_eq!(report.soft_deleted_attachments_purged, 1);

    assert!(!attachment_exists(&db.pool, old_id).await);
    assert!(!old_main.exists());
    assert!(!old_thumb.exists());

    assert!(attachment_exists(&db.pool, recent_id).await);
    assert!(recent_main.exists());
    assert!(recent_thumb.exists());

    assert!(attachment_exists(&db.pool, avatar_id).await);
    assert!(avatar_main.exists());
    assert!(avatar_thumb.exists());

    assert!(attachment_exists(&db.pool, icon_id).await);
    assert!(icon_main.exists());
    assert!(icon_thumb.exists());

    assert!(attachment_exists(&db.pool, bad_att_id).await);
    assert!(sentinel_file.exists());

    // Zero grace purges the recently soft-deleted attachment immediately.
    let report2 = run_maintenance_cycle_with_grace(&db.pool, temp.path(), 50_000, 0)
        .await
        .expect("run maintenance zero grace");
    assert_eq!(report2.soft_deleted_attachments_purged, 1);
    assert!(!attachment_exists(&db.pool, recent_id).await);
    assert!(!recent_main.exists());
    assert!(!recent_thumb.exists());

    db.cleanup().await;
}

#[tokio::test]
async fn retention_days_hard_deletes_old_unpinned_channel_messages_and_files_but_keeps_pins_dms_and_audit_logs() {
    let db = TestDb::new().await;
    let temp = TempDirGuard::new("grid_jobs_retention");
    let (admin_id, general_id) = setup_workspace(&db.pool).await;

    let dm_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, kind, name, created_by) VALUES ($1, 'dm', 'dm-1', $2)",
    )
    .bind(dm_id)
    .bind(admin_id)
    .execute(&db.pool)
    .await
    .expect("create dm");

    let gdm_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, kind, name, created_by) VALUES ($1, 'group_dm', 'gdm-1', $2)",
    )
    .bind(gdm_id)
    .bind(admin_id)
    .execute(&db.pool)
    .await
    .expect("create group_dm");

    let old_chan_msg = insert_message(&db.pool, general_id, admin_id, "old unpinned", 40, false, None).await;
    let (old_chan_att, old_chan_main, old_chan_thumb) = create_attachment_with_files(
        &db.pool,
        temp.path(),
        Some(general_id),
        Some(old_chan_msg),
        admin_id,
        None,
        false,
    )
    .await;

    let old_pinned_msg = insert_message(&db.pool, general_id, admin_id, "old pinned", 40, true, None).await;
    let (old_pin_att, old_pin_main, old_pin_thumb) = create_attachment_with_files(
        &db.pool,
        temp.path(),
        Some(general_id),
        Some(old_pinned_msg),
        admin_id,
        None,
        false,
    )
    .await;

    let new_chan_msg = insert_message(&db.pool, general_id, admin_id, "new unpinned", 5, false, None).await;

    // FK safety: old unpinned root with old pinned reply -> root and pinned reply survive, old unpinned reply deleted.
    let root_with_pinned = insert_message(&db.pool, general_id, admin_id, "root pinned reply", 40, false, None).await;
    let pinned_reply = insert_message(&db.pool, general_id, admin_id, "pinned reply", 40, true, Some(root_with_pinned)).await;
    let unpinned_reply = insert_message(&db.pool, general_id, admin_id, "unpinned reply", 40, false, Some(root_with_pinned)).await;

    // FK safety: old unpinned root with new unpinned reply -> both survive.
    let root_with_new = insert_message(&db.pool, general_id, admin_id, "root new reply", 40, false, None).await;
    let new_reply = insert_message(&db.pool, general_id, admin_id, "new reply", 5, false, Some(root_with_new)).await;

    // Old unpinned root with only old unpinned reply -> both deleted.
    let fully_expired_root = insert_message(&db.pool, general_id, admin_id, "expired root", 40, false, None).await;
    let fully_expired_reply = insert_message(&db.pool, general_id, admin_id, "expired reply", 40, false, Some(fully_expired_root)).await;

    // DMs, group DMs, and audit logs must NOT be touched by retention_days.
    let old_dm_msg = insert_message(&db.pool, dm_id, admin_id, "old dm", 40, false, None).await;
    let (old_dm_att, old_dm_main, old_dm_thumb) = create_attachment_with_files(
        &db.pool,
        temp.path(),
        Some(dm_id),
        Some(old_dm_msg),
        admin_id,
        None,
        false,
    )
    .await;
    let old_gdm_msg = insert_message(&db.pool, gdm_id, admin_id, "old gdm", 40, false, None).await;
    let old_audit = insert_audit_log(&db.pool, admin_id, "test.keep", 40).await;

    // With NULL defaults, nothing is pruned.
    let noop = run_maintenance_cycle(&db.pool, temp.path(), 50_000)
        .await
        .expect("noop retention run");
    assert_eq!(noop.channel_messages_pruned, 0);
    assert_eq!(noop.dm_messages_pruned, 0);
    assert_eq!(noop.audit_logs_pruned, 0);
    assert!(message_exists(&db.pool, old_chan_msg).await);

    sqlx::query("UPDATE workspace_settings SET retention_days = 30 WHERE id = 1")
        .execute(&db.pool)
        .await
        .expect("set retention_days");

    let report = run_maintenance_cycle(&db.pool, temp.path(), 50_000)
        .await
        .expect("run retention cycle");

    assert_eq!(report.channel_messages_pruned, 4);
    assert_eq!(report.retention_attachments_purged, 1);
    assert_eq!(report.dm_messages_pruned, 0);
    assert_eq!(report.audit_logs_pruned, 0);

    // Purged items.
    assert!(!message_exists(&db.pool, old_chan_msg).await);
    assert!(!attachment_exists(&db.pool, old_chan_att).await);
    assert!(!old_chan_main.exists());
    assert!(!old_chan_thumb.exists());
    assert!(!message_exists(&db.pool, unpinned_reply).await);
    assert!(!message_exists(&db.pool, fully_expired_root).await);
    assert!(!message_exists(&db.pool, fully_expired_reply).await);

    // Preserved items.
    assert!(message_exists(&db.pool, old_pinned_msg).await);
    assert!(attachment_exists(&db.pool, old_pin_att).await);
    assert!(old_pin_main.exists());
    assert!(old_pin_thumb.exists());
    assert!(message_exists(&db.pool, new_chan_msg).await);
    assert!(message_exists(&db.pool, root_with_pinned).await);
    assert!(message_exists(&db.pool, pinned_reply).await);
    assert!(message_exists(&db.pool, root_with_new).await);
    assert!(message_exists(&db.pool, new_reply).await);
    assert!(message_exists(&db.pool, old_dm_msg).await);
    assert!(attachment_exists(&db.pool, old_dm_att).await);
    assert!(old_dm_main.exists());
    assert!(old_dm_thumb.exists());
    assert!(message_exists(&db.pool, old_gdm_msg).await);
    assert!(audit_exists(&db.pool, old_audit).await);

    db.cleanup().await;
}

#[tokio::test]
async fn dm_retention_and_audit_retention_operate_independently() {
    let db = TestDb::new().await;
    let temp = TempDirGuard::new("grid_jobs_dm_audit");
    let (admin_id, general_id) = setup_workspace(&db.pool).await;

    let dm_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, kind, name, created_by) VALUES ($1, 'dm', 'dm-1', $2)",
    )
    .bind(dm_id)
    .bind(admin_id)
    .execute(&db.pool)
    .await
    .expect("create dm");

    let gdm_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, kind, name, created_by) VALUES ($1, 'group_dm', 'gdm-1', $2)",
    )
    .bind(gdm_id)
    .bind(admin_id)
    .execute(&db.pool)
    .await
    .expect("create group_dm");

    let old_chan = insert_message(&db.pool, general_id, admin_id, "old chan", 20, false, None).await;
    let old_dm = insert_message(&db.pool, dm_id, admin_id, "old dm", 20, false, None).await;
    let (old_dm_att, old_dm_main, old_dm_thumb) = create_attachment_with_files(
        &db.pool,
        temp.path(),
        Some(dm_id),
        Some(old_dm),
        admin_id,
        None,
        false,
    )
    .await;
    let old_pinned_dm = insert_message(&db.pool, dm_id, admin_id, "pinned dm", 20, true, None).await;
    let old_gdm = insert_message(&db.pool, gdm_id, admin_id, "old gdm", 20, false, None).await;
    let new_dm = insert_message(&db.pool, dm_id, admin_id, "new dm", 2, false, None).await;
    let old_audit = insert_audit_log(&db.pool, admin_id, "test.old", 20).await;
    let new_audit = insert_audit_log(&db.pool, admin_id, "test.new", 2).await;

    // Enable ONLY dm_retention_days.
    sqlx::query("UPDATE workspace_settings SET dm_retention_days = 10 WHERE id = 1")
        .execute(&db.pool)
        .await
        .expect("set dm_retention_days");

    let r1 = run_maintenance_cycle(&db.pool, temp.path(), 50_000)
        .await
        .expect("run dm retention");
    assert_eq!(r1.dm_messages_pruned, 2);
    assert_eq!(r1.retention_attachments_purged, 1);
    assert_eq!(r1.channel_messages_pruned, 0);
    assert_eq!(r1.audit_logs_pruned, 0);

    assert!(!message_exists(&db.pool, old_dm).await);
    assert!(!attachment_exists(&db.pool, old_dm_att).await);
    assert!(!old_dm_main.exists());
    assert!(!old_dm_thumb.exists());
    assert!(!message_exists(&db.pool, old_gdm).await);
    assert!(message_exists(&db.pool, old_pinned_dm).await);
    assert!(message_exists(&db.pool, new_dm).await);
    assert!(message_exists(&db.pool, old_chan).await);
    assert!(audit_exists(&db.pool, old_audit).await);
    assert!(audit_exists(&db.pool, new_audit).await);

    // Enable ONLY audit_retention_days.
    sqlx::query(
        "UPDATE workspace_settings SET dm_retention_days = NULL, audit_retention_days = 10 WHERE id = 1",
    )
    .execute(&db.pool)
    .await
    .expect("set audit_retention_days");

    let r2 = run_maintenance_cycle(&db.pool, temp.path(), 50_000)
        .await
        .expect("run audit retention");
    assert_eq!(r2.audit_logs_pruned, 1);
    assert_eq!(r2.dm_messages_pruned, 0);
    assert_eq!(r2.channel_messages_pruned, 0);

    assert!(!audit_exists(&db.pool, old_audit).await);
    assert!(audit_exists(&db.pool, new_audit).await);
    assert!(message_exists(&db.pool, old_chan).await);
    assert!(message_exists(&db.pool, old_pinned_dm).await);

    db.cleanup().await;
}

#[tokio::test]
async fn maintenance_cleans_expired_and_revoked_sessions_past_grace() {
    let db = TestDb::new().await;
    let temp = TempDirGuard::new("grid_jobs_sessions");
    let (admin_id, _) = setup_workspace(&db.pool).await;

    let device_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO devices (id, user_id, name, platform) VALUES ($1, $2, 'dev', 'linux')",
    )
    .bind(device_id)
    .bind(admin_id)
    .execute(&db.pool)
    .await
    .expect("insert device");

    let make_session = |expires_offset_days: i64, revoked_offset_days: Option<i64>| {
        let pool = db.pool.clone();
        async move {
            let sid = Uuid::now_v7();
            let expires_at =
                OffsetDateTime::now_utc() + time::Duration::days(expires_offset_days);
            let revoked_at = revoked_offset_days
                .map(|d| OffsetDateTime::now_utc() + time::Duration::days(d));
            sqlx::query(
                "INSERT INTO sessions \
                     (id, user_id, device_id, refresh_token_hash, token_family_id, expires_at, revoked_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(sid)
            .bind(admin_id)
            .bind(device_id)
            .bind(format!("hash-{sid}"))
            .bind(Uuid::now_v7())
            .bind(expires_at)
            .bind(revoked_at)
            .execute(&pool)
            .await
            .expect("insert session");
            sid
        }
    };

    let active = make_session(30, None).await;
    let recently_expired = make_session(-2, None).await;
    let recently_revoked = make_session(30, Some(-2)).await;
    let old_expired = make_session(-10, None).await;
    let old_revoked = make_session(30, Some(-10)).await;

    let report = run_maintenance_cycle(&db.pool, temp.path(), 50_000)
        .await
        .expect("run maintenance");
    assert_eq!(report.expired_sessions_deleted, 2);

    let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM sessions")
        .fetch_all(&db.pool)
        .await
        .expect("query sessions");
    assert!(remaining.contains(&active));
    assert!(remaining.contains(&recently_expired));
    assert!(remaining.contains(&recently_revoked));
    assert!(!remaining.contains(&old_expired));
    assert!(!remaining.contains(&old_revoked));

    let dev_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM devices WHERE id = $1)")
            .bind(device_id)
            .fetch_one(&db.pool)
            .await
            .expect("check device");
    assert!(dev_exists, "devices must not be deleted by session cleanup");

    db.cleanup().await;
}

#[tokio::test]
async fn event_log_trimming_preserves_newest_n_rows() {
    let db = TestDb::new().await;
    let temp = TempDirGuard::new("grid_jobs_event_log");
    setup_workspace(&db.pool).await;

    let mut seqs = Vec::new();
    for i in 0..10 {
        let seq = append_event(
            &db.pool,
            None,
            "workspace",
            None,
            "test_event",
            serde_json::json!({ "idx": i }),
        )
        .await
        .expect("append event");
        seqs.push(seq);
    }

    let report = run_maintenance_cycle(&db.pool, temp.path(), 4)
        .await
        .expect("trim event_log");
    assert_eq!(report.event_log_rows_trimmed, 6);

    let remaining: Vec<i64> = sqlx::query_scalar("SELECT seq FROM event_log ORDER BY seq ASC")
        .fetch_all(&db.pool)
        .await
        .expect("load remaining events");
    assert_eq!(remaining, seqs[6..].to_vec());

    let report2 = run_maintenance_cycle(&db.pool, temp.path(), 4)
        .await
        .expect("second trim is noop");
    assert_eq!(report2.event_log_rows_trimmed, 0);

    db.cleanup().await;
}

#[tokio::test]
async fn metrics_endpoint_allows_loopback_or_admin_and_denies_remote_non_admin() {
    let db = TestDb::new().await;
    let temp = TempDirGuard::new("grid_metrics_test");
    let (_, general_id) = setup_workspace(&db.pool).await;

    // 1. Disabled metrics returns 404 even for loopback and Admin.
    let disabled_state = AppState::new(db.pool.clone(), test_config(temp.path(), false));
    let disabled_app = build_router(disabled_state);
    let admin_token = login_admin(&disabled_app).await;

    let (st, _, _) = send_request::<()>(
        &disabled_app,
        Method::GET,
        "/metrics",
        None,
        Some("127.0.0.1:41000".parse().unwrap()),
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, _, _) = send_request::<()>(
        &disabled_app,
        Method::GET,
        "/metrics",
        Some(&admin_token),
        Some("192.168.1.50:41000".parse().unwrap()),
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // 2. Enabled metrics: gating + counter hooks.
    let state = AppState::new(db.pool.clone(), test_config(temp.path(), true));
    let app = build_router(state.clone());
    let (_, member_token) = register_member(&db.pool, &app, "alice").await;

    // Spoofed X-Forwarded-For / X-Real-IP from remote peer must NOT grant access.
    let (st, _, _) = send_request::<()>(
        &app,
        Method::GET,
        "/metrics",
        None,
        Some("192.168.1.50:41001".parse().unwrap()),
        &[("x-forwarded-for", "127.0.0.1"), ("x-real-ip", "127.0.0.1")],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Authenticated non-Admin remote peer gets 403 even with spoofed loopback headers.
    let (st, _, _) = send_request::<()>(
        &app,
        Method::GET,
        "/metrics",
        Some(&member_token),
        Some("192.168.1.50:41002".parse().unwrap()),
        &[("x-forwarded-for", "127.0.0.1")],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Create a channel, a message (plus idempotent retry), and a completed upload (plus retry).
    let (st, _, body) = send_request(
        &app,
        Method::POST,
        "/api/v1/channels",
        Some(&admin_token),
        Some("127.0.0.1:41003".parse().unwrap()),
        &[],
        Some(&CreateChannelRequest {
            name: "metrics-room".to_string(),
            kind: ChannelKind::PublicText,
            category_id: None,
            slug: None,
            topic: None,
            position: None,
            slowmode_secs: None,
            member_ids: vec![],
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ch: ChannelDto = serde_json::from_slice(&body).expect("parse channel");

    let msg_req = CreateMessageRequest {
        body: Some("hello metrics".to_string()),
        ciphertext: None,
        encryption: None,
        encryption_meta: None,
        thread_root_id: None,
        reply_to_id: None,
        attachment_ids: vec![],
        client_nonce: Some("nonce-1".to_string()),
    };
    let (st, _, body) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&admin_token),
        Some("127.0.0.1:41004".parse().unwrap()),
        &[],
        Some(&msg_req),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let _msg: MessageDto = serde_json::from_slice(&body).expect("parse msg");

    // Idempotent retry must NOT double-count messages_created_total.
    let (st, _, _) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&admin_token),
        Some("127.0.0.1:41005".parse().unwrap()),
        &[],
        Some(&msg_req),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Upload session + chunk + complete (+ idempotent retry).
    let (st, _, body) = send_request(
        &app,
        Method::POST,
        "/api/v1/uploads",
        Some(&admin_token),
        Some("127.0.0.1:41006".parse().unwrap()),
        &[],
        Some(&CreateUploadRequest {
            channel_id: Some(grid_proto::ChannelId::from_uuid(general_id)),
            filename: "note.txt".to_string(),
            expected_size: 5,
            expected_sha256: None,
            encryption: None,
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let sess: UploadSessionDto = serde_json::from_slice(&body).expect("parse upload session");

    let chunk_status = send_bytes(
        &app,
        Method::PUT,
        &format!("/api/v1/uploads/{}/chunks/0", sess.id),
        Some(&admin_token),
        b"hello".to_vec(),
    )
    .await;
    assert_eq!(chunk_status, StatusCode::OK);

    let (st, _, _) = send_request::<()>(
        &app,
        Method::POST,
        &format!("/api/v1/uploads/{}/complete", sess.id),
        Some(&admin_token),
        Some("127.0.0.1:41007".parse().unwrap()),
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, _) = send_request::<()>(
        &app,
        Method::POST,
        &format!("/api/v1/uploads/{}/complete", sess.id),
        Some(&admin_token),
        Some("127.0.0.1:41008".parse().unwrap()),
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Seed one expired upload session so jobs_deleted_rows_total increments.
    let stale_sess = Uuid::now_v7();
    let admin_id: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin_root'")
        .fetch_one(&db.pool)
        .await
        .expect("fetch admin id");
    sqlx::query(
        "INSERT INTO upload_sessions \
             (id, uploader_id, channel_id, filename, expected_size, received_bytes, \
              chunk_dir, chunk_size_bytes, expires_at) \
         VALUES ($1, $2, $3, 'stale.bin', 10, 0, 'ignored', 1024, now() - interval '2 hours')",
    )
    .bind(stale_sess)
    .bind(admin_id)
    .bind(general_id)
    .execute(&db.pool)
    .await
    .expect("insert stale upload session");

    // Spawn maintenance loop briefly so jobs_runs_total and jobs_deleted_rows_total increment.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let loop_handle = spawn_maintenance_loop(state.clone(), shutdown_rx);
    tokio::time::sleep(Duration::from_millis(1250)).await;
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(3), loop_handle)
        .await
        .expect("maintenance loop must exit cleanly on shutdown")
        .expect("maintenance loop join ok");

    // Verify ws_connections_active increments on connect and decrements back to 0 on close.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws listener");
    let ws_addr = listener.local_addr().expect("ws local addr");
    let ws_app = app.clone();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            ws_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    let (mut ws_stream, _) = connect_async(format!("ws://{ws_addr}/api/v1/ws"))
        .await
        .expect("connect ws");
    let hello = serde_json::to_string(&ClientFrame::Hello {
        version: WS_PROTOCOL_VERSION,
        access_token: admin_token.clone(),
        last_seq: None,
    })
    .expect("serialize hello");
    ws_stream.send(WsMessage::Text(hello.into())).await.expect("send hello");
    let ready_msg = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
        .await
        .expect("ready timeout")
        .expect("ready stream item")
        .expect("ready frame");
    let ready_text = ready_msg.into_text().expect("ready text");
    let env: ServerEnvelope = serde_json::from_str(&ready_text).expect("parse ready envelope");
    assert!(matches!(env.event, ServerFrame::Ready { .. }));
    assert_eq!(state.metrics.snapshot().ws_connections_active, 1);

    let _ = ws_stream.close(None).await;
    let mut dropped = false;
    for _ in 0..40 {
        if state.metrics.snapshot().ws_connections_active == 0 {
            dropped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(dropped, "ws_connections_active must decrement to 0 after disconnect");
    server_task.abort();

    // Loopback IPv4 succeeds without auth.
    let (st, headers, body) = send_request::<()>(
        &app,
        Method::GET,
        "/metrics",
        None,
        Some("127.0.0.1:41009".parse().unwrap()),
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/plain"), "unexpected content-type: {ct}");
    let text = String::from_utf8(body).expect("utf8 metrics");

    for required in [
        "http_requests_total",
        "http_errors_total",
        "ws_connections_active",
        "messages_created_total",
        "uploads_completed_total",
        "rate_limit_hits_total",
        "jobs_runs_total",
        "jobs_deleted_rows_total",
    ] {
        assert!(text.contains(required), "missing metric {required} in:\n{text}");
    }
    assert!(parse_metric(&text, "grid_http_requests_total") >= 10);
    assert_eq!(parse_metric(&text, "grid_messages_created_total"), 1);
    assert_eq!(parse_metric(&text, "grid_uploads_completed_total"), 1);
    assert_eq!(parse_metric(&text, "grid_ws_connections_active"), 0);
    assert!(parse_metric(&text, "grid_jobs_runs_total") >= 1);
    assert!(parse_metric(&text, "grid_jobs_deleted_rows_total") >= 1);

    // Loopback IPv6 succeeds without auth (including IPv4-mapped loopback).
    let (st, _, _) = send_request::<()>(
        &app,
        Method::GET,
        "/metrics",
        None,
        Some("[::1]:41010".parse().unwrap()),
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, _) = send_request::<()>(
        &app,
        Method::GET,
        "/metrics",
        None,
        Some("[::ffff:127.0.0.1]:41010".parse().unwrap()),
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Authenticated Admin from remote peer succeeds.
    let (st, _, _) = send_request::<()>(
        &app,
        Method::GET,
        "/metrics",
        Some(&admin_token),
        Some("192.168.1.50:41011".parse().unwrap()),
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Verify rate_limit_hits_total increments when rate limiting rejects a request.
    let mut rl_cfg = test_config(temp.path(), true);
    rl_cfg.rate_limit_enabled = true;
    let rl_state = AppState::new(db.pool.clone(), rl_cfg);
    let rl_app = build_router(rl_state.clone());
    let mut hit_429 = false;
    for _ in 0..25 {
        let (st, _, _) = send_request(
            &rl_app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some("198.51.100.7:41012".parse().unwrap()),
            &[],
            Some(&serde_json::json!({})),
        )
        .await;
        if st == StatusCode::TOO_MANY_REQUESTS {
            hit_429 = true;
            break;
        }
    }
    assert!(hit_429, "expected rate limiter to trigger 429");
    let (_, _, rl_body) = send_request::<()>(
        &rl_app,
        Method::GET,
        "/metrics",
        None,
        Some("127.0.0.1:41013".parse().unwrap()),
        &[],
        None,
    )
    .await;
    let rl_text = String::from_utf8(rl_body).expect("utf8 metrics");
    assert_eq!(parse_metric(&rl_text, "grid_rate_limit_hits_total"), 1);

    // Double-check database row counts didn't drift unexpectedly.
    let msg_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&db.pool)
        .await
        .expect("count messages");
    assert_eq!(msg_count, 1);

    db.cleanup().await;
}
