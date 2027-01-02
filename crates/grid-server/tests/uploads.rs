mod common;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::TestDb;
use grid_proto::{
    ChannelDto, ChannelId, ChannelKind, CreateChannelRequest, CreateDmRequest,
    CreateMessageRequest, CreateUploadRequest, DeviceInfoInput, EncryptionMode, LoginRequest,
    LoginResponse, MessageDto, Page, RegisterRequest, RegisterResponse, SearchFileHitDto,
    SearchMessageHitDto, StorageStatsDto, UploadChunkResponse, UploadSessionDto, UploadStatus,
    UserId, UserProfile,
};
use grid_server::admin::create_invite;
use grid_server::{bootstrap_workspace, build_router, AppState, BootstrapAdmin, Config};
use image::{ImageFormat, Rgba, RgbaImage};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::io::Cursor;
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

fn test_config(data_dir: &std::path::Path, chunk_bytes: u64) -> Config {
    let env = HashMap::from([
        (
            "GRID_DATABASE_URL".to_string(),
            "postgres://grid:unused@127.0.0.1:5432/grid".to_string(),
        ),
        (
            "GRID_JWT_SECRET".to_string(),
            "test-jwt-secret-for-uploads-suite".to_string(),
        ),
        ("GRID_MASTER_KEY".to_string(), "8c".repeat(32)),
    ]);
    let mut cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned())
        .expect("build test config");
    cfg.data_dir = data_dir.to_path_buf();
    cfg.upload_chunk_bytes = chunk_bytes;
    cfg.thumb_max_dim = 128;
    cfg
}

fn device(name: &str) -> DeviceInfoInput {
    DeviceInfoInput {
        name: name.to_string(),
        platform: "linux".to_string(),
    }
}

async fn setup_app(pool: &PgPool, chunk_bytes: u64) -> (Router, UserId, ChannelId, TempDir) {
    let temp_dir = TempDir::new().expect("create temp data dir");
    let outcome = bootstrap_workspace(
        pool,
        "Uploads Lab",
        Some(BootstrapAdmin {
            username: "admin_root".to_string(),
            password: "admin-password-123".to_string(),
            display_name: Some("Root Admin".to_string()),
        }),
    )
    .await
    .expect("bootstrap workspace");

    let state = AppState::new(pool.clone(), test_config(temp_dir.path(), chunk_bytes));
    let app = build_router(state);
    (app, outcome.admin_user_id, outcome.general_channel_id, temp_dir)
}

async fn json_request<T: Serialize>(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<&T>,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let req_body = match body {
        Some(val) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(val).expect("serialize request body"))
        }
        None => Body::empty(),
    };
    let req = builder.body(req_body).expect("build request");
    let res = app.clone().oneshot(req).await.expect("dispatch request");
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 10 * 1024 * 1024)
        .await
        .expect("read response body");
    (status, bytes.to_vec())
}

async fn bytes_request(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    content_type: Option<&str>,
    raw_body: Vec<u8>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let req = builder.body(Body::from(raw_body)).expect("build request");
    let res = app.clone().oneshot(req).await.expect("dispatch request");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = to_bytes(res.into_body(), 10 * 1024 * 1024)
        .await
        .expect("read response body");
    (status, headers, bytes.to_vec())
}

async fn login_user(app: &Router, username: &str, password: &str) -> LoginResponse {
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
            device: device("cli"),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login failed: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).expect("decode LoginResponse")
}

