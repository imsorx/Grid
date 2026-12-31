mod common;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::TestDb;
use grid_proto::{
    ApiError, ChannelDto, ChannelId, ChannelKind, CreateChannelRequest, CreateDmRequest,
    CreateMessageRequest, DeviceInfoInput, EncryptionMode, ErrorCode, LoginRequest, LoginResponse,
    MentionKind, MessageDto, MessageEditDto, ModerationRequest, Page, Permission, PinDto,
    ReadStateDto, RegisterRequest, RegisterResponse, SearchMessageHitDto,
    SetPermissionOverrideRequest, ThreadResponse, UpdateMessageRequest, UpdateReadStateRequest,
    UserId,
};
use grid_server::admin::create_invite;
use grid_server::{bootstrap_workspace, build_router, AppState, BootstrapAdmin, Config};
use serde::Serialize;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::path::PathBuf;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;
use uuid::Uuid;

fn test_config() -> Config {
    let env = HashMap::from([
        (
            "GRID_DATABASE_URL".to_string(),
            "postgres://grid:unused@127.0.0.1:5432/grid".to_string(),
        ),
        (
            "GRID_JWT_SECRET".to_string(),
            "test-jwt-secret-for-messages-suite".to_string(),
        ),
        ("GRID_MASTER_KEY".to_string(), "7b".repeat(32)),
    ]);
    let mut cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned())
        .expect("build test config");
    cfg.data_dir = PathBuf::from("./test-data");
    cfg
}

fn device(name: &str) -> DeviceInfoInput {
    DeviceInfoInput {
        name: name.to_string(),
        platform: "linux".to_string(),
    }
}

async fn setup_app(pool: &PgPool) -> (Router, UserId, ChannelId, AppState) {
    let outcome = bootstrap_workspace(
        pool,
        "Messages Lab",
        Some(BootstrapAdmin {
            username: "admin_root".to_string(),
            password: "admin-password-123".to_string(),
            display_name: Some("Root Admin".to_string()),
        }),
    )
    .await
    .expect("bootstrap workspace");

    let state = AppState::new(pool.clone(), test_config());
    let app = build_router(state.clone());
    (app, outcome.admin_user_id, outcome.general_channel_id, state)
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
    let bytes = to_bytes(res.into_body(), 2 * 1024 * 1024)
        .await
        .expect("read response body");
    (status, bytes.to_vec())
}

async fn raw_request(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    raw_body: &'static str,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let req = builder.body(Body::from(raw_body)).expect("build raw request");
    let res = app.clone().oneshot(req).await.expect("dispatch request");
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 2 * 1024 * 1024)
        .await
        .expect("read response body");
    (status, bytes.to_vec())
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
    let token = resp.tokens.expect("tokens").access_token;
    (resp.user.id, token)
}

async fn send_message(
    app: &Router,
    token: &str,
    channel_id: ChannelId,
    req: &CreateMessageRequest,
) -> (StatusCode, Vec<u8>) {
    json_request(
        app,
        Method::POST,
        &format!("/api/v1/channels/{channel_id}/messages"),
        Some(token),
        Some(req),
    )
    .await
}

async fn create_channel(
    app: &Router,
    token: &str,
    kind: ChannelKind,
    slug: &str,
    name: &str,
    member_ids: Vec<UserId>,
) -> ChannelDto {
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/channels",
        Some(token),
        Some(&CreateChannelRequest {
            category_id: None,
            kind,
            slug: Some(slug.to_string()),
            name: name.to_string(),
            topic: None,
            position: None,
            slowmode_secs: None,
            member_ids,
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create_channel failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).expect("decode ChannelDto")
}

#[tokio::test]
async fn concurrent_send_with_same_client_nonce_returns_single_message_idempotently() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _state) = setup_app(&db.pool).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;

    let nonce = "nonce-idem-001".to_string();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let app_c = app.clone();
        let tok_c = admin_token.clone();
        let nonce_c = nonce.clone();
        handles.push(tokio::spawn(async move {
            send_message(
                &app_c,
                &tok_c,
                general_id,
                &CreateMessageRequest {
                    body: Some("idempotent hello".to_string()),
                    client_nonce: Some(nonce_c),
                    ..Default::default()
                },
            )
            .await
        }));
    }

    let mut ids = Vec::new();
    for h in handles {
        let (status, bytes) = h.await.expect("join task");
        assert!(
            status == StatusCode::CREATED || status == StatusCode::OK,
            "unexpected status {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        let msg: MessageDto = serde_json::from_slice(&bytes).expect("decode MessageDto");
        ids.push(msg.id);
    }

    let first_id = ids[0];
    assert!(ids.iter().all(|id| *id == first_id));

    let msg_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE channel_id = $1 AND client_nonce = $2")
            .bind(general_id.as_uuid())
            .bind(&nonce)
            .fetch_one(&db.pool)
            .await
            .expect("count messages");
    assert_eq!(msg_count, 1);

    let event_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_log WHERE channel_id = $1 AND event_type = 'message_created'",
    )
    .bind(general_id.as_uuid())
    .fetch_one(&db.pool)
    .await
    .expect("count events");
    assert_eq!(event_count, 1);

    db.cleanup().await;
}

