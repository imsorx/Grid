mod common;

use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::TestDb;
use grid_proto::{
    ApiError, ChannelDto, ChannelKind, CreateChannelRequest, CreateMessageRequest,
    CreateUploadRequest, DeviceInfoInput, ErrorCode, LoginRequest, LoginResponse, MessageDto,
    RegisterRequest, RegisterResponse, ServerFrame, StatusMode, UpdateChannelRequest,
    UpdateMeRequest, UpdateMessageRequest, UserProfile,
};
use grid_server::admin::create_invite;
use grid_server::{bootstrap_workspace, build_router, AppState, BootstrapAdmin, Config};
use serde::Serialize;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

fn test_config(trusted_proxies: Vec<IpAddr>, cors_allowed_origins: Vec<String>) -> Config {
    let env = HashMap::from([
        (
            "GRID_DATABASE_URL".to_string(),
            "postgres://grid:unused@127.0.0.1:5432/grid".to_string(),
        ),
        (
            "GRID_JWT_SECRET".to_string(),
            "test-jwt-secret-for-rate-limit-suite".to_string(),
        ),
        ("GRID_MASTER_KEY".to_string(), "9a".repeat(32)),
    ]);
    let mut cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned())
        .expect("build test config");
    cfg.data_dir = PathBuf::from("./test-data");
    cfg.trusted_proxies = trusted_proxies;
    cfg.cors_allowed_origins = cors_allowed_origins;
    cfg
}

fn device(name: &str) -> DeviceInfoInput {
    DeviceInfoInput {
        name: name.to_string(),
        platform: "linux".to_string(),
    }
}

async fn setup_app_with_config(pool: &PgPool, cfg: Config) -> (Router, AppState) {
    bootstrap_workspace(
        pool,
        "RateLimit Lab",
        Some(BootstrapAdmin {
            username: "admin_root".to_string(),
            password: "admin-password-123".to_string(),
            display_name: Some("Root Admin".to_string()),
        }),
    )
    .await
    .expect("bootstrap workspace");

    let state = AppState::new(pool.clone(), cfg);
    let app = build_router(state.clone());
    (app, state)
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

async fn login_probe(
    app: &Router,
    peer: Option<SocketAddr>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    send_request(
        app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        peer,
        extra_headers,
        Some(&serde_json::json!({})),
    )
    .await
}

async fn login_user(
    app: &Router,
    username: &str,
    password: &str,
    peer: Option<SocketAddr>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    send_request(
        app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        peer,
        extra_headers,
        Some(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
            device: device("Test Device"),
        }),
    )
    .await
}