async fn register_user_with_role(
    pool: &PgPool,
    app: &Router,
    username: &str,
    role_name: &str,
) -> (UserId, String) {
    let invite_code = create_invite(pool, Some(role_name), Some(1), None)
        .await
        .expect("create invite");

    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/auth/register",
        None,
        Some(&RegisterRequest {
            username: username.to_string(),
            password: "user-password-123".to_string(),
            display_name: Some(username.to_string()),
            email: None,
            invite_code: Some(invite_code),
            device: device("web"),
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "register failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let resp: RegisterResponse = serde_json::from_slice(&bytes).expect("decode RegisterResponse");
    (resp.user.id, resp.tokens.expect("tokens").access_token)
}

fn make_png(width: u32, height: u32) -> Vec<u8> {
    let img = RgbaImage::from_fn(width, height, |x, y| {
        Rgba([(x % 255) as u8, (y % 255) as u8, 128, 255])
    });
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("encode png");
    out
}

fn make_oversized_png_header(width: u32, height: u32) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    buf.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
    buf.extend_from_slice(b"IHDR");
    buf.extend_from_slice(&ihdr);
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(b"IEND");
    buf.extend_from_slice(&0xae42_6082u32.to_be_bytes());
    buf
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn upload_single_file(
    app: &Router,
    token: &str,
    channel_id: ChannelId,
    filename: &str,
    data: &[u8],
    chunk_bytes: usize,
) -> (Uuid, Uuid) {
    let expected_sha256 = sha256_hex(data);
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/uploads",
        Some(token),
        Some(&CreateUploadRequest {
            channel_id: Some(channel_id),
            filename: filename.to_string(),
            expected_size: data.len() as i64,
            expected_sha256: Some(expected_sha256),
            encryption: Some(EncryptionMode::None),
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create upload failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let session: UploadSessionDto =
        serde_json::from_slice(&bytes).expect("decode UploadSessionDto");

    for (idx, chunk) in data.chunks(chunk_bytes).enumerate() {
        let (st, _, resp_bytes) = bytes_request(
            app,
            Method::PUT,
            &format!("/api/v1/uploads/{}/chunks/{idx}", session.id),
            Some(token),
            Some("application/octet-stream"),
            chunk.to_vec(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "chunk {idx} upload failed: {}",
            String::from_utf8_lossy(&resp_bytes)
        );
    }

    let (st, comp_bytes) = json_request::<()>(
        app,
        Method::POST,
        &format!("/api/v1/uploads/{}/complete", session.id),
        Some(token),
        None,
    )
    .await;
    assert_eq!(
        st,
        StatusCode::CREATED,
        "complete upload failed: {}",
        String::from_utf8_lossy(&comp_bytes)
    );
    let completed: serde_json::Value =
        serde_json::from_slice(&comp_bytes).expect("decode complete response");
    let att_id = completed["id"]
        .as_str()
        .expect("attachment id")
        .parse::<Uuid>()
        .expect("valid uuid");
    (session.id, att_id)
}

#[tokio::test]
async fn chunked_upload_resume_idempotent_chunk_and_message_linking() {
    let db = TestDb::new().await;
    let chunk_size: u64 = 1024;
    let (app, _admin_id, general_id, _tmp) = setup_app(&db.pool, chunk_size).await;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;

    let png = make_png(320, 160);
    assert!(png.len() > chunk_size as usize, "png must span multiple chunks");
    let expected_sha = sha256_hex(&png);

    let (st, bytes) = json_request(
        &app,
        Method::POST,
        "/api/v1/uploads",
        Some(&alice_token),
        Some(&CreateUploadRequest {
            channel_id: Some(general_id),
            filename: "oscilloscope_trace.png".to_string(),
            expected_size: png.len() as i64,
            expected_sha256: Some(expected_sha.clone()),
            encryption: Some(EncryptionMode::None),
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bytes));
    let session: UploadSessionDto = serde_json::from_slice(&bytes).expect("session");
    assert_eq!(session.status, UploadStatus::Pending);
    let chunks: Vec<&[u8]> = png.chunks(chunk_size as usize).collect();
    assert_eq!(session.total_chunks as usize, chunks.len());

    // Upload chunk 0.
    let (st, _, b) = bytes_request(
        &app,
        Method::PUT,
        &format!("/api/v1/uploads/{}/chunks/0", session.id),
        Some(&alice_token),
        Some("application/octet-stream"),
        chunks[0].to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let c0: UploadChunkResponse = serde_json::from_slice(&b).expect("chunk 0 resp");
    assert!(!c0.already_uploaded);

    // Re-upload chunk 0 idempotently.
    let (st, _, b) = bytes_request(
        &app,
        Method::PUT,
        &format!("/api/v1/uploads/{}/chunks/0", session.id),
        Some(&alice_token),
        Some("application/octet-stream"),
        chunks[0].to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let c0_dup: UploadChunkResponse = serde_json::from_slice(&b).expect("chunk 0 dup resp");
    assert!(c0_dup.already_uploaded);
    assert_eq!(c0_dup.received_bytes, chunks[0].len() as i64);

    // Query session status for resume.
    let (st, b) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/uploads/{}", session.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let resumed: UploadSessionDto = serde_json::from_slice(&b).expect("resumed session");
    assert_eq!(resumed.received_chunks, vec![0]);
    assert_eq!(resumed.status, UploadStatus::Pending);

    // Upload remaining chunks.
    for (idx, chunk) in chunks.iter().enumerate().skip(1) {
        let (st, _, b) = bytes_request(
            &app,
            Method::PUT,
            &format!("/api/v1/uploads/{}/chunks/{idx}", session.id),
            Some(&alice_token),
            Some("application/octet-stream"),
            chunk.to_vec(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    }

    // Complete upload.
    let (st, comp_bytes) = json_request::<()>(
        &app,
        Method::POST,
        &format!("/api/v1/uploads/{}/complete", session.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(
        st,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&comp_bytes)
    );
    let comp: serde_json::Value = serde_json::from_slice(&comp_bytes).expect("comp json");
    let att_id = comp["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    assert_eq!(comp["detected_mime"], "image/png");
    assert_eq!(comp["has_thumbnail"], true);
    assert_eq!(comp["sha256"], expected_sha);

    // Thumbnail endpoint returns a scaled-down PNG.
    let (st, headers, thumb_bytes) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{att_id}/thumb"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    let thumb_img = image::load_from_memory(&thumb_bytes).expect("valid thumb png");
    assert!(thumb_img.width() <= 128 && thumb_img.height() <= 128);

    // Download returns original bytes inline with sandbox CSP & nosniff.
    let (st, headers, dl_bytes) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{att_id}"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dl_bytes, png);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        png.len()
    );
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(
        headers.get(header::CONTENT_SECURITY_POLICY).unwrap(),
        "default-src 'none'; sandbox"
    );

    // Link attachment via create_message.
    let (st, msg_bytes) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/messages"),
        Some(&alice_token),
        Some(&CreateMessageRequest {
            body: Some("Captured oscilloscope trace".to_string()),
            attachment_ids: vec![att_id.into()],
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&msg_bytes));
    let msg: MessageDto = serde_json::from_slice(&msg_bytes).expect("MessageDto");
    assert_eq!(msg.attachment_ids, vec![att_id.into()]);

    // Another user cannot steal/re-link the same attachment.
    let (_bob_id, bob_token) = register_user_with_role(&db.pool, &app, "bob", "Member").await;
    let (st, _) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/messages"),
        Some(&bob_token),
        Some(&CreateMessageRequest {
            body: Some("Stealing attachment".to_string()),
            attachment_ids: vec![att_id.into()],
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Verify has_file=true in search/messages.
    let (st, s_bytes) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/messages?q=oscilloscope&has_file=true",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&s_bytes));
    let hits: Page<SearchMessageHitDto> = serde_json::from_slice(&s_bytes).expect("search hits");
    assert_eq!(hits.items.len(), 1);
    assert_eq!(hits.items[0].message.id, msg.id);

    // Verify search/files finds it by query and mime.
    let (st, f_bytes) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/files?q=oscilloscope&mime=image/png",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&f_bytes));
    let f_hits: Page<SearchFileHitDto> = serde_json::from_slice(&f_bytes).expect("file hits");
    assert_eq!(f_hits.items.len(), 1);
    assert_eq!(f_hits.items[0].id.as_uuid(), att_id);
    assert_eq!(f_hits.items[0].message_id, Some(msg.id));
    assert!(f_hits.items[0].has_thumbnail);

    // Verify admin/storage stats reflect used bytes.
    let (st, st_bytes) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/admin/storage",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&st_bytes));
    let stats: StorageStatsDto = serde_json::from_slice(&st_bytes).expect("StorageStatsDto");
    assert_eq!(stats.total_used_bytes, png.len() as i64);
    assert_eq!(stats.total_attachment_count, 1);
    assert_eq!(stats.pending_upload_bytes, 0);

    // Non-admin cannot access admin/storage.
    let (st, _) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/admin/storage",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    db.cleanup().await;
}

#[tokio::test]
async fn path_traversal_and_active_content_svg_html_forced_attachment() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, tmp) = setup_app(&db.pool, 64 * 1024).await;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;

    let html_svg = b"<!DOCTYPE html><html><script>alert(1)</script><svg onload=alert(2)></svg></html>";

    let (st, bytes) = json_request(
        &app,
        Method::POST,
        "/api/v1/uploads",
        Some(&alice_token),
        Some(&CreateUploadRequest {
            channel_id: Some(general_id),
            filename: "../../evil.svg".to_string(),
            expected_size: html_svg.len() as i64,
            expected_sha256: None,
            encryption: Some(EncryptionMode::None),
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bytes));
    let session: UploadSessionDto = serde_json::from_slice(&bytes).expect("session");

    // Spoof image/png header on chunk PUT.
    let (st, _, b) = bytes_request(
        &app,
        Method::PUT,
        &format!("/api/v1/uploads/{}/chunks/0", session.id),
        Some(&alice_token),
        Some("image/png"),
        html_svg.to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));

    let (st, comp_bytes) = json_request::<()>(
        &app,
        Method::POST,
        &format!("/api/v1/uploads/{}/complete", session.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&comp_bytes));
    let comp: serde_json::Value = serde_json::from_slice(&comp_bytes).expect("comp");
    let att_id = comp["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    assert_eq!(comp["filename"], "evil.svg");
    assert_eq!(comp["has_thumbnail"], false);
    assert_ne!(comp["detected_mime"], "image/png");

    // Verify file on disk uses safe aa/bb/<uuid> layout strictly under data_dir/uploads.
    let storage_key: String =
        sqlx::query_scalar("SELECT storage_key FROM attachments WHERE id = $1")
            .bind(att_id)
            .fetch_one(&db.pool)
            .await
            .expect("fetch storage_key");
    assert!(!storage_key.contains(".."));
    assert!(!storage_key.contains("evil"));
    assert!(tmp.path().join("uploads").join(&storage_key).exists());

    // Thumbnail must be 404.
    let (st, _, _) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{att_id}/thumb"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Download forces attachment + nosniff + sandbox CSP.
    let (st, headers, dl_bytes) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{att_id}"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dl_bytes, html_svg);
    let disp = headers
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(disp.starts_with("attachment;"), "unexpected disposition: {disp}");
    assert!(disp.contains("evil.svg"), "unexpected disposition: {disp}");
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(
        headers.get(header::CONTENT_SECURITY_POLICY).unwrap(),
        "default-src 'none'; sandbox"
    );
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );

    // Validate storage_key rejects path traversal.
    assert!(grid_server::storage::attachment_path(tmp.path(), "../secret").is_err());
    assert!(grid_server::storage::attachment_path(tmp.path(), "/etc/passwd").is_err());
    assert!(grid_server::storage::attachment_path(tmp.path(), "ab\\cd\\00000000-0000-0000-0000-000000000000").is_err());
    assert!(grid_server::storage::attachment_path(tmp.path(), "ab/cd/../../etc/passwd").is_err());

    db.cleanup().await;
}

#[tokio::test]
async fn concurrent_uploads_enforce_channel_and_global_quotas() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _tmp) = setup_app(&db.pool, 64 * 1024).await;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;

    // 1. Per-channel quota = 1000 bytes; two concurrent starts of 600 bytes each.
    sqlx::query("UPDATE channels SET storage_quota_bytes = 1000 WHERE id = $1")
        .bind(general_id.as_uuid())
        .execute(&db.pool)
        .await
        .expect("set channel quota");

    let req_body = CreateUploadRequest {
        channel_id: Some(general_id),
        filename: "big.bin".to_string(),
        expected_size: 600,
        expected_sha256: None,
        encryption: Some(EncryptionMode::None),
        encryption_meta: None,
    };

    let (r1, r2) = tokio::join!(
        json_request(&app, Method::POST, "/api/v1/uploads", Some(&alice_token), Some(&req_body)),
        json_request(&app, Method::POST, "/api/v1/uploads", Some(&alice_token), Some(&req_body)),
    );
    let statuses = [r1.0, r2.0];
    assert_eq!(
        statuses.iter().filter(|s| **s == StatusCode::CREATED).count(),
        1,
        "expected exactly one created, got {statuses:?}"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::PAYLOAD_TOO_LARGE || **s == StatusCode::UNPROCESSABLE_ENTITY)
            .count(),
        1,
        "expected exactly one rejected, got {statuses:?}"
    );

    // 2. Global quota = 1000 bytes; remove channel quota and test two concurrent starts of 600 bytes each.
    let db2 = TestDb::new().await;
    let (app2, _admin_id2, general_id2, _tmp2) = setup_app(&db2.pool, 64 * 1024).await;
    let (_bob_id, bob_token) = register_user_with_role(&db2.pool, &app2, "bob", "Member").await;
    sqlx::query("UPDATE workspace_settings SET global_storage_quota_bytes = 1000 WHERE id = 1")
        .execute(&db2.pool)
        .await
        .expect("set global quota");

    let req_body2 = CreateUploadRequest {
        channel_id: Some(general_id2),
        filename: "global.bin".to_string(),
        expected_size: 600,
        expected_sha256: None,
        encryption: Some(EncryptionMode::None),
        encryption_meta: None,
    };
    let (g1, g2) = tokio::join!(
        json_request(&app2, Method::POST, "/api/v1/uploads", Some(&bob_token), Some(&req_body2)),
        json_request(&app2, Method::POST, "/api/v1/uploads", Some(&bob_token), Some(&req_body2)),
    );
    let g_statuses = [g1.0, g2.0];
    assert_eq!(
        g_statuses.iter().filter(|s| **s == StatusCode::CREATED).count(),
        1,
        "expected exactly one created under global quota, got {g_statuses:?}"
    );
    assert_eq!(
        g_statuses
            .iter()
            .filter(|s| **s == StatusCode::PAYLOAD_TOO_LARGE || **s == StatusCode::UNPROCESSABLE_ENTITY)
            .count(),
        1,
        "expected exactly one rejected under global quota, got {g_statuses:?}"
    );

    db.cleanup().await;
    db2.cleanup().await;
}

#[tokio::test]
async fn private_channel_attachment_and_file_search_return_404_for_non_members() {
    let db = TestDb::new().await;
    let (app, _admin_id, _general_id, _tmp) = setup_app(&db.pool, 64 * 1024).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;
    let (bob_id, bob_token) = register_user_with_role(&db.pool, &app, "bob", "Member").await;
    let (_mod_id, mod_token) = register_user_with_role(&db.pool, &app, "mod_user", "Moderator").await;

    // Alice creates a private channel.
    let (st, ch_bytes) = json_request(
        &app,
        Method::POST,
        "/api/v1/channels",
        Some(&alice_token),
        Some(&CreateChannelRequest {
            category_id: None,
            kind: ChannelKind::PrivateText,
            slug: Some("secret-files".to_string()),
            name: "secret-files".to_string(),
            topic: None,
            position: None,
            slowmode_secs: None,
            member_ids: Vec::new(),
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&ch_bytes));
    let priv_ch: ChannelDto = serde_json::from_slice(&ch_bytes).expect("ChannelDto");

    let png = make_png(64, 64);
    let (priv_session_id, priv_att_id) =
        upload_single_file(&app, &alice_token, priv_ch.id, "top_secret_plan.png", &png, 64 * 1024)
            .await;

    // Unjoined member & unjoined moderator get 404 on upload session, attachment, thumb, and targeted search/files.
    for (label, tok) in [("bob", &bob_token), ("mod", &mod_token)] {
        let (st, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/uploads/{priv_session_id}"),
            Some(tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{label} upload session");

        let (st, _, _) = bytes_request(
            &app,
            Method::GET,
            &format!("/api/v1/attachments/{priv_att_id}"),
            Some(tok),
            None,
            Vec::new(),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{label} attachment download");

        let (st, _, _) = bytes_request(
            &app,
            Method::GET,
            &format!("/api/v1/attachments/{priv_att_id}/thumb"),
            Some(tok),
            None,
            Vec::new(),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{label} attachment thumb");

        let (st, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/search/files?channel_id={}", priv_ch.id),
            Some(tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{label} targeted file search");

        let (st, b) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/search/files?q=top_secret",
            Some(tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let hits: Page<SearchFileHitDto> = serde_json::from_slice(&b).expect("hits");
        assert!(hits.items.is_empty(), "{label} must not see private file in global search");
    }

    // DM attachment stays hidden even from Admin.
    let (st, dm_bytes) = json_request(
        &app,
        Method::POST,
        "/api/v1/dms",
        Some(&alice_token),
        Some(&CreateDmRequest {
            recipient_ids: vec![bob_id],
            name: None,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&dm_bytes));
    let dm_ch: ChannelDto = serde_json::from_slice(&dm_bytes).expect("DM ChannelDto");
    let (dm_session_id, dm_att_id) =
        upload_single_file(&app, &alice_token, dm_ch.id, "dm_secret_note.png", &png, 64 * 1024)
            .await;

    let (st, _) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/uploads/{dm_session_id}"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "admin must get 404 on DM upload session");

    let (st, _, _) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{dm_att_id}"),
        Some(&admin_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "admin must get 404 on DM attachment");

    let (st, b) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/files?q=dm_secret",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let hits: Page<SearchFileHitDto> = serde_json::from_slice(&b).expect("admin hits");
    assert!(hits.items.is_empty(), "admin must not see DM file in search");

    // DM recipient Bob can download it.
    let (st, _, dl) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{dm_att_id}"),
        Some(&bob_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dl, png);

    db.cleanup().await;
}

#[tokio::test]
async fn corrupt_or_oversized_image_skips_thumbnail_without_panic() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _tmp) = setup_app(&db.pool, 64 * 1024).await;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;

    let mut corrupt = b"\x89PNG\r\n\x1a\n".to_vec();
    corrupt.extend_from_slice(b"totally-corrupt-payload-bytes");
    let (_, corrupt_att_id) =
        upload_single_file(&app, &alice_token, general_id, "corrupt.png", &corrupt, 64 * 1024)
            .await;

    let (st, _, _) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{corrupt_att_id}/thumb"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let oversized = make_oversized_png_header(10_000, 10_000);
    let (_, oversized_att_id) = upload_single_file(
        &app,
        &alice_token,
        general_id,
        "bomb.png",
        &oversized,
        64 * 1024,
    )
    .await;

    let (st, _, _) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{oversized_att_id}/thumb"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    db.cleanup().await;
}

#[tokio::test]
async fn avatar_upload_accepts_png_and_rejects_svg() {
    let db = TestDb::new().await;
    let (app, _admin_id, _general_id, _tmp) = setup_app(&db.pool, 64 * 1024).await;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;
    let (_bob_id, bob_token) = register_user_with_role(&db.pool, &app, "bob", "Member").await;

    // SVG rejected.
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
    let (st, _, _) = bytes_request(
        &app,
        Method::POST,
        "/api/v1/me/avatar",
        Some(&alice_token),
        Some("image/png"),
        svg.to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // Valid PNG accepted and re-encoded.
    let png = make_png(300, 300);
    let (st, _, b) = bytes_request(
        &app,
        Method::POST,
        "/api/v1/me/avatar",
        Some(&alice_token),
        Some("image/png"),
        png,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let profile: UserProfile = serde_json::from_slice(&b).expect("UserProfile");
    let avatar_id = profile.avatar_attachment_id.expect("avatar_attachment_id set");

    // Any authenticated user can read avatar attachment & thumb.
    let (st, headers, av_bytes) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{avatar_id}"),
        Some(&bob_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    let decoded = image::load_from_memory(&av_bytes).expect("valid re-encoded png");
    assert!(decoded.width() <= 128 && decoded.height() <= 128);

    let (st, _, _) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{avatar_id}/thumb"),
        Some(&bob_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    db.cleanup().await;
}

#[tokio::test]
async fn sha256_mismatch_fails_complete_and_cleans_up_temp_file() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, tmp) = setup_app(&db.pool, 64 * 1024).await;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;

    let data = b"hello world payload";
    let (st, bytes) = json_request(
        &app,
        Method::POST,
        "/api/v1/uploads",
        Some(&alice_token),
        Some(&CreateUploadRequest {
            channel_id: Some(general_id),
            filename: "note.txt".to_string(),
            expected_size: data.len() as i64,
            expected_sha256: Some("00".repeat(32)),
            encryption: Some(EncryptionMode::None),
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let session: UploadSessionDto = serde_json::from_slice(&bytes).expect("session");

    let (st, _, _) = bytes_request(
        &app,
        Method::PUT,
        &format!("/api/v1/uploads/{}/chunks/0", session.id),
        Some(&alice_token),
        Some("application/octet-stream"),
        data.to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_request::<()>(
        &app,
        Method::POST,
        &format!("/api/v1/uploads/{}/complete", session.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let chunk_dir = tmp
        .path()
        .join("uploads")
        .join("chunks")
        .join(session.id.to_string());
    assert!(chunk_dir.is_dir(), "expected chunk dir {} to exist", chunk_dir.display());
    let mut leftover_tmp = Vec::new();
    for entry in std::fs::read_dir(&chunk_dir).expect("read chunk dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") {
            leftover_tmp.push(name);
        }
    }
    assert!(
        leftover_tmp.is_empty(),
        "expected no *.tmp files left in chunk dir on sha256 mismatch, found {leftover_tmp:?}"
    );

    let att_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attachments")
        .fetch_one(&db.pool)
        .await
        .expect("count attachments");
    assert_eq!(att_count, 0);

    db.cleanup().await;
}

#[tokio::test]
async fn deleted_message_blocks_attachment_download_immediately() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _tmp) = setup_app(&db.pool, 64 * 1024).await;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;

    let png = make_png(32, 32);
    let (_, att_id) =
        upload_single_file(&app, &alice_token, general_id, "ephemeral.png", &png, 64 * 1024).await;

    let (st, msg_bytes) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/messages"),
        Some(&alice_token),
        Some(&CreateMessageRequest {
            body: Some("Delete me soon".to_string()),
            attachment_ids: vec![att_id.into()],
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let msg: MessageDto = serde_json::from_slice(&msg_bytes).expect("MessageDto");

    // Download works before deletion.
    let (st, _, _) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{att_id}"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Delete message.
    let (st, _) = json_request::<()>(
        &app,
        Method::DELETE,
        &format!("/api/v1/messages/{}", msg.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    // Download, thumb, and file search must immediately return 404 / empty.
    let (st, _, _) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{att_id}"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, _, _) = bytes_request(
        &app,
        Method::GET,
        &format!("/api/v1/attachments/{att_id}/thumb"),
        Some(&alice_token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, f_bytes) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/files?q=ephemeral",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let hits: Page<SearchFileHitDto> = serde_json::from_slice(&f_bytes).expect("hits");
    assert!(hits.items.is_empty());

    let deleted_at_present: bool = sqlx::query("SELECT deleted_at FROM attachments WHERE id = $1")
        .bind(att_id)
        .fetch_one(&db.pool)
        .await
        .expect("fetch row")
        .get::<Option<time::OffsetDateTime>, _>("deleted_at")
        .is_some();
    assert!(deleted_at_present);

    db.cleanup().await;
}

#[tokio::test]
async fn admin_storage_hides_non_member_dm_metadata_but_counts_global_totals() {
    let db = TestDb::new().await;
    let (app, _admin_id, _general_id, _tmp) = setup_app(&db.pool, 64 * 1024).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;
    let (bob_id, _bob_token) = register_user_with_role(&db.pool, &app, "bob", "Member").await;

    let (st, dm_bytes) = json_request(
        &app,
        Method::POST,
        "/api/v1/dms",
        Some(&alice_token),
        Some(&CreateDmRequest {
            recipient_ids: vec![bob_id],
            name: None,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&dm_bytes));
    let dm_ch: ChannelDto = serde_json::from_slice(&dm_bytes).expect("DM ChannelDto");

    let png = make_png(48, 48);
    let _ = upload_single_file(&app, &alice_token, dm_ch.id, "dm_private.png", &png, 64 * 1024).await;

    let pending_bytes: i64 = 1234;
    let (st, pb) = json_request(
        &app,
        Method::POST,
        "/api/v1/uploads",
        Some(&alice_token),
        Some(&CreateUploadRequest {
            channel_id: Some(dm_ch.id),
            filename: "dm_pending.bin".to_string(),
            expected_size: pending_bytes,
            expected_sha256: None,
            encryption: Some(EncryptionMode::None),
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&pb));

    let (st, stats_bytes) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/admin/storage",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&stats_bytes));
    let stats: StorageStatsDto = serde_json::from_slice(&stats_bytes).expect("StorageStatsDto");

    assert_eq!(stats.total_used_bytes, png.len() as i64);
    assert_eq!(stats.total_attachment_count, 1);
    assert_eq!(stats.pending_upload_bytes, pending_bytes);
    assert_eq!(stats.pending_upload_count, 1);
    assert!(
        stats.channels.iter().all(|c| c.channel_id != dm_ch.id && c.channel_name != dm_ch.name),
        "admin storage breakdown must not leak non-member DM metadata: {:?}",
        stats.channels
    );

    db.cleanup().await;
}

#[tokio::test]
async fn search_files_hides_other_users_unlinked_drafts_until_sent() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _tmp) = setup_app(&db.pool, 64 * 1024).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (_alice_id, alice_token) = register_user_with_role(&db.pool, &app, "alice", "Member").await;
    let (_bob_id, bob_token) = register_user_with_role(&db.pool, &app, "bob", "Member").await;

    let png = make_png(40, 40);
    let (_, draft_att_id) = upload_single_file(
        &app,
        &alice_token,
        general_id,
        "draft_secret_plan.png",
        &png,
        64 * 1024,
    )
    .await;

    // Uploader sees own unlinked draft.
    let (st, ab) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/files?q=draft_secret",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let alice_hits: Page<SearchFileHitDto> = serde_json::from_slice(&ab).expect("alice hits");
    assert_eq!(alice_hits.items.len(), 1);
    assert_eq!(alice_hits.items[0].id.as_uuid(), draft_att_id);

    // Other users (including Admin) must not see Alice's unlinked draft in either cursor branch.
    for (label, tok) in [("bob", &bob_token), ("admin", &admin_token)] {
        for uri in [
            "/api/v1/search/files?q=draft_secret",
            "/api/v1/search/files?q=draft_secret&after=00000000-0000-0000-0000-000000000000",
        ] {
            let (st, bytes) = json_request::<()>(
                &app,
                Method::GET,
                uri,
                Some(tok),
                None,
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            let hits: Page<SearchFileHitDto> = serde_json::from_slice(&bytes).expect("hits");
            assert!(
                hits.items.is_empty(),
                "{label} must not see unlinked draft via {uri}: {:?}",
                hits.items
            );
        }
    }

    // Once Alice posts the message linking the attachment, Bob can find it.
    let (st, msg_bytes) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/messages"),
        Some(&alice_token),
        Some(&CreateMessageRequest {
            body: Some("Publishing draft".to_string()),
            attachment_ids: vec![draft_att_id.into()],
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&msg_bytes));

    let (st, bb) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/files?q=draft_secret",
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let bob_hits: Page<SearchFileHitDto> = serde_json::from_slice(&bb).expect("bob hits");
    assert_eq!(bob_hits.items.len(), 1);
    assert_eq!(bob_hits.items[0].id.as_uuid(), draft_att_id);

    db.cleanup().await;
}
