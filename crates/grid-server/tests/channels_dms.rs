mod common;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::TestDb;
use grid_proto::{
    ApiError, CategoryDto, ChannelDto, ChannelKind, ChannelMemberDto, ChannelMemberOverrideDto,
    ChannelRoleOverrideDto, CreateCategoryRequest, CreateChannelRequest, CreateDmRequest,
    DeviceInfoInput, ErrorCode, LoginRequest, LoginResponse, NotifyLevel, Permission,
    RegisterRequest, RegisterResponse, RoleId, SetPermissionOverrideRequest, UpdateCategoryRequest,
    UpdateChannelMemberRequest, UpdateChannelRequest, UserId,
};
use grid_server::admin::create_invite;
use grid_server::services::permissions::effective_channel_perms;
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
            "test-jwt-secret-for-channels-suite".to_string(),
        ),
        ("GRID_MASTER_KEY".to_string(), "6a".repeat(32)),
    ]);
    let mut cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned())
        .expect("build test config");
    cfg.data_dir = PathBuf::from("./test-data");
    cfg
}

fn device(name: &str, platform: &str) -> DeviceInfoInput {
    DeviceInfoInput {
        name: name.to_string(),
        platform: platform.to_string(),
    }
}

async fn setup_app(pool: &PgPool) -> (Router, UserId, grid_proto::ChannelId) {
    let outcome = bootstrap_workspace(
        pool,
        "Channels Lab",
        Some(BootstrapAdmin {
            username: "admin_root".to_string(),
            password: "admin-password-123".to_string(),
            display_name: Some("Root Admin".to_string()),
        }),
    )
    .await
    .expect("bootstrap workspace");

    let app = build_router(AppState::new(pool.clone(), test_config()));
    (app, outcome.admin_user_id, outcome.general_channel_id)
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
    let bytes = to_bytes(res.into_body(), 1024 * 1024)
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
    let req = builder
        .body(Body::from(raw_body))
        .expect("build raw request");
    let res = app.clone().oneshot(req).await.expect("dispatch request");
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1024 * 1024)
        .await
        .expect("read response body");
    (status, bytes.to_vec())
}

async fn login_user(app: &Router, username: &str, password: &str, dev_name: &str) -> LoginResponse {
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
            device: device(dev_name, "linux"),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login failed for {username}");
    serde_json::from_slice(&bytes).expect("parse login response")
}

async fn register_with_role(
    app: &Router,
    pool: &PgPool,
    username: &str,
    role_name: &str,
) -> (UserId, String) {
    let invite = create_invite(pool, Some(role_name), Some(1), Some(24))
        .await
        .expect("create role invite");
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/auth/register",
        None,
        Some(&RegisterRequest {
            username: username.to_string(),
            password: "member-password-123".to_string(),
            display_name: Some(username.to_string()),
            email: None,
            invite_code: Some(invite),
            device: device("Workstation", "linux"),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "register failed for {username}");
    let reg: RegisterResponse = serde_json::from_slice(&bytes).expect("parse register response");
    let token = reg.tokens.expect("active user tokens").access_token;
    (reg.user.id, token)
}

async fn role_id_by_name(pool: &PgPool, name: &str) -> RoleId {
    let id: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("fetch role id");
    RoleId::from_uuid(id)
}

#[tokio::test]
async fn member_can_create_public_and_private_channels_guest_cannot() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _admin_id, _general_id) = setup_app(&pool).await;
        let (_member_id, member_token) = register_with_role(&app, &pool, "alice_mem", "Member").await;
        let (_guest_id, guest_token) = register_with_role(&app, &pool, "gary_gst", "Guest").await;

        // Member creates a public channel
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&member_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PublicText,
                slug: Some("lab-updates".to_string()),
                name: "Lab Updates".to_string(),
                topic: Some("Weekly status".to_string()),
                position: Some(1),
                slowmode_secs: Some(5),
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bytes));
        let public_ch: ChannelDto = serde_json::from_slice(&bytes).expect("parse public channel");
        assert_eq!(public_ch.kind, ChannelKind::PublicText);
        assert_eq!(public_ch.slug.as_deref(), Some("lab-updates"));
        assert_eq!(public_ch.slowmode_secs, 5);

        // Member creates a private channel
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&member_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PrivateText,
                slug: Some("core-research".to_string()),
                name: "Core Research".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bytes));
        let private_ch: ChannelDto = serde_json::from_slice(&bytes).expect("parse private channel");
        assert_eq!(private_ch.kind, ChannelKind::PrivateText);

        // Invalid slug rejected with 422
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&member_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PublicText,
                slug: Some("Invalid Slug!".to_string()),
                name: "Bad Slug".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let err: ApiError = serde_json::from_slice(&bytes).expect("parse api error");
        assert_eq!(err.code, ErrorCode::Validation);

        // Duplicate slug rejected with 409
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&member_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PublicText,
                slug: Some("lab-updates".to_string()),
                name: "Duplicate".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // DM kinds rejected on POST /channels (must use POST /dms)
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&member_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::Dm,
                slug: None,
                name: "nope".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Guest cannot create public or private channels (and gets 403 even with malformed JSON)
        for kind in [ChannelKind::PublicText, ChannelKind::PrivateText] {
            let (status, _) = json_request(
                &app,
                Method::POST,
                "/api/v1/channels",
                Some(&guest_token),
                Some(&CreateChannelRequest {
                    category_id: None,
                    kind,
                    slug: Some("guest-chan".to_string()),
                    name: "Guest Chan".to_string(),
                    topic: None,
                    position: None,
                    slowmode_secs: None,
                    member_ids: vec![],
                }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        let (status, _) = raw_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&guest_token),
            "{not valid json",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Verify audit log entries for channel creation (private name/slug not leaked)
        let audit_rows = sqlx::query(
            "SELECT action, target_id, metadata FROM audit_logs WHERE action = 'channel.created' ORDER BY id ASC",
        )
        .fetch_all(&pool)
        .await
        .expect("fetch audit logs");
        assert_eq!(audit_rows.len(), 2);
        let private_meta: serde_json::Value = audit_rows[1].get("metadata");
        assert_eq!(private_meta["kind"], "private_text");
        assert!(private_meta.get("slug").is_none() || private_meta["slug"].is_null());
    })
    .await;

    db.cleanup().await;
    result.unwrap();
}