async fn register_member(
    app: &Router,
    pool: &PgPool,
    username: &str,
    password: &str,
) -> RegisterResponse {
    let invite = create_invite(pool, None, Some(1), Some(24))
        .await
        .expect("create invite");
    let (status, _, bytes) = send_request(
        app,
        Method::POST,
        "/api/v1/auth/register",
        None,
        Some("10.0.1.100:40000".parse().unwrap()),
        &[],
        Some(&RegisterRequest {
            username: username.to_string(),
            password: password.to_string(),
            display_name: Some(username.to_string()),
            email: None,
            invite_code: Some(invite),
            device: device("Member Device"),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).expect("parse register response")
}

fn assert_rate_limited(status: StatusCode, headers: &axum::http::HeaderMap, bytes: &[u8]) -> u64 {
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "expected 429, got {status}: {}",
        String::from_utf8_lossy(bytes)
    );
    let retry_after_raw = headers
        .get(header::RETRY_AFTER)
        .expect("Retry-After header must be present")
        .to_str()
        .expect("Retry-After must be ASCII");
    let retry_after: u64 = retry_after_raw
        .parse()
        .expect("Retry-After must be an integer number of seconds");
    assert!(retry_after >= 1, "Retry-After must be >= 1, got {retry_after}");

    let err: ApiError = serde_json::from_slice(bytes).expect("parse ApiError");
    assert_eq!(err.code, ErrorCode::RateLimited);
    retry_after
}

#[tokio::test]
async fn auth_rate_limit_returns_429_with_retry_after_and_ignores_spoofed_xff() {
    let db = TestDb::new().await;
    let (app, _state) = setup_app_with_config(&db.pool, test_config(vec![], vec![])).await;

    let peer: SocketAddr = "10.0.0.50:12345".parse().unwrap();
    let other_peer: SocketAddr = "10.0.0.51:12345".parse().unwrap();

    // Exhaust the auth bucket while rotating spoofed X-Forwarded-For / X-Real-IP headers.
    // Use invalid JSON payloads so debug-mode Argon2id latency does not outpace token refill.
    let mut hit_429 = false;
    for i in 0..25 {
        let spoof_xff = format!("198.51.100.{i}");
        let spoof_real_ip = format!("203.0.113.{i}");
        let (status, headers, bytes) = login_probe(
            &app,
            Some(peer),
            &[("x-forwarded-for", &spoof_xff), ("x-real-ip", &spoof_real_ip)],
        )
        .await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert_rate_limited(status, &headers, &bytes);
            hit_429 = true;
            break;
        }
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert!(hit_429, "auth rate limiter must return 429 before 25 rapid attempts");

    // Even with a fresh spoofed XFF, a real credential login from the same untrusted peer is blocked.
    let (status, headers, bytes) = login_user(
        &app,
        "nobody",
        "wrong-password-123",
        Some(peer),
        &[("x-forwarded-for", "192.0.2.250")],
    )
    .await;
    assert_rate_limited(status, &headers, &bytes);

    // A different peer IP still has its own bucket.
    let (status, _, _) = login_probe(&app, Some(other_peer), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Disabling rate limiting bypasses enforcement on the same peer.
    let mut disabled_cfg = test_config(vec![], vec![]);
    disabled_cfg.rate_limit_enabled = false;
    let disabled_state = AppState::new(db.pool.clone(), disabled_cfg);
    let disabled_app = build_router(disabled_state);
    for _ in 0..25 {
        let (status, _, _) = login_probe(&disabled_app, Some(peer), &[]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    db.cleanup().await;
}

#[tokio::test]
async fn trusted_proxy_xff_is_honored_only_when_peer_is_listed() {
    let db = TestDb::new().await;
    let trusted_proxy: IpAddr = "127.0.0.1".parse().unwrap();
    let proxy_peer: SocketAddr = "127.0.0.1:50000".parse().unwrap();
    let untrusted_peer: SocketAddr = "10.9.9.9:50001".parse().unwrap();

    let (app, _state) =
        setup_app_with_config(&db.pool, test_config(vec![trusted_proxy], vec![])).await;

    // Client A behind trusted proxy exhausts its own bucket via X-Forwarded-For.
    let mut hit_429 = false;
    for _ in 0..25 {
        let (status, headers, bytes) = login_probe(
            &app,
            Some(proxy_peer),
            &[("x-forwarded-for", "203.0.113.10")],
        )
        .await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert_rate_limited(status, &headers, &bytes);
            hit_429 = true;
            break;
        }
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert!(hit_429, "client behind trusted proxy must hit 429");

    // Spoofing a left-hand XFF entry cannot bypass the rightmost untrusted IP appended by the proxy.
    let (status, headers, bytes) = login_probe(
        &app,
        Some(proxy_peer),
        &[("x-forwarded-for", "198.51.100.99, 203.0.113.10")],
    )
    .await;
    assert_rate_limited(status, &headers, &bytes);

    // Chained trusted proxy IP on the right is skipped to resolve the client IP.
    let (status, headers, bytes) = login_probe(
        &app,
        Some(proxy_peer),
        &[("x-forwarded-for", "203.0.113.10, 127.0.0.1")],
    )
    .await;
    assert_rate_limited(status, &headers, &bytes);

    // Different client behind the same trusted proxy succeeds.
    let (status, _, _) = login_probe(
        &app,
        Some(proxy_peer),
        &[("x-forwarded-for", "203.0.113.20")],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Verify ClientIp records resolved IP in session.last_ip for trusted proxy vs untrusted peer.
    let (status, _, bytes) = login_user(
        &app,
        "admin_root",
        "admin-password-123",
        Some(proxy_peer),
        &[("x-real-ip", "198.51.100.42")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let trusted_login: LoginResponse = serde_json::from_slice(&bytes).unwrap();
    let trusted_sid = trusted_login.tokens.as_ref().unwrap().session_id.as_uuid();
    let stored_ip: Option<String> =
        sqlx::query_scalar("SELECT last_ip FROM sessions WHERE id = $1")
            .bind(trusted_sid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored_ip.as_deref(), Some("198.51.100.42"));

    let (status, _, bytes) = login_user(
        &app,
        "admin_root",
        "admin-password-123",
        Some(untrusted_peer),
        &[
            ("x-forwarded-for", "198.51.100.77"),
            ("x-real-ip", "198.51.100.78"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let untrusted_login: LoginResponse = serde_json::from_slice(&bytes).unwrap();
    let untrusted_sid = untrusted_login.tokens.as_ref().unwrap().session_id.as_uuid();
    let stored_untrusted_ip: Option<String> =
        sqlx::query_scalar("SELECT last_ip FROM sessions WHERE id = $1")
            .bind(untrusted_sid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored_untrusted_ip.as_deref(), Some("10.9.9.9"));

    db.cleanup().await;
}

#[tokio::test]
async fn slowmode_blocks_rapid_member_posts_but_allows_manage_messages() {
    let db = TestDb::new().await;
    let (app, _state) = setup_app_with_config(&db.pool, test_config(vec![], vec![])).await;

    let (status, _, bytes) =
        login_user(&app, "admin_root", "admin-password-123", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let admin_login: LoginResponse = serde_json::from_slice(&bytes).unwrap();
    let admin_tok = admin_login.tokens.unwrap().access_token;

    let member = register_member(&app, &db.pool, "alice_slow", "member-password-123").await;
    let member_tok = member.tokens.unwrap().access_token;

    // Create channel with 10-second slowmode.
    let (status, _, bytes) = send_request(
        &app,
        Method::POST,
        "/api/v1/channels",
        Some(&admin_tok),
        None,
        &[],
        Some(&CreateChannelRequest {
            category_id: None,
            kind: ChannelKind::PublicText,
            slug: Some("slow-chat".to_string()),
            name: "Slow Chat".to_string(),
            topic: None,
            position: None,
            slowmode_secs: Some(10),
            member_ids: vec![],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let ch: ChannelDto = serde_json::from_slice(&bytes).unwrap();

    // Member joins channel.
    let (status, _, _) = send_request::<()>(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/join", ch.id),
        Some(&member_tok),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // First post by member succeeds.
    let (status, _, bytes) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&member_tok),
        None,
        &[],
        Some(&CreateMessageRequest {
            body: Some("first".to_string()),
            ciphertext: None,
            encryption: None,
            encryption_meta: None,
            thread_root_id: None,
            reply_to_id: None,
            attachment_ids: vec![],
            client_nonce: Some("nonce-1".to_string()),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let first_msg: MessageDto = serde_json::from_slice(&bytes).unwrap();

    // Idempotent retry with the same client_nonce succeeds and is not blocked by slowmode.
    let (status, _, _) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&member_tok),
        None,
        &[],
        Some(&CreateMessageRequest {
            body: Some("first".to_string()),
            ciphertext: None,
            encryption: None,
            encryption_meta: None,
            thread_root_id: None,
            reply_to_id: None,
            attachment_ids: vec![],
            client_nonce: Some("nonce-1".to_string()),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Second distinct post by member immediately hits 429 with Retry-After in 1..=10.
    let (status, headers, bytes) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&member_tok),
        None,
        &[],
        Some(&CreateMessageRequest {
            body: Some("too fast".to_string()),
            ciphertext: None,
            encryption: None,
            encryption_meta: None,
            thread_root_id: None,
            reply_to_id: None,
            attachment_ids: vec![],
            client_nonce: Some("nonce-2".to_string()),
        }),
    )
    .await;
    let retry_after = assert_rate_limited(status, &headers, &bytes);
    assert!(retry_after <= 10, "expected Retry-After <= 10, got {retry_after}");

    // Admin (has MANAGE_MESSAGES) can post rapidly without slowmode.
    for n in 1..=2 {
        let (status, _, _) = send_request(
            &app,
            Method::POST,
            &format!("/api/v1/channels/{}/messages", ch.id),
            Some(&admin_tok),
            None,
            &[],
            Some(&CreateMessageRequest {
                body: Some(format!("admin burst {n}")),
                ciphertext: None,
                encryption: None,
                encryption_meta: None,
                thread_root_id: None,
                reply_to_id: None,
                attachment_ids: vec![],
                client_nonce: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    // Backdate member's first message beyond slowmode_secs; next post succeeds.
    sqlx::query("UPDATE messages SET created_at = now() - interval '11 seconds' WHERE id = $1")
        .bind(first_msg.id.as_uuid())
        .execute(&db.pool)
        .await
        .unwrap();

    let (status, _, _) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&member_tok),
        None,
        &[],
        Some(&CreateMessageRequest {
            body: Some("after cooldown".to_string()),
            ciphertext: None,
            encryption: None,
            encryption_meta: None,
            thread_root_id: None,
            reply_to_id: None,
            attachment_ids: vec![],
            client_nonce: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    db.cleanup().await;
}

#[tokio::test]
async fn archived_channel_rejects_writes_and_uploads() {
    let db = TestDb::new().await;
    let (app, _state) = setup_app_with_config(&db.pool, test_config(vec![], vec![])).await;

    let (status, _, bytes) =
        login_user(&app, "admin_root", "admin-password-123", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let admin_tok = serde_json::from_slice::<LoginResponse>(&bytes)
        .unwrap()
        .tokens
        .unwrap()
        .access_token;

    let member = register_member(&app, &db.pool, "bob_archive", "member-password-123").await;
    let member_tok = member.tokens.unwrap().access_token;

    let (status, _, bytes) = send_request(
        &app,
        Method::POST,
        "/api/v1/channels",
        Some(&admin_tok),
        None,
        &[],
        Some(&CreateChannelRequest {
            category_id: None,
            kind: ChannelKind::PublicText,
            slug: Some("old-room".to_string()),
            name: "Old Room".to_string(),
            topic: None,
            position: None,
            slowmode_secs: None,
            member_ids: vec![],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let ch: ChannelDto = serde_json::from_slice(&bytes).unwrap();

    let (status, _, _) = send_request::<()>(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/join", ch.id),
        Some(&member_tok),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Post two messages before archiving, pinning the second one.
    let (status, _, bytes) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&member_tok),
        None,
        &[],
        Some(&CreateMessageRequest {
            body: Some("pre-archive message".to_string()),
            ciphertext: None,
            encryption: None,
            encryption_meta: None,
            thread_root_id: None,
            reply_to_id: None,
            attachment_ids: vec![],
            client_nonce: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let msg1: MessageDto = serde_json::from_slice(&bytes).unwrap();

    let (status, _, bytes) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&admin_tok),
        None,
        &[],
        Some(&CreateMessageRequest {
            body: Some("pinned before archive".to_string()),
            ciphertext: None,
            encryption: None,
            encryption_meta: None,
            thread_root_id: None,
            reply_to_id: None,
            attachment_ids: vec![],
            client_nonce: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let msg2: MessageDto = serde_json::from_slice(&bytes).unwrap();

    let (status, _, _) = send_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/channels/{}/pins/{}", ch.id, msg2.id),
        Some(&admin_tok),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Archive the channel.
    let (status, _, bytes) = send_request(
        &app,
        Method::PATCH,
        &format!("/api/v1/channels/{}", ch.id),
        Some(&admin_tok),
        None,
        &[],
        Some(&UpdateChannelRequest {
            slug: None,
            name: None,
            topic: None,
            category_id: None,
            position: None,
            slowmode_secs: None,
            archived: Some(true),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let archived: ChannelDto = serde_json::from_slice(&bytes).unwrap();
    assert!(archived.archived_at.is_some());

    // create_message rejected with 409.
    let (status, _, _) = send_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&member_tok),
        None,
        &[],
        Some(&CreateMessageRequest {
            body: Some("should fail".to_string()),
            ciphertext: None,
            encryption: None,
            encryption_meta: None,
            thread_root_id: None,
            reply_to_id: None,
            attachment_ids: vec![],
            client_nonce: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // update_message rejected with 409.
    let (status, _, _) = send_request(
        &app,
        Method::PATCH,
        &format!("/api/v1/messages/{}", msg1.id),
        Some(&member_tok),
        None,
        &[],
        Some(&UpdateMessageRequest {
            body: Some("edited after archive".to_string()),
            ciphertext: None,
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // add_reaction rejected with 409.
    let (status, _, _) = send_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/messages/{}/reactions/ok", msg1.id),
        Some(&member_tok),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // pin_message rejected with 409.
    let (status, _, _) = send_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/channels/{}/pins/{}", ch.id, msg1.id),
        Some(&admin_tok),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // unpin_message rejected with 409.
    let (status, _, _) = send_request::<()>(
        &app,
        Method::DELETE,
        &format!("/api/v1/channels/{}/pins/{}", ch.id, msg2.id),
        Some(&admin_tok),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // POST /uploads rejected with 409.
    let (status, _, _) = send_request(
        &app,
        Method::POST,
        "/api/v1/uploads",
        Some(&member_tok),
        None,
        &[],
        Some(&CreateUploadRequest {
            channel_id: Some(ch.id),
            filename: "note.txt".to_string(),
            expected_size: 10,
            expected_sha256: None,
            encryption: None,
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Reading archived channel messages remains allowed.
    let (status, _, _) = send_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/channels/{}/messages", ch.id),
        Some(&member_tok),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    db.cleanup().await;
}

#[tokio::test]
async fn device_keys_stub_returns_feature_disabled_when_e2ee_off() {
    let db = TestDb::new().await;
    let (app, _state) = setup_app_with_config(&db.pool, test_config(vec![], vec![])).await;

    let (status, _, bytes) =
        login_user(&app, "admin_root", "admin-password-123", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let admin_tokens = serde_json::from_slice::<LoginResponse>(&bytes)
        .unwrap()
        .tokens
        .unwrap();

    let member = register_member(&app, &db.pool, "carol_keys", "member-password-123").await;
    let member_tokens = member.tokens.unwrap();

    // Unauthenticated call returns 401.
    let (status, _, _) = send_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/me/devices/{}/keys", member_tokens.device_id),
        None,
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Another user's device returns 404 (ownership enforced before feature check).
    let (status, _, _) = send_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/me/devices/{}/keys", admin_tokens.device_id),
        Some(&member_tokens.access_token),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Unknown device returns 404.
    let (status, _, _) = send_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/me/devices/{}/keys", Uuid::now_v7()),
        Some(&member_tokens.access_token),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Own device returns 400 FeatureDisabled when E2EE is off.
    let (status, _, bytes) = send_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/me/devices/{}/keys", member_tokens.device_id),
        Some(&member_tokens.access_token),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err: ApiError = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err.code, ErrorCode::FeatureDisabled);

    db.cleanup().await;
}

#[tokio::test]
async fn patch_me_status_change_emits_presence_updated_event() {
    let db = TestDb::new().await;
    let (app, state) = setup_app_with_config(&db.pool, test_config(vec![], vec![])).await;

    let member = register_member(&app, &db.pool, "dana_status", "member-password-123").await;
    let member_id = member.user.id;
    let member_tok = member.tokens.unwrap().access_token;

    let mut rx = state.event_hub.subscribe();

    // Updating only display_name must not emit presence_updated.
    let (status, _, _) = send_request(
        &app,
        Method::PATCH,
        "/api/v1/me",
        Some(&member_tok),
        None,
        &[],
        Some(&UpdateMeRequest {
            display_name: Some("Dana New".to_string()),
            email: None,
            status_mode: None,
            custom_status: None,
            status_expires_at: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_log WHERE event_type = 'presence_updated'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(count, 0);

    // Changing status_mode and custom_status appends workspace presence_updated and publishes it.
    let (status, _, bytes) = send_request(
        &app,
        Method::PATCH,
        "/api/v1/me",
        Some(&member_tok),
        None,
        &[],
        Some(&UpdateMeRequest {
            display_name: None,
            email: None,
            status_mode: Some(StatusMode::Dnd),
            custom_status: Some(Some("Focusing".to_string())),
            status_expires_at: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let profile: UserProfile = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(profile.status_mode, StatusMode::Dnd);
    assert_eq!(profile.custom_status.as_deref(), Some("Focusing"));

    let row = sqlx::query(
        "SELECT channel_id, scope, scope_id, payload \
         FROM event_log \
         WHERE event_type = 'presence_updated' \
         ORDER BY seq DESC \
         LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(row.get::<Option<Uuid>, _>("channel_id").is_none());
    assert_eq!(row.get::<String, _>("scope"), "workspace");
    assert!(row.get::<Option<Uuid>, _>("scope_id").is_none());
    let frame: ServerFrame = serde_json::from_value(row.get("payload")).unwrap();
    assert_eq!(
        frame,
        ServerFrame::PresenceUpdated {
            user_id: member_id,
            status_mode: StatusMode::Dnd,
            custom_status: Some("Focusing".to_string()),
        }
    );

    let published = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for PresenceUpdated broadcast")
        .expect("event_hub recv failed");
    assert_eq!(published.scope, "workspace");
    assert_eq!(published.event_type, "presence_updated");

    // Repeating the same status must not emit a duplicate event.
    let (status, _, _) = send_request(
        &app,
        Method::PATCH,
        "/api/v1/me",
        Some(&member_tok),
        None,
        &[],
        Some(&UpdateMeRequest {
            display_name: None,
            email: None,
            status_mode: Some(StatusMode::Dnd),
            custom_status: Some(Some("Focusing".to_string())),
            status_expires_at: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_log WHERE event_type = 'presence_updated'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);

    // Clearing custom_status emits a second presence_updated event.
    let (status, _, _) = send_request(
        &app,
        Method::PATCH,
        "/api/v1/me",
        Some(&member_tok),
        None,
        &[],
        Some(&UpdateMeRequest {
            display_name: None,
            email: None,
            status_mode: None,
            custom_status: Some(None),
            status_expires_at: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_log WHERE event_type = 'presence_updated'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(count, 2);

    db.cleanup().await;
}

#[tokio::test]
async fn cors_denies_by_default_and_allows_configured_origins() {
    let db = TestDb::new().await;
    let (deny_app, _state) = setup_app_with_config(&db.pool, test_config(vec![], vec![])).await;

    let (status, headers, _) = send_request::<()>(
        &deny_app,
        Method::GET,
        "/api/v1/server/info",
        None,
        None,
        &[("origin", "https://evil.example")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    let allow_cfg = test_config(vec![], vec!["https://grid.lan".to_string()]);
    let allow_state = AppState::new(db.pool.clone(), allow_cfg);
    let allow_app = build_router(allow_state);

    let (status, headers, _) = send_request::<()>(
        &allow_app,
        Method::GET,
        "/api/v1/server/info",
        None,
        None,
        &[("origin", "https://grid.lan")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://grid.lan")
    );

    let (status, headers, _) = send_request::<()>(
        &allow_app,
        Method::OPTIONS,
        "/api/v1/auth/login",
        None,
        None,
        &[
            ("origin", "https://grid.lan"),
            ("access-control-request-method", "POST"),
        ],
        None,
    )
    .await;
    assert!(status.is_success(), "expected 2xx preflight, got {status}");
    assert_eq!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://grid.lan")
    );

    let (status, headers, _) = send_request::<()>(
        &allow_app,
        Method::GET,
        "/api/v1/server/info",
        None,
        None,
        &[("origin", "https://evil.example")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    db.cleanup().await;
}