#[tokio::test]
async fn e2ee_v1_payload_is_rejected_cleanly_when_feature_flag_off() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _state) = setup_app(&db.pool).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;

    let (status, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            encryption: Some(EncryptionMode::E2eeV1),
            ciphertext: Some("YWJjZA==".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err: ApiError = serde_json::from_slice(&bytes).expect("decode ApiError");
    assert_eq!(err.code, ErrorCode::FeatureDisabled);

    let (status, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("sneaky".to_string()),
            ciphertext: Some("YWJjZA==".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err: ApiError = serde_json::from_slice(&bytes).expect("decode ApiError");
    assert_eq!(err.code, ErrorCode::FeatureDisabled);

    let (status, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("plaintext ok".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created: MessageDto = serde_json::from_slice(&bytes).expect("decode MessageDto");

    let (status, bytes) = json_request(
        &app,
        Method::PATCH,
        &format!("/api/v1/messages/{}", created.id),
        Some(&admin_token),
        Some(&UpdateMessageRequest {
            ciphertext: Some("YWJjZA==".to_string()),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err: ApiError = serde_json::from_slice(&bytes).expect("decode ApiError");
    assert_eq!(err.code, ErrorCode::FeatureDisabled);

    db.cleanup().await;
}

#[tokio::test]
async fn empty_or_overlong_body_returns_422_structured_error() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _state) = setup_app(&db.pool).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (_bob_id, bob_token) =
        register_user_with_role(&db.pool, &app, "bob_val", "Member").await;

    for bad_body in ["", "   \n\t  "] {
        let (status, bytes) = send_message(
            &app,
            &admin_token,
            general_id,
            &CreateMessageRequest {
                body: Some(bad_body.to_string()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let err: ApiError = serde_json::from_slice(&bytes).expect("decode ApiError");
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(!err.message.is_empty());
    }

    let (status, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("a".repeat(4001)),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let err: ApiError = serde_json::from_slice(&bytes).expect("decode ApiError");
    assert_eq!(err.code, ErrorCode::Validation);

    let (status, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("a".repeat(4000)),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created: MessageDto = serde_json::from_slice(&bytes).expect("decode MessageDto");

    // Missing body returns 422
    let (status, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest::default(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let err: ApiError = serde_json::from_slice(&bytes).expect("decode ApiError");
    assert_eq!(err.code, ErrorCode::Validation);

    // Authorization runs before JSON parsing: private channel returns 404, non-author PATCH returns 403
    let secret = create_channel(
        &app,
        &admin_token,
        ChannelKind::PrivateText,
        "secret-val",
        "Secret",
        vec![],
    )
    .await;
    let (status, _) = raw_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", secret.id),
        Some(&bob_token),
        "{not valid json",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = raw_request(
        &app,
        Method::PATCH,
        &format!("/api/v1/messages/{}", created.id),
        Some(&bob_token),
        "{not valid json",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    db.cleanup().await;
}

#[tokio::test]
async fn threads_enforce_single_level_and_mentions_gate_everyone() {
    let db = TestDb::new().await;
    let (app, admin_id, general_id, _state) = setup_app(&db.pool).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (alice_id, alice_token) =
        register_user_with_role(&db.pool, &app, "alice_thr", "Member").await;
    let (bob_id, bob_token) =
        register_user_with_role(&db.pool, &app, "bob_thr", "Member").await;

    let other_ch = create_channel(
        &app,
        &admin_token,
        ChannelKind::PublicText,
        "other-thr",
        "Other",
        vec![],
    )
    .await;
    let (_, other_bytes) = send_message(
        &app,
        &admin_token,
        other_ch.id,
        &CreateMessageRequest {
            body: Some("in other channel".to_string()),
            ..Default::default()
        },
    )
    .await;
    let other_msg: MessageDto = serde_json::from_slice(&other_bytes).unwrap();

    // Member mention parsing: case-insensitive @BOB_THR, ignore code blocks, gate @here/@channel
    let (status, bytes) = send_message(
        &app,
        &alice_token,
        general_id,
        &CreateMessageRequest {
            body: Some("hi @BOB_THR @here @channel ```\n@admin_root\n``` `@admin_root`".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let root: MessageDto = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(root.mentions.len(), 1);
    assert_eq!(root.mentions[0].kind, MentionKind::User);
    assert_eq!(root.mentions[0].target_id, Some(bob_id.as_uuid()));

    // Admin has MENTION_EVERYONE -> @here and @channel are recorded
    let (status, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("ping @here @channel and @alice_thr".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let admin_ping: MessageDto = serde_json::from_slice(&bytes).unwrap();
    assert!(admin_ping.mentions.iter().any(|m| m.kind == MentionKind::Here));
    assert!(admin_ping.mentions.iter().any(|m| m.kind == MentionKind::Channel));
    assert!(admin_ping
        .mentions
        .iter()
        .any(|m| m.kind == MentionKind::User && m.target_id == Some(alice_id.as_uuid())));

    // Cross-channel reply_to_id and thread_root_id return 404 (no existence oracle)
    let (status, _) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("bad reply".to_string()),
            reply_to_id: Some(other_msg.id),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("bad thread".to_string()),
            thread_root_id: Some(other_msg.id),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Valid thread reply
    let (status, bytes) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("first reply".to_string()),
            thread_root_id: Some(root.id),
            reply_to_id: Some(root.id),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let reply1: MessageDto = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply1.thread_root_id, Some(root.id));
    assert_eq!(reply1.reply_to_id, Some(root.id));

    // Nested thread (replying with thread_root_id = reply1.id) rejected with 422
    let (status, bytes) = send_message(
        &app,
        &alice_token,
        general_id,
        &CreateMessageRequest {
            body: Some("nested".to_string()),
            thread_root_id: Some(reply1.id),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let err: ApiError = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err.code, ErrorCode::Validation);

    // Deny SEND_IN_THREADS for Bob -> cannot reply in thread, can still send top-level
    let (status, _) = json_request(
        &app,
        Method::PUT,
        &format!("/api/v1/channels/{general_id}/overrides/users/{bob_id}"),
        Some(&admin_token),
        Some(&SetPermissionOverrideRequest {
            allow: Permission::empty(),
            deny: Permission::SEND_IN_THREADS,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("blocked thread reply".to_string()),
            thread_root_id: Some(root.id),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("top level still works".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Second reply from Alice
    let (status, bytes) = send_message(
        &app,
        &alice_token,
        general_id,
        &CreateMessageRequest {
            body: Some("second reply".to_string()),
            thread_root_id: Some(root.id),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let reply2: MessageDto = serde_json::from_slice(&bytes).unwrap();

    // Private channel does not mention non-members
    let priv_ch = create_channel(
        &app,
        &admin_token,
        ChannelKind::PrivateText,
        "priv-mention",
        "PrivMention",
        vec![alice_id],
    )
    .await;
    let (status, bytes) = send_message(
        &app,
        &alice_token,
        priv_ch.id,
        &CreateMessageRequest {
            body: Some("secret @bob_thr @admin_root".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let priv_msg: MessageDto = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(priv_msg.mentions.len(), 1);
    assert_eq!(priv_msg.mentions[0].target_id, Some(admin_id.as_uuid()));

    // GET /messages/{id}/thread returns root + replies ordered ASC
    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/messages/{}/thread", root.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let thread: ThreadResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(thread.root.id, root.id);
    assert_eq!(thread.root.reply_count, 2);
    assert_eq!(thread.replies.items.len(), 2);
    assert_eq!(thread.replies.items[0].id, reply1.id);
    assert_eq!(thread.replies.items[1].id, reply2.id);

    db.cleanup().await;
}

#[tokio::test]
async fn edit_history_records_previous_body_and_is_restricted_to_author_or_manage_messages() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _state) = setup_app(&db.pool).await;
    let (_alice_id, alice_token) =
        register_user_with_role(&db.pool, &app, "alice_ed", "Member").await;
    let (_bob_id, bob_token) =
        register_user_with_role(&db.pool, &app, "bob_ed", "Member").await;
    let (_mod_id, mod_token) =
        register_user_with_role(&db.pool, &app, "mod_ed", "Moderator").await;

    let (status, bytes) = send_message(
        &app,
        &alice_token,
        general_id,
        &CreateMessageRequest {
            body: Some("v1".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let msg: MessageDto = serde_json::from_slice(&bytes).unwrap();

    // Non-author (even Moderator) cannot edit
    let (status, _) = json_request(
        &app,
        Method::PATCH,
        &format!("/api/v1/messages/{}", msg.id),
        Some(&mod_token),
        Some(&UpdateMessageRequest {
            body: Some("hijack".to_string()),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    for new_body in ["v2", "v3"] {
        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/messages/{}", msg.id),
            Some(&alice_token),
            Some(&UpdateMessageRequest {
                body: Some(new_body.to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let updated: MessageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(updated.body.as_deref(), Some(new_body));
        assert!(updated.edited_at.is_some());
    }

    // Author can read edit history
    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/messages/{}/edits", msg.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let edits: Vec<MessageEditDto> = serde_json::from_slice(&bytes).unwrap();
    let prev_bodies: Vec<&str> = edits.iter().map(|e| e.previous_body.as_str()).collect();
    assert_eq!(prev_bodies, vec!["v2", "v1"]);

    // Moderator with MANAGE_MESSAGES can read edit history
    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/messages/{}/edits", msg.id),
        Some(&mod_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mod_edits: Vec<MessageEditDto> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(mod_edits.len(), 2);

    // Other regular Member gets 403
    let (status, _) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/messages/{}/edits", msg.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let update_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_log WHERE channel_id = $1 AND event_type = 'message_updated'",
    )
    .bind(general_id.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(update_events, 2);

    db.cleanup().await;
}

#[tokio::test]
async fn soft_delete_wipes_body_purges_edits_and_keeps_tombstone_for_thread_replies() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _state) = setup_app(&db.pool).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (alice_id, alice_token) =
        register_user_with_role(&db.pool, &app, "alice_del", "Member").await;
    let (_bob_id, bob_token) =
        register_user_with_role(&db.pool, &app, "bob_del", "Member").await;
    let (mod_id, mod_token) =
        register_user_with_role(&db.pool, &app, "mod_del", "Moderator").await;

    let (status, bytes) = send_message(
        &app,
        &alice_token,
        general_id,
        &CreateMessageRequest {
            body: Some("original secret @bob_del".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let root: MessageDto = serde_json::from_slice(&bytes).unwrap();

    // Edit once so message_edits has a row
    let (status, _) = json_request(
        &app,
        Method::PATCH,
        &format!("/api/v1/messages/{}", root.id),
        Some(&alice_token),
        Some(&UpdateMessageRequest {
            body: Some("edited secret @bob_del".to_string()),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Attach a row in attachments linked to this message
    let att_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO attachments (id, channel_id, message_id, uploader_id, filename, size_bytes, sha256, storage_key) \
         VALUES ($1, $2, $3, $4, 'secret.txt', 12, 'deadbeef', $5)",
    )
    .bind(att_id)
    .bind(general_id.as_uuid())
    .bind(root.id.as_uuid())
    .bind(alice_id.as_uuid())
    .bind(format!("test/{att_id}"))
    .execute(&db.pool)
    .await
    .unwrap();

    // Thread reply anchored to root
    let (status, bytes) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("reply survives".to_string()),
            thread_root_id: Some(root.id),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let reply: MessageDto = serde_json::from_slice(&bytes).unwrap();

    // Other regular member cannot delete
    let (status, _) = json_request::<()>(
        &app,
        Method::DELETE,
        &format!("/api/v1/messages/{}", root.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Moderator soft-deletes root message
    let (status, _) = json_request::<()>(
        &app,
        Method::DELETE,
        &format!("/api/v1/messages/{}", root.id),
        Some(&mod_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Verify DB state
    let row = sqlx::query(
        "SELECT body, deleted_at, deleted_by FROM messages WHERE id = $1",
    )
    .bind(root.id.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let body_in_db: Option<String> = row.get("body");
    let deleted_at: Option<OffsetDateTime> = row.get("deleted_at");
    let deleted_by: Option<Uuid> = row.get("deleted_by");
    assert!(body_in_db.is_none());
    assert!(deleted_at.is_some());
    assert_eq!(deleted_by, Some(mod_id.as_uuid()));

    let edit_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_edits WHERE message_id = $1")
        .bind(root.id.as_uuid())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(edit_count, 0);

    let att_deleted_at: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT deleted_at FROM attachments WHERE id = $1")
            .bind(att_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(att_deleted_at.is_some());

    let mention_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mentions WHERE message_id = $1")
            .bind(root.id.as_uuid())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(mention_count, 0);

    let audit_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_logs WHERE action = 'message.deleted' AND target_id = $1",
    )
    .bind(root.id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audit_count, 1);

    let del_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_log WHERE channel_id = $1 AND event_type = 'message_deleted'",
    )
    .bind(general_id.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(del_events, 1);

    // Edits endpoint returns empty list
    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/messages/{}/edits", root.id),
        Some(&mod_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let edits: Vec<MessageEditDto> = serde_json::from_slice(&bytes).unwrap();
    assert!(edits.is_empty());

    // Thread stays anchored to tombstone root
    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/messages/{}/thread", root.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let thread: ThreadResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(thread.root.body.is_none());
    assert!(thread.root.deleted_at.is_some());
    assert_eq!(thread.root.reply_count, 1);
    assert_eq!(thread.replies.items.len(), 1);
    assert_eq!(thread.replies.items[0].id, reply.id);

    // Private channel non-member (even Moderator) gets 404 everywhere
    let priv_ch = create_channel(
        &app,
        &admin_token,
        ChannelKind::PrivateText,
        "priv-del",
        "PrivDel",
        vec![],
    )
    .await;
    let (_, priv_bytes) = send_message(
        &app,
        &admin_token,
        priv_ch.id,
        &CreateMessageRequest {
            body: Some("admin only".to_string()),
            ..Default::default()
        },
    )
    .await;
    let priv_msg: MessageDto = serde_json::from_slice(&priv_bytes).unwrap();

    for (method, uri) in [
        (Method::GET, format!("/api/v1/messages/{}", priv_msg.id)),
        (Method::DELETE, format!("/api/v1/messages/{}", priv_msg.id)),
        (Method::GET, format!("/api/v1/messages/{}/edits", priv_msg.id)),
        (Method::GET, format!("/api/v1/messages/{}/thread", priv_msg.id)),
    ] {
        let (status, _) = json_request::<()>(&app, method, &uri, Some(&mod_token), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "expected 404 for {uri}");
    }

    db.cleanup().await;
}

#[tokio::test]
async fn reactions_pins_and_channel_plus_thread_read_states_work() {
    let db = TestDb::new().await;
    let (app, _admin_id, general_id, _state) = setup_app(&db.pool).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (alice_id, alice_token) =
        register_user_with_role(&db.pool, &app, "alice_rp", "Member").await;
    let (bob_id, bob_token) =
        register_user_with_role(&db.pool, &app, "bob_rp", "Member").await;
    let (_mod_id, mod_token) =
        register_user_with_role(&db.pool, &app, "mod_rp", "Moderator").await;

    let (status, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("msg1".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let m1: MessageDto = serde_json::from_slice(&bytes).unwrap();

    let (_, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("msg2 @alice_rp".to_string()),
            ..Default::default()
        },
    )
    .await;
    let m2: MessageDto = serde_json::from_slice(&bytes).unwrap();

    let (_, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("thread reply 1".to_string()),
            thread_root_id: Some(m1.id),
            ..Default::default()
        },
    )
    .await;
    let tr1: MessageDto = serde_json::from_slice(&bytes).unwrap();

    let (_, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("thread reply 2 @alice_rp".to_string()),
            thread_root_id: Some(m1.id),
            ..Default::default()
        },
    )
    .await;
    let _tr2: MessageDto = serde_json::from_slice(&bytes).unwrap();

    // Reactions
    let emoji_enc = "%F0%9F%91%8D"; // 👍
    let (status, _) = json_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/messages/{}/reactions/{emoji_enc}", m1.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/messages/{}", m1.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let m1_alice: MessageDto = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(m1_alice.reactions.len(), 1);
    assert_eq!(m1_alice.reactions[0].emoji, "👍");
    assert_eq!(m1_alice.reactions[0].count, 1);
    assert!(m1_alice.reactions[0].me);

    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/messages/{}", m1.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let m1_bob: MessageDto = serde_json::from_slice(&bytes).unwrap();
    assert!(!m1_bob.reactions[0].me);

    // Deny ADD_REACTIONS for Bob
    let (status, _) = json_request(
        &app,
        Method::PUT,
        &format!("/api/v1/channels/{general_id}/overrides/users/{bob_id}"),
        Some(&admin_token),
        Some(&SetPermissionOverrideRequest {
            allow: Permission::empty(),
            deny: Permission::ADD_REACTIONS,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = json_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/messages/{}/reactions/{emoji_enc}", m1.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Delete reaction
    let (status, _) = json_request::<()>(
        &app,
        Method::DELETE,
        &format!("/api/v1/messages/{}/reactions/{emoji_enc}", m1.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Pins: Member denied, Moderator allowed
    let (status, _) = json_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/channels/{general_id}/pins/{}", m1.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = json_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/channels/{general_id}/pins/{}", m1.id),
        Some(&mod_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/channels/{general_id}/pins"),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let pins: Vec<PinDto> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].message.id, m1.id);

    let (status, _) = json_request::<()>(
        &app,
        Method::DELETE,
        &format!("/api/v1/channels/{general_id}/pins/{}", m1.id),
        Some(&mod_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Channel read state: reading up to m1 leaves m2 unread with 1 mention
    let (status, bytes) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/read"),
        Some(&alice_token),
        Some(&UpdateReadStateRequest {
            last_read_message_id: m1.id,
            thread_root_id: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rs: ReadStateDto = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(rs.last_read_message_id, Some(m1.id));
    assert_eq!(rs.thread_root_id, None);
    assert_eq!(rs.unread_count, Some(1));
    assert_eq!(rs.mention_count, 1);

    // Cross-channel last_read_message_id and thread_root_id return 404 (no existence oracle)
    let secret_ch = create_channel(
        &app,
        &admin_token,
        ChannelKind::PrivateText,
        "secret-read",
        "SecretRead",
        vec![],
    )
    .await;
    let (_, secret_bytes) = send_message(
        &app,
        &admin_token,
        secret_ch.id,
        &CreateMessageRequest {
            body: Some("secret msg".to_string()),
            ..Default::default()
        },
    )
    .await;
    let secret_msg: MessageDto = serde_json::from_slice(&secret_bytes).unwrap();

    let (status, _) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/read"),
        Some(&alice_token),
        Some(&UpdateReadStateRequest {
            last_read_message_id: secret_msg.id,
            thread_root_id: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/read"),
        Some(&alice_token),
        Some(&UpdateReadStateRequest {
            last_read_message_id: m1.id,
            thread_root_id: Some(secret_msg.id),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Passing thread reply without thread_root_id returns 422
    let (status, _) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/read"),
        Some(&alice_token),
        Some(&UpdateReadStateRequest {
            last_read_message_id: tr1.id,
            thread_root_id: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Thread read state: reading up to tr1 leaves tr2 unread with 1 mention
    let (status, bytes) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/read"),
        Some(&alice_token),
        Some(&UpdateReadStateRequest {
            last_read_message_id: tr1.id,
            thread_root_id: Some(m1.id),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let trs: ReadStateDto = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(trs.thread_root_id, Some(m1.id));
    assert_eq!(trs.last_read_message_id, Some(tr1.id));
    assert_eq!(trs.unread_count, Some(1));
    assert_eq!(trs.mention_count, 1);

    // Read state updated events are strictly user-scoped
    let user_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_log \
         WHERE event_type = 'read_state_updated' AND scope = 'user' AND scope_id = $1",
    )
    .bind(alice_id.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(user_events, 2);

    // Channel read state wasn't overwritten by thread read state
    let ch_last: Uuid = sqlx::query_scalar(
        "SELECT last_read_message_id FROM read_states WHERE channel_id = $1 AND user_id = $2",
    )
    .bind(general_id.as_uuid())
    .bind(alice_id.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(ch_last, m1.id.as_uuid());

    // Advance channel read state to m2 -> 0 unread, 0 mentions
    let (status, bytes) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/channels/{general_id}/read"),
        Some(&alice_token),
        Some(&UpdateReadStateRequest {
            last_read_message_id: m2.id,
            thread_root_id: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rs2: ReadStateDto = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(rs2.unread_count, Some(0));
    assert_eq!(rs2.mention_count, 0);

    db.cleanup().await;
}

#[tokio::test]
async fn search_messages_uses_fts_and_never_leaks_private_channels_or_dms_or_deleted_messages() {
    let db = TestDb::new().await;
    let (app, admin_id, general_id, _state) = setup_app(&db.pool).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (alice_id, alice_token) =
        register_user_with_role(&db.pool, &app, "alice_srch", "Member").await;
    let (bob_id, bob_token) =
        register_user_with_role(&db.pool, &app, "bob_srch", "Moderator").await;
    let (carol_id, carol_token) =
        register_user_with_role(&db.pool, &app, "carol_srch", "Member").await;

    // 1. Visible public message
    let (_, bytes) = send_message(
        &app,
        &alice_token,
        general_id,
        &CreateMessageRequest {
            body: Some("Calibrate the optical spectrometer today".to_string()),
            ..Default::default()
        },
    )
    .await;
    let visible_msg: MessageDto = serde_json::from_slice(&bytes).unwrap();

    // 2. Public channel where Bob has VIEW_CHANNEL denied
    let no_view_ch = create_channel(
        &app,
        &admin_token,
        ChannelKind::PublicText,
        "no-view-srch",
        "NoView",
        vec![],
    )
    .await;
    let (status, _) = json_request(
        &app,
        Method::PUT,
        &format!("/api/v1/channels/{}/overrides/users/{bob_id}", no_view_ch.id),
        Some(&admin_token),
        Some(&SetPermissionOverrideRequest {
            allow: Permission::empty(),
            deny: Permission::VIEW_CHANNEL,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = send_message(
        &app,
        &admin_token,
        no_view_ch.id,
        &CreateMessageRequest {
            body: Some("hidden view spectrometer".to_string()),
            ..Default::default()
        },
    )
    .await;

    // 3. Public channel where Bob has SEARCH_MESSAGES denied
    let no_search_ch = create_channel(
        &app,
        &admin_token,
        ChannelKind::PublicText,
        "no-search-srch",
        "NoSearch",
        vec![],
    )
    .await;
    let (status, _) = json_request(
        &app,
        Method::PUT,
        &format!("/api/v1/channels/{}/overrides/users/{bob_id}", no_search_ch.id),
        Some(&admin_token),
        Some(&SetPermissionOverrideRequest {
            allow: Permission::empty(),
            deny: Permission::SEARCH_MESSAGES,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = send_message(
        &app,
        &admin_token,
        no_search_ch.id,
        &CreateMessageRequest {
            body: Some("hidden search spectrometer".to_string()),
            ..Default::default()
        },
    )
    .await;

    // 4. Private channel where Bob (even as Moderator) is NOT a member
    let priv_ch = create_channel(
        &app,
        &admin_token,
        ChannelKind::PrivateText,
        "priv-srch",
        "PrivSearch",
        vec![alice_id],
    )
    .await;
    let (_, priv_bytes) = send_message(
        &app,
        &alice_token,
        priv_ch.id,
        &CreateMessageRequest {
            body: Some("private spectrometer reading".to_string()),
            ..Default::default()
        },
    )
    .await;
    let priv_msg: MessageDto = serde_json::from_slice(&priv_bytes).unwrap();

    // 5. DM between Alice and Carol (neither Bob nor Admin is a member)
    let (status, dm_bytes) = json_request(
        &app,
        Method::POST,
        "/api/v1/dms",
        Some(&alice_token),
        Some(&CreateDmRequest {
            recipient_ids: vec![carol_id],
            name: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let dm: ChannelDto = serde_json::from_slice(&dm_bytes).unwrap();
    let _ = send_message(
        &app,
        &carol_token,
        dm.id,
        &CreateMessageRequest {
            body: Some("dm spectrometer secret".to_string()),
            ..Default::default()
        },
    )
    .await;

    // 6. Soft-deleted message in general
    let (_, del_bytes) = send_message(
        &app,
        &alice_token,
        general_id,
        &CreateMessageRequest {
            body: Some("deleted spectrometer log".to_string()),
            ..Default::default()
        },
    )
    .await;
    let del_msg: MessageDto = serde_json::from_slice(&del_bytes).unwrap();
    let (status, _) = json_request::<()>(
        &app,
        Method::DELETE,
        &format!("/api/v1/messages/{}", del_msg.id),
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // 7. e2ee_v1 message row directly in DB (must never appear in FTS)
    sqlx::query(
        "INSERT INTO messages (id, channel_id, author_id, encryption, body, ciphertext) \
         VALUES ($1, $2, $3, 'e2ee_v1', 'spectrometer e2ee', $4)",
    )
    .bind(Uuid::now_v7())
    .bind(general_id.as_uuid())
    .bind(alice_id.as_uuid())
    .bind(b"cipher".as_slice())
    .execute(&db.pool)
    .await
    .unwrap();

    // Bob searches "spectrometer" -> ONLY visible_msg
    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/messages?q=spectrometer",
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let bob_hits: Page<SearchMessageHitDto> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(bob_hits.items.len(), 1);
    assert_eq!(bob_hits.items[0].message.id, visible_msg.id);
    assert_eq!(bob_hits.items[0].author_username, "alice_srch");
    assert_eq!(bob_hits.items[0].channel_name, "general");

    // Bob cannot probe private channel or search-denied channel
    let (status, _) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/search/messages?q=spectrometer&channel_id={}", priv_ch.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/search/messages?q=spectrometer&channel_id={}", no_search_ch.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin sees public + private, never DM between Alice & Carol, never deleted, never e2ee_v1
    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/messages?q=spectrometer",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let admin_hits: Page<SearchMessageHitDto> = serde_json::from_slice(&bytes).unwrap();
    let hit_ids: Vec<_> = admin_hits.items.iter().map(|h| h.message.id).collect();
    assert!(hit_ids.contains(&visible_msg.id));
    assert!(hit_ids.contains(&priv_msg.id));
    assert!(!hit_ids.contains(&del_msg.id));
    assert_eq!(hit_ids.len(), 4); // general + no_view + no_search + priv

    // Blank query returns 422
    let (status, _) = json_request::<()>(
        &app,
        Method::GET,
        "/api/v1/search/messages?q=%20%20",
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Author filter excludes Alice's message when filtering by admin_id
    let (status, bytes) = json_request::<()>(
        &app,
        Method::GET,
        &format!("/api/v1/search/messages?q=spectrometer&author_id={admin_id}"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let by_admin: Page<SearchMessageHitDto> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(by_admin.items.len(), 2);

    db.cleanup().await;
}

#[tokio::test]
async fn timed_out_user_cannot_send_messages_or_react() {
    let db = TestDb::new().await;
    let (app, admin_id, general_id, _state) = setup_app(&db.pool).await;
    let admin_token = login_user(&app, "admin_root", "admin-password-123")
        .await
        .tokens
        .unwrap()
        .access_token;
    let (bob_id, bob_token) =
        register_user_with_role(&db.pool, &app, "bob_to", "Member").await;

    let (_, bytes) = send_message(
        &app,
        &admin_token,
        general_id,
        &CreateMessageRequest {
            body: Some("target message".to_string()),
            ..Default::default()
        },
    )
    .await;
    let target: MessageDto = serde_json::from_slice(&bytes).unwrap();

    let (status, bytes) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("bob original".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let bob_msg: MessageDto = serde_json::from_slice(&bytes).unwrap();

    // Timeout Bob for 1 hour
    let (status, _) = json_request(
        &app,
        Method::POST,
        &format!("/api/v1/users/{bob_id}/timeout"),
        Some(&admin_token),
        Some(&ModerationRequest {
            reason: Some("cooldown".to_string()),
            expires_at: Some(OffsetDateTime::now_utc() + Duration::hours(1)),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("should fail".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = json_request(
        &app,
        Method::PATCH,
        &format!("/api/v1/messages/{}", bob_msg.id),
        Some(&bob_token),
        Some(&UpdateMessageRequest {
            body: Some("bob edited while timed out".to_string()),
            ciphertext: None,
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = json_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/messages/{}/reactions/%F0%9F%91%8D", target.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Untimeout lifts the block
    sqlx::query(
        "INSERT INTO moderation_actions (id, action, target_user_id, actor_id, reason) \
         VALUES ($1, 'untimeout', $2, $3, 'lifted')",
    )
    .bind(Uuid::now_v7())
    .bind(bob_id.as_uuid())
    .bind(admin_id.as_uuid())
    .execute(&db.pool)
    .await
    .unwrap();

    let (status, _) = send_message(
        &app,
        &bob_token,
        general_id,
        &CreateMessageRequest {
            body: Some("back online".to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = json_request(
        &app,
        Method::PATCH,
        &format!("/api/v1/messages/{}", bob_msg.id),
        Some(&bob_token),
        Some(&UpdateMessageRequest {
            body: Some("bob edited after untimeout".to_string()),
            ciphertext: None,
            encryption_meta: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = json_request::<()>(
        &app,
        Method::PUT,
        &format!("/api/v1/messages/{}/reactions/%F0%9F%91%8D", target.id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    db.cleanup().await;
}