#[tokio::test]
async fn public_channel_opt_in_join_and_leave_works() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _admin_id, _general_id) = setup_app(&pool).await;
        let (_creator_id, creator_token) = register_with_role(&app, &pool, "alice_pub", "Member").await;
        let (bob_id, bob_token) = register_with_role(&app, &pool, "bob_joiner", "Member").await;

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&creator_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PublicText,
                slug: Some("random-chat".to_string()),
                name: "Random".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let ch: ChannelDto = serde_json::from_slice(&bytes).expect("parse channel");

        // Bob can browse public channel before joining
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/channels",
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let visible: Vec<ChannelDto> = serde_json::from_slice(&bytes).expect("parse channels");
        assert!(visible.iter().any(|c| c.id == ch.id));

        // Bob is not yet a member
        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/channels/{}/members/{}", ch.id, bob_id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Opt-in join
        let (status, bytes) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/channels/{}/join", ch.id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let member: ChannelMemberDto = serde_json::from_slice(&bytes).expect("parse member");
        assert_eq!(member.channel_id, ch.id);
        assert_eq!(member.user_id, bob_id);
        assert_eq!(member.notify_level, NotifyLevel::All);

        // Idempotent second join does not duplicate event_log entry
        let (status, _) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/channels/{}/join", ch.id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Bob updates own notify_level & muted_until (including double_option clear)
        let mute_until = OffsetDateTime::now_utc() + Duration::hours(2);
        let (status, bytes) = json_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/members/{}", ch.id, bob_id),
            Some(&bob_token),
            Some(&UpdateChannelMemberRequest {
                notify_level: Some(NotifyLevel::Mentions),
                muted_until: Some(Some(mute_until)),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let updated: ChannelMemberDto = serde_json::from_slice(&bytes).expect("parse member");
        assert_eq!(updated.notify_level, NotifyLevel::Mentions);
        assert!(updated.muted_until.is_some());

        let (status, bytes) = raw_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/members/{}", ch.id, bob_id),
            Some(&bob_token),
            r#"{"muted_until":null}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let cleared: ChannelMemberDto = serde_json::from_slice(&bytes).expect("parse member");
        assert_eq!(cleared.notify_level, NotifyLevel::Mentions);
        assert!(cleared.muted_until.is_none());

        // Bob leaves channel
        let (status, _) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/channels/{}/leave", ch.id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/channels/{}/members/{}", ch.id, bob_id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Verify member_joined (once) and member_left (once) in event_log
        let events: Vec<String> = sqlx::query_scalar(
            "SELECT event_type FROM event_log WHERE channel_id = $1 AND event_type IN ('member_joined', 'member_left') ORDER BY seq ASC",
        )
        .bind(ch.id.as_uuid())
        .fetch_all(&pool)
        .await
        .expect("fetch events");
        assert_eq!(events, vec!["member_joined", "member_left"]);
    })
    .await;

    db.cleanup().await;
    result.unwrap();
}

#[tokio::test]
async fn private_channel_hidden_from_non_members_and_unjoined_moderators() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _admin_id, _general_id) = setup_app(&pool).await;
        let (_alice_id, alice_token) = register_with_role(&app, &pool, "alice_priv", "Member").await;
        let (bob_id, bob_token) = register_with_role(&app, &pool, "bob_invited", "Member").await;
        let (_charlie_id, charlie_token) = register_with_role(&app, &pool, "charlie_out", "Member").await;
        let (mod_id, mod_token) = register_with_role(&app, &pool, "mod_unjoined", "Moderator").await;

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&alice_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PrivateText,
                slug: Some("secret-ops".to_string()),
                name: "Secret Ops".to_string(),
                topic: Some("classified".to_string()),
                position: None,
                slowmode_secs: None,
                member_ids: vec![bob_id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let priv_ch: ChannelDto = serde_json::from_slice(&bytes).expect("parse private channel");

        // Members (alice, bob) can see it in GET /channels and GET /channels/{id}
        for tok in [&alice_token, &bob_token] {
            let (status, bytes) = json_request::<()>(
                &app,
                Method::GET,
                "/api/v1/channels",
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let list: Vec<ChannelDto> = serde_json::from_slice(&bytes).expect("parse channels");
            assert!(list.iter().any(|c| c.id == priv_ch.id));

            let (status, _) = json_request::<()>(
                &app,
                Method::GET,
                &format!("/api/v1/channels/{}", priv_ch.id),
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }

        // Non-member AND unjoined Moderator cannot see, fetch, join, or inspect members -> 404
        for tok in [&charlie_token, &mod_token] {
            let (status, bytes) = json_request::<()>(
                &app,
                Method::GET,
                "/api/v1/channels",
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let list: Vec<ChannelDto> = serde_json::from_slice(&bytes).expect("parse channels");
            assert!(!list.iter().any(|c| c.id == priv_ch.id));

            let (status, _) = json_request::<()>(
                &app,
                Method::GET,
                &format!("/api/v1/channels/{}", priv_ch.id),
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);

            let (status, _) = json_request::<()>(
                &app,
                Method::POST,
                &format!("/api/v1/channels/{}/join", priv_ch.id),
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);

            let (status, _) = json_request::<()>(
                &app,
                Method::GET,
                &format!("/api/v1/channels/{}/members/{}", priv_ch.id, bob_id),
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        // Unjoined moderator cannot add themselves via PUT /members/{mod_id} -> 404
        let (status, _) = json_request::<()>(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/members/{}", priv_ch.id, mod_id),
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Private channel creation must be scoped to 'channel' (not 'workspace') in event_log
        let scope: String = sqlx::query_scalar(
            "SELECT scope FROM event_log WHERE channel_id = $1 AND event_type = 'channel_created'",
        )
        .bind(priv_ch.id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("fetch event scope");
        assert_eq!(scope, "channel");

        // Moderator inspecting audit_logs does not see private channel name or slug
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/audit-logs",
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body_str = String::from_utf8_lossy(&bytes);
        assert!(!body_str.contains("secret-ops"));
        assert!(!body_str.contains("Secret Ops"));
    })
    .await;

    db.cleanup().await;
    result.unwrap();
}

#[tokio::test]
async fn role_and_member_channel_overrides_apply_correctly() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _admin_id, _general_id) = setup_app(&pool).await;
        let admin_token = login_user(&app, "admin_root", "admin-password-123", "PC1")
            .await
            .tokens
            .expect("admin tokens")
            .access_token;
        let member_role_id = role_id_by_name(&pool, "Member").await;
        let (alice_id, alice_token) = register_with_role(&app, &pool, "alice_ov", "Member").await;
        let (bob_id, bob_token) = register_with_role(&app, &pool, "bob_ov", "Member").await;

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&admin_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PublicText,
                slug: Some("announcements".to_string()),
                name: "Announcements".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let ch: ChannelDto = serde_json::from_slice(&bytes).expect("parse channel");

        // Regular Member cannot set overrides -> 403 even on malformed JSON
        let (status, _) = raw_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/overrides/roles/{}", ch.id, member_role_id),
            Some(&alice_token),
            "{broken",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Role override: deny VIEW_CHANNEL and SEND_MESSAGES for Member
        let (status, bytes) = json_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/overrides/roles/{}", ch.id, member_role_id),
            Some(&admin_token),
            Some(&SetPermissionOverrideRequest {
                allow: Permission::empty(),
                deny: Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let rov: ChannelRoleOverrideDto = serde_json::from_slice(&bytes).expect("parse role override");
        assert_eq!(rov.deny, Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES);

        let alice_perms = effective_channel_perms(&pool, alice_id, ch.id)
            .await
            .expect("alice perms");
        assert!(!alice_perms.contains(Permission::VIEW_CHANNEL));
        assert!(!alice_perms.contains(Permission::SEND_MESSAGES));

        // Both Alice and Bob cannot see channel in GET /channels or GET /channels/{id}
        for tok in [&alice_token, &bob_token] {
            let (status, bytes) = json_request::<()>(
                &app,
                Method::GET,
                "/api/v1/channels",
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let list: Vec<ChannelDto> = serde_json::from_slice(&bytes).expect("parse channels");
            assert!(!list.iter().any(|c| c.id == ch.id));

            let (status, _) = json_request::<()>(
                &app,
                Method::GET,
                &format!("/api/v1/channels/{}", ch.id),
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        // Member override for Alice: allow VIEW_CHANNEL and SEND_MESSAGES (wins over role deny)
        let (status, bytes) = json_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/overrides/users/{}", ch.id, alice_id),
            Some(&admin_token),
            Some(&SetPermissionOverrideRequest {
                allow: Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES,
                deny: Permission::ATTACH_FILES,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mov: ChannelMemberOverrideDto =
            serde_json::from_slice(&bytes).expect("parse member override");
        assert_eq!(mov.allow, Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES);
        assert_eq!(mov.deny, Permission::ATTACH_FILES);

        let alice_perms = effective_channel_perms(&pool, alice_id, ch.id)
            .await
            .expect("alice perms after override");
        assert!(alice_perms.contains(Permission::VIEW_CHANNEL));
        assert!(alice_perms.contains(Permission::SEND_MESSAGES));
        assert!(!alice_perms.contains(Permission::ATTACH_FILES));

        // Alice can now see it; Bob still cannot
        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/channels/{}", ch.id),
            Some(&alice_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/channels/{}", ch.id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Non-Admin holding MANAGE_CHANNELS cannot grant/deny permissions they do not hold
        // or modify overrides on roles/users at or above their privilege level.
        let (mgr_id, mgr_token) = register_with_role(&app, &pool, "chan_mgr", "Member").await;
        let (mod_id, _mod_token) = register_with_role(&app, &pool, "mod_target", "Moderator").await;
        let admin_role_id = role_id_by_name(&pool, "Admin").await;
        let mod_role_id = role_id_by_name(&pool, "Moderator").await;
        let custom_role_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO roles (id, name, position, permissions, is_default, is_system) \
             VALUES ($1, 'ChannelManager', 20, $2, FALSE, FALSE)",
        )
        .bind(custom_role_id)
        .bind((Permission::member_defaults() | Permission::MANAGE_CHANNELS).bits() as i64)
        .execute(&pool)
        .await
        .expect("insert custom role");
        let peer_role_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO roles (id, name, position, permissions, is_default, is_system) \
             VALUES ($1, 'PeerRole', 20, $2, FALSE, FALSE)",
        )
        .bind(peer_role_id)
        .bind(Permission::VIEW_CHANNEL.bits() as i64)
        .execute(&pool)
        .await
        .expect("insert peer role");
        // Replace Member role so the Member-layer VIEW_CHANNEL deny does not hide the channel.
        sqlx::query("DELETE FROM role_assignments WHERE user_id = $1")
            .bind(mgr_id.as_uuid())
            .execute(&pool)
            .await
            .expect("clear member role");
        sqlx::query("INSERT INTO role_assignments (user_id, role_id) VALUES ($1, $2)")
            .bind(mgr_id.as_uuid())
            .bind(custom_role_id)
            .execute(&pool)
            .await
            .expect("assign custom role");

        // Cannot grant MANAGE_ROLES
        let (status, _) = json_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/overrides/users/{}", ch.id, bob_id),
            Some(&mgr_token),
            Some(&SetPermissionOverrideRequest {
                allow: Permission::MANAGE_ROLES,
                deny: Permission::empty(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Cannot deny permissions caller does not hold
        let (status, _) = json_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/overrides/users/{}", ch.id, bob_id),
            Some(&mgr_token),
            Some(&SetPermissionOverrideRequest {
                allow: Permission::empty(),
                deny: Permission::KICK_MEMBERS,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Cannot target Admin, Moderator, or equal-position role overrides
        for target_role in [admin_role_id, mod_role_id, RoleId::from_uuid(peer_role_id)] {
            let (status, _) = json_request(
                &app,
                Method::PUT,
                &format!("/api/v1/channels/{}/overrides/roles/{}", ch.id, target_role),
                Some(&mgr_token),
                Some(&SetPermissionOverrideRequest {
                    allow: Permission::empty(),
                    deny: Permission::SEND_MESSAGES,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // Cannot target Admin or Moderator user overrides
        for target_user in [_admin_id, mod_id] {
            let (status, _) = json_request(
                &app,
                Method::PUT,
                &format!("/api/v1/channels/{}/overrides/users/{}", ch.id, target_user),
                Some(&mgr_token),
                Some(&SetPermissionOverrideRequest {
                    allow: Permission::empty(),
                    deny: Permission::SEND_MESSAGES,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // Same ChannelManager CAN grant/deny permissions it holds on lower-privilege Member user and role
        let (status, _) = json_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/overrides/users/{}", ch.id, bob_id),
            Some(&mgr_token),
            Some(&SetPermissionOverrideRequest {
                allow: Permission::VIEW_CHANNEL,
                deny: Permission::ATTACH_FILES,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = json_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/overrides/roles/{}", ch.id, member_role_id),
            Some(&mgr_token),
            Some(&SetPermissionOverrideRequest {
                allow: Permission::empty(),
                deny: Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Private channel member override audit metadata must redact user_id/allow/deny
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&admin_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PrivateText,
                slug: Some("priv-audit-check".to_string()),
                name: "Private Audit Check".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![bob_id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let priv_ch: ChannelDto = serde_json::from_slice(&bytes).expect("parse private channel");

        let (status, _) = json_request(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/overrides/users/{}", priv_ch.id, bob_id),
            Some(&admin_token),
            Some(&SetPermissionOverrideRequest {
                allow: Permission::SEND_MESSAGES,
                deny: Permission::ATTACH_FILES,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let override_meta: serde_json::Value = sqlx::query_scalar(
            "SELECT metadata FROM audit_logs \
             WHERE action = 'channel.member_override_updated' AND target_id = $1 \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(priv_ch.id.to_string())
        .fetch_one(&pool)
        .await
        .expect("fetch member override audit metadata");
        assert_eq!(override_meta, serde_json::json!({ "kind": "private_text" }));
    })
    .await;

    db.cleanup().await;
    result.unwrap();
}

#[tokio::test]
async fn dm_pair_key_deduplicates_1_to_1_dm_regardless_of_initiator_order() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _admin_id, _general_id) = setup_app(&pool).await;
        let (alice_id, alice_token) = register_with_role(&app, &pool, "alice_dm", "Member").await;
        let (bob_id, bob_token) = register_with_role(&app, &pool, "bob_dm", "Member").await;
        let (_charlie_id, charlie_token) = register_with_role(&app, &pool, "charlie_dm", "Member").await;
        let admin_token = login_user(&app, "admin_root", "admin-password-123", "PC1")
            .await
            .tokens
            .expect("admin tokens")
            .access_token;

        // Alice initiates DM with Bob
        let (status, bytes) = json_request(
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
        assert_eq!(status, StatusCode::CREATED);
        let dm1: ChannelDto = serde_json::from_slice(&bytes).expect("parse dm1");
        assert_eq!(dm1.kind, ChannelKind::Dm);

        // Bob initiates DM with Alice -> same canonical channel ID
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/dms",
            Some(&bob_token),
            Some(&CreateDmRequest {
                recipient_ids: vec![alice_id],
                name: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let dm2: ChannelDto = serde_json::from_slice(&bytes).expect("parse dm2");
        assert_eq!(dm1.id, dm2.id);

        // Concurrent initiation also deduplicates cleanly
        let req_a = CreateDmRequest {
            recipient_ids: vec![bob_id],
            name: None,
        };
        let req_b = CreateDmRequest {
            recipient_ids: vec![alice_id],
            name: None,
        };
        let (r1, r2) = tokio::join!(
            json_request(
                &app,
                Method::POST,
                "/api/v1/dms",
                Some(&alice_token),
                Some(&req_a),
            ),
            json_request(
                &app,
                Method::POST,
                "/api/v1/dms",
                Some(&bob_token),
                Some(&req_b),
            ),
        );
        assert!(r1.0.is_success() && r2.0.is_success());
        let dm3: ChannelDto = serde_json::from_slice(&r1.1).expect("parse dm3");
        let dm4: ChannelDto = serde_json::from_slice(&r2.1).expect("parse dm4");
        assert_eq!(dm3.id, dm1.id);
        assert_eq!(dm4.id, dm1.id);

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channels WHERE kind = 'dm'")
            .fetch_one(&pool)
            .await
            .expect("count dms");
        assert_eq!(count, 1);

        // Non-members (even Admin!) cannot view a 1:1 DM they are not in
        for tok in [&charlie_token, &admin_token] {
            let (status, _) = json_request::<()>(
                &app,
                Method::GET,
                &format!("/api/v1/channels/{}", dm1.id),
                Some(tok),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        // Cannot add a third member to a 1:1 DM
        let (status, _) = json_request::<()>(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/members/{}", dm1.id, _charlie_id),
            Some(&alice_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Reopening an existing 1:1 DM after Bob leaves re-adds Bob and emits member_joined only for Bob
        let (status, _) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/channels/{}/leave", dm1.id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/channels/{}", dm1.id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, bytes) = json_request(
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
        assert_eq!(status, StatusCode::OK);
        let dm_reopened: ChannelDto = serde_json::from_slice(&bytes).expect("parse reopened dm");
        assert_eq!(dm_reopened.id, dm1.id);

        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/channels/{}", dm1.id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let joined_users: Vec<String> = sqlx::query_scalar(
            "SELECT payload->>'user_id' FROM event_log \
             WHERE channel_id = $1 AND event_type = 'member_joined' \
             ORDER BY seq ASC",
        )
        .bind(dm1.id.as_uuid())
        .fetch_all(&pool)
        .await
        .expect("fetch member_joined events");
        assert_eq!(joined_users, vec![bob_id.to_string()]);

        // Calling POST /dms again when both are already members emits no extra member_joined event
        let (status, _) = json_request(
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
        assert_eq!(status, StatusCode::OK);

        let joined_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM event_log WHERE channel_id = $1 AND event_type = 'member_joined'",
        )
        .bind(dm1.id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("count member_joined events");
        assert_eq!(joined_count, 1);
    })
    .await;

    db.cleanup().await;
    result.unwrap();
}

#[tokio::test]
async fn group_dm_host_can_add_and_remove_members_non_host_cannot() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _admin_id, _general_id) = setup_app(&pool).await;
        let (_host_id, host_token) = register_with_role(&app, &pool, "host_grp", "Member").await;
        let (bob_id, bob_token) = register_with_role(&app, &pool, "bob_grp", "Member").await;
        let (carol_id, carol_token) = register_with_role(&app, &pool, "carol_grp", "Member").await;
        let (dave_id, dave_token) = register_with_role(&app, &pool, "dave_grp", "Member").await;

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/dms",
            Some(&host_token),
            Some(&CreateDmRequest {
                recipient_ids: vec![bob_id, carol_id],
                name: Some("Study Group".to_string()),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let grp: ChannelDto = serde_json::from_slice(&bytes).expect("parse group dm");
        assert_eq!(grp.kind, ChannelKind::GroupDm);
        assert_eq!(grp.name, "Study Group");

        // Non-host (Bob) cannot add Dave or remove Carol -> 403
        let (status, _) = json_request::<()>(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/members/{}", grp.id, dave_id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/channels/{}/members/{}", grp.id, carol_id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Host adds Dave -> 200 and Dave can see the group DM
        let (status, bytes) = json_request::<()>(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/members/{}", grp.id, dave_id),
            Some(&host_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let dave_member: ChannelMemberDto = serde_json::from_slice(&bytes).expect("parse member");
        assert_eq!(dave_member.user_id, dave_id);

        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/channels/{}", grp.id),
            Some(&dave_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Host removes Carol -> 204 and Carol can no longer see the group DM
        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/channels/{}/members/{}", grp.id, carol_id),
            Some(&host_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/channels/{}", grp.id),
            Some(&carol_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Non-host Bob CAN leave on his own
        let (status, _) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/channels/{}/leave", grp.id),
            Some(&bob_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    })
    .await;

    db.cleanup().await;
    result.unwrap();
}

#[tokio::test]
async fn guest_cannot_dm_user_without_shared_channel() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _admin_id, general_id) = setup_app(&pool).await;
        let (_guest_id, guest_token) = register_with_role(&app, &pool, "gary_only", "Guest").await;
        let (alice_id, alice_token) = register_with_role(&app, &pool, "alice_peer", "Member").await;
        let (stranger_id, _stranger_token) =
            register_with_role(&app, &pool, "sam_stranger", "Member").await;

        // Guest leaves #general so they share no channels with anyone
        let (status, _) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/channels/{}/leave", general_id),
            Some(&guest_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Guest cannot initiate 1:1 DM with stranger -> 403
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/dms",
            Some(&guest_token),
            Some(&CreateDmRequest {
                recipient_ids: vec![stranger_id],
                name: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Nonexistent and inactive users must also return 403 (no user-existence oracle)
        let missing_id = UserId::from_uuid(Uuid::now_v7());
        let (inactive_id, _inactive_token) =
            register_with_role(&app, &pool, "inactive_peer", "Member").await;
        sqlx::query("UPDATE users SET account_state = 'deactivated' WHERE id = $1")
            .bind(inactive_id.as_uuid())
            .execute(&pool)
            .await
            .expect("deactivate user");
        for target_id in [missing_id, inactive_id] {
            let (status, _) = json_request(
                &app,
                Method::POST,
                "/api/v1/dms",
                Some(&guest_token),
                Some(&CreateDmRequest {
                    recipient_ids: vec![target_id],
                    name: None,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // Guest cannot initiate group DM including a user without a shared channel -> 403
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/dms",
            Some(&guest_token),
            Some(&CreateDmRequest {
                recipient_ids: vec![alice_id, stranger_id],
                name: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Once Alice adds Guest and Bob to a shared private channel, Guest CAN DM Alice
        // and create a group DM with Alice and Bob, but CANNOT add Stranger to that group DM.
        let (bob_id, _bob_token) = register_with_role(&app, &pool, "bob_peer", "Member").await;
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&alice_token),
            Some(&CreateChannelRequest {
                category_id: None,
                kind: ChannelKind::PrivateText,
                slug: Some("guest-room".to_string()),
                name: "Guest Room".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![_guest_id, bob_id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/dms",
            Some(&guest_token),
            Some(&CreateDmRequest {
                recipient_ids: vec![alice_id],
                name: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let dm: ChannelDto = serde_json::from_slice(&bytes).expect("parse dm");
        assert_eq!(dm.kind, ChannelKind::Dm);

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/dms",
            Some(&guest_token),
            Some(&CreateDmRequest {
                recipient_ids: vec![alice_id, bob_id],
                name: Some("Guest Group".to_string()),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let grp: ChannelDto = serde_json::from_slice(&bytes).expect("parse guest group dm");

        // Guest host cannot bypass shared-channel restriction by adding stranger to group DM
        let (status, _) = json_request::<()>(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/members/{}", grp.id, stranger_id),
            Some(&guest_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Guest host CAN remove and re-add Bob (who still shares guest-room)
        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/channels/{}/members/{}", grp.id, bob_id),
            Some(&guest_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = json_request::<()>(
            &app,
            Method::PUT,
            &format!("/api/v1/channels/{}/members/{}", grp.id, bob_id),
            Some(&guest_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/dms",
            Some(&guest_token),
            Some(&CreateDmRequest {
                recipient_ids: vec![stranger_id],
                name: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    })
    .await;

    db.cleanup().await;
    result.unwrap();
}

#[tokio::test]
async fn categories_and_channel_update_delete_lifecycle() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _admin_id, _general_id) = setup_app(&pool).await;
        let admin_token = login_user(&app, "admin_root", "admin-password-123", "PC1")
            .await
            .tokens
            .expect("admin tokens")
            .access_token;
        let (_member_id, member_token) = register_with_role(&app, &pool, "mem_cat", "Member").await;

        // Member cannot create category -> 403 even with malformed JSON
        let (status, _) = raw_request(
            &app,
            Method::POST,
            "/api/v1/categories",
            Some(&member_token),
            "{bad",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Admin creates, lists, updates category
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/categories",
            Some(&admin_token),
            Some(&CreateCategoryRequest {
                name: "Research".to_string(),
                position: Some(5),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let cat: CategoryDto = serde_json::from_slice(&bytes).expect("parse category");
        assert_eq!(cat.name, "Research");
        assert_eq!(cat.position, 5);

        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/categories",
            Some(&member_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let cats: Vec<CategoryDto> = serde_json::from_slice(&bytes).expect("parse categories");
        assert!(cats.iter().any(|c| c.id == cat.id));

        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/categories/{}", cat.id),
            Some(&admin_token),
            Some(&UpdateCategoryRequest {
                name: Some("Labs".to_string()),
                position: Some(2),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let cat_updated: CategoryDto = serde_json::from_slice(&bytes).expect("parse updated cat");
        assert_eq!(cat_updated.name, "Labs");
        assert_eq!(cat_updated.position, 2);

        // Admin creates channel in category, then patches with double_option clears
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&admin_token),
            Some(&CreateChannelRequest {
                category_id: Some(cat.id),
                kind: ChannelKind::PublicText,
                slug: Some("robotics".to_string()),
                name: "Robotics".to_string(),
                topic: Some("Arms & sensors".to_string()),
                position: Some(1),
                slowmode_secs: Some(0),
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let ch: ChannelDto = serde_json::from_slice(&bytes).expect("parse channel");
        assert_eq!(ch.category_id, Some(cat.id));

        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/channels/{}", ch.id),
            Some(&admin_token),
            Some(&UpdateChannelRequest {
                category_id: Some(None),
                name: Some("Robotics Lab".to_string()),
                slug: None,
                topic: Some(None),
                position: None,
                slowmode_secs: Some(10),
                archived: Some(true),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ch_updated: ChannelDto = serde_json::from_slice(&bytes).expect("parse updated ch");
        assert!(ch_updated.category_id.is_none());
        assert!(ch_updated.topic.is_none());
        assert_eq!(ch_updated.name, "Robotics Lab");
        assert_eq!(ch_updated.slug.as_deref(), Some("robotics"));
        assert_eq!(ch_updated.slowmode_secs, 10);
        assert!(ch_updated.archived_at.is_some());

        // Place a public channel and a private channel inside the category, then delete the category
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&admin_token),
            Some(&CreateChannelRequest {
                category_id: Some(cat.id),
                kind: ChannelKind::PublicText,
                slug: Some("cat-pub".to_string()),
                name: "Cat Public".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let cat_pub: ChannelDto = serde_json::from_slice(&bytes).expect("parse cat pub");

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/channels",
            Some(&admin_token),
            Some(&CreateChannelRequest {
                category_id: Some(cat.id),
                kind: ChannelKind::PrivateText,
                slug: Some("cat-priv".to_string()),
                name: "Cat Private".to_string(),
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: vec![],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let cat_priv: ChannelDto = serde_json::from_slice(&bytes).expect("parse cat priv");

        // Delete category -> 204 and channel_updated events emitted for affected channels
        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/categories/{}", cat.id),
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        for cid in [cat_pub.id, cat_priv.id] {
            let (status, bytes) = json_request::<()>(
                &app,
                Method::GET,
                &format!("/api/v1/channels/{cid}"),
                Some(&admin_token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let fetched: ChannelDto = serde_json::from_slice(&bytes).expect("parse uncategorized");
            assert!(fetched.category_id.is_none());
        }

        let pub_scope: (String, Option<Uuid>, Option<String>) = sqlx::query_as(
            "SELECT scope, scope_id, payload->'channel'->>'category_id' \
             FROM event_log WHERE channel_id = $1 AND event_type = 'channel_updated' \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(cat_pub.id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("fetch pub channel_updated");
        assert_eq!(pub_scope.0, "workspace");
        assert_eq!(pub_scope.1, None);
        assert_eq!(pub_scope.2, None);

        let priv_scope: (String, Option<Uuid>, Option<String>) = sqlx::query_as(
            "SELECT scope, scope_id, payload->'channel'->>'category_id' \
             FROM event_log WHERE channel_id = $1 AND event_type = 'channel_updated' \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(cat_priv.id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("fetch priv channel_updated");
        assert_eq!(priv_scope.0, "channel");
        assert_eq!(priv_scope.1, Some(cat_priv.id.as_uuid()));
        assert_eq!(priv_scope.2, None);

        // Delete channel -> 204 and channel_deleted event survives in event_log
        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/channels/{}", ch.id),
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let deleted_events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM event_log WHERE event_type = 'channel_deleted' AND payload->>'channel_id' = $1",
        )
        .bind(ch.id.to_string())
        .fetch_one(&pool)
        .await
        .expect("count channel_deleted events");
        assert_eq!(deleted_events, 1);
    })
    .await;

    db.cleanup().await;
    result.unwrap();
}
