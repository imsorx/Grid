mod common;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::TestDb;
use grid_proto::{
    AccountState, ApiError, AuditLogDto, CreateInviteRequest, CreateRoleRequest, DeviceInfoInput,
    ErrorCode, InviteDto, LoginRequest, LoginResponse, ModerationActionDto, ModerationActionKind,
    ModerationRequest, Page, Permission, RefreshRequest, RegisterRequest, RegisterResponse,
    RegistrationMode, RoleDto, RoleId, UpdateRoleRequest, UpdateUserRolesRequest,
    UpdateWorkspaceRequest, UserProfile, UserSummary, WorkspaceSettingsDto,
};
use grid_server::admin::create_invite;
use grid_server::services::permissions::{effective_channel_perms, has_workspace_perm};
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
            "test-jwt-secret-for-rbac-suite".to_string(),
        ),
        ("GRID_MASTER_KEY".to_string(), "4d".repeat(32)),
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

async fn setup_app(pool: &PgPool) -> (Router, Uuid, Uuid) {
    let outcome = bootstrap_workspace(
        pool,
        "RBAC Lab",
        Some(BootstrapAdmin {
            username: "admin_root".to_string(),
            password: "admin-password-123".to_string(),
            display_name: Some("Root Admin".to_string()),
        }),
    )
    .await
    .expect("bootstrap workspace");

    let app = build_router(AppState::new(pool.clone(), test_config()));
    (
        app,
        outcome.admin_user_id.as_uuid(),
        outcome.general_channel_id.as_uuid(),
    )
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
    email: Option<&str>,
) -> RegisterResponse {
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
            email: email.map(str::to_string),
            invite_code: Some(invite),
            device: device("Workstation", "linux"),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "register failed for {username}");
    serde_json::from_slice(&bytes).expect("parse register response")
}

async fn role_id_by_name(pool: &PgPool, name: &str) -> RoleId {
    let id: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("fetch role id");
    RoleId::from_uuid(id)
}

async fn active_admin_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(DISTINCT u.id) \
         FROM users u \
         JOIN role_assignments ra ON ra.user_id = u.id \
         JOIN roles r ON r.id = ra.role_id \
         WHERE r.name = 'Admin' AND u.account_state = 'active'",
    )
    .fetch_one(pool)
    .await
    .expect("count active admins")
}

#[tokio::test]
async fn last_admin_cannot_be_demoted_banned_or_kicked_even_concurrently() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, admin_id, _) = setup_app(&pool).await;
        let admin_login = login_user(&app, "admin_root", "admin-password-123", "PC1").await;
        let admin_token = admin_login.tokens.expect("admin tokens").access_token;
        let admin_role_id = role_id_by_name(&pool, "Admin").await;
        let member_role_id = role_id_by_name(&pool, "Member").await;
        let mod_role_id = role_id_by_name(&pool, "Moderator").await;

        // Sole Admin demote to Member -> 409 last_admin_protected
        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/users/{admin_id}/roles"),
            Some(&admin_token),
            Some(&UpdateUserRolesRequest {
                role_ids: vec![member_role_id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let err: ApiError = serde_json::from_slice(&bytes).expect("parse api error");
        assert_eq!(err.code, ErrorCode::LastAdminProtected);

        // Sole Admin demote with empty role_ids -> 409 last_admin_protected
        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/users/{admin_id}/roles"),
            Some(&admin_token),
            Some(&UpdateUserRolesRequest { role_ids: vec![] }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let err: ApiError = serde_json::from_slice(&bytes).expect("parse api error");
        assert_eq!(err.code, ErrorCode::LastAdminProtected);

        // Sole Admin ban -> 409 last_admin_protected
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            &format!("/api/v1/users/{admin_id}/ban"),
            Some(&admin_token),
            Some(&ModerationRequest {
                reason: Some("accidental self-ban".to_string()),
                expires_at: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let err: ApiError = serde_json::from_slice(&bytes).expect("parse api error");
        assert_eq!(err.code, ErrorCode::LastAdminProtected);

        // Sole Admin kick -> 409 last_admin_protected
        let (status, bytes) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/users/{admin_id}/kick"),
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let err: ApiError = serde_json::from_slice(&bytes).expect("parse api error");
        assert_eq!(err.code, ErrorCode::LastAdminProtected);

        // Sole Admin keeping Admin role while adding Moderator succeeds
        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/users/{admin_id}/roles"),
            Some(&admin_token),
            Some(&UpdateUserRolesRequest {
                role_ids: vec![admin_role_id, mod_role_id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let updated: UserProfile = serde_json::from_slice(&bytes).expect("parse profile");
        assert_eq!(updated.roles.len(), 2);

        // Two concurrent demote/ban calls against the sole Admin both return 409 last_admin_protected
        let app_a = app.clone();
        let app_b = app.clone();
        let tok_a = admin_token.clone();
        let tok_b = admin_token.clone();
        let (res_a, res_b) = tokio::join!(
            tokio::spawn(async move {
                json_request(
                    &app_a,
                    Method::PATCH,
                    &format!("/api/v1/users/{admin_id}/roles"),
                    Some(&tok_a),
                    Some(&UpdateUserRolesRequest {
                        role_ids: vec![member_role_id],
                    }),
                )
                .await
            }),
            tokio::spawn(async move {
                json_request::<ModerationRequest>(
                    &app_b,
                    Method::POST,
                    &format!("/api/v1/users/{admin_id}/ban"),
                    Some(&tok_b),
                    None,
                )
                .await
            })
        );
        for res in [res_a.expect("join a"), res_b.expect("join b")] {
            assert_eq!(res.0, StatusCode::CONFLICT);
            let err: ApiError = serde_json::from_slice(&res.1).expect("parse api error");
            assert_eq!(err.code, ErrorCode::LastAdminProtected);
        }
        assert_eq!(active_admin_count(&pool).await, 1);

        // Add a second Admin and concurrently try to remove BOTH separate Admins
        let second = register_with_role(&app, &pool, "admin_two", "Admin", None).await;
        let second_id = second.user.id.as_uuid();
        let second_token = second.tokens.expect("second tokens").access_token;
        assert_eq!(active_admin_count(&pool).await, 2);

        let app_1 = app.clone();
        let app_2 = app.clone();
        let (ban_1, demote_2) = tokio::join!(
            tokio::spawn(async move {
                json_request(
                    &app_1,
                    Method::POST,
                    &format!("/api/v1/users/{admin_id}/ban"),
                    Some(&second_token),
                    Some(&ModerationRequest {
                        reason: Some("race 1".to_string()),
                        expires_at: None,
                    }),
                )
                .await
            }),
            tokio::spawn(async move {
                json_request(
                    &app_2,
                    Method::PATCH,
                    &format!("/api/v1/users/{second_id}/roles"),
                    Some(&admin_token),
                    Some(&UpdateUserRolesRequest {
                        role_ids: vec![member_role_id],
                    }),
                )
                .await
            })
        );
        let (s1, b1) = ban_1.expect("join ban_1");
        let (s2, b2) = demote_2.expect("join demote_2");
        let statuses = [s1, s2];
        assert!(
            statuses.contains(&StatusCode::OK),
            "expected one of the two valid Admin removals to succeed, got {statuses:?}"
        );
        let (loser_status, loser_body) = if s1 == StatusCode::OK {
            (s2, b2)
        } else {
            (s1, b1)
        };
        assert!(
            matches!(loser_status, StatusCode::CONFLICT | StatusCode::FORBIDDEN),
            "losing concurrent removal must fail with 409 or 403, got {loser_status} (statuses={statuses:?})"
        );
        if loser_status == StatusCode::CONFLICT {
            let err: ApiError = serde_json::from_slice(&loser_body).expect("parse conflict error");
            assert_eq!(err.code, ErrorCode::LastAdminProtected);
        }
        assert_eq!(active_admin_count(&pool).await, 1);
    })
    .await;

    db.cleanup().await;
    result.expect("last_admin_cannot_be_demoted_banned_or_kicked_even_concurrently failed");
}

#[tokio::test]
async fn moderator_can_approve_pending_users_and_view_audit_logs_but_cannot_edit_roles_or_workspace()
{
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, admin_id, _) = setup_app(&pool).await;
        let mod_reg = register_with_role(&app, &pool, "mod_alice", "Moderator", None).await;
        let mod_token = mod_reg.tokens.expect("mod tokens").access_token;
        let mem_reg = register_with_role(&app, &pool, "mem_bob", "Member", None).await;
        let mem_id = mem_reg.user.id.as_uuid();
        let admin_role_id = role_id_by_name(&pool, "Admin").await;
        let member_role_id = role_id_by_name(&pool, "Member").await;

        // Switch registration_mode to admin_approval directly
        sqlx::query("UPDATE workspace_settings SET registration_mode = 'admin_approval' WHERE id = 1")
            .execute(&pool)
            .await
            .expect("set admin_approval");

        let register_pending = |uname: &'static str| {
            let app = app.clone();
            async move {
                let (status, bytes) = json_request(
                    &app,
                    Method::POST,
                    "/api/v1/auth/register",
                    None,
                    Some(&RegisterRequest {
                        username: uname.to_string(),
                        password: "pending-password-123".to_string(),
                        display_name: None,
                        email: None,
                        invite_code: None,
                        device: device("Browser", "web"),
                    }),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED);
                serde_json::from_slice::<RegisterResponse>(&bytes).expect("parse pending reg")
            }
        };

        let pending_approve = register_pending("pending_one").await;
        let pending_reject = register_pending("pending_two").await;

        // Moderator lists pending users
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/pending-users",
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let pending_list: Vec<UserSummary> = serde_json::from_slice(&bytes).expect("parse pending");
        assert_eq!(pending_list.len(), 2);

        // Moderator approves pending_one
        let (status, bytes) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/admin/pending-users/{}/approve", pending_approve.user.id),
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let approved: UserProfile = serde_json::from_slice(&bytes).expect("parse approved");
        assert_eq!(approved.account_state, AccountState::Active);
        let _ = login_user(&app, "pending_one", "pending-password-123", "Web").await;

        // Moderator rejects pending_two
        let (status, _) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/admin/pending-users/{}/reject", pending_reject.user.id),
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (login_status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "pending_two".to_string(),
                password: "pending-password-123".to_string(),
                device: device("Web", "web"),
            }),
        )
        .await;
        assert_eq!(login_status, StatusCode::FORBIDDEN);

        // Moderator can create/list/revoke Member invites, and invite code is NOT in audit metadata
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/admin/invites",
            Some(&mod_token),
            Some(&CreateInviteRequest {
                role_id: Some(member_role_id),
                max_uses: Some(3),
                expires_in_hours: Some(12),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let invite: InviteDto = serde_json::from_slice(&bytes).expect("parse invite");
        assert!(!invite.code.is_empty());

        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/invites",
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let invites: Vec<InviteDto> = serde_json::from_slice(&bytes).expect("parse invites");
        assert!(invites.iter().any(|i| i.id == invite.id));

        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/admin/invites/{}", invite.id),
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Moderator CANNOT create an Admin invite
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/admin/invites",
            Some(&mod_token),
            Some(&CreateInviteRequest {
                role_id: Some(admin_role_id),
                max_uses: Some(1),
                expires_in_hours: Some(1),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Moderator can timeout a Member (future expires_at required)
        let (status, _) = json_request(
            &app,
            Method::POST,
            &format!("/api/v1/users/{mem_id}/timeout"),
            Some(&mod_token),
            Some(&ModerationRequest {
                reason: Some("past timeout".to_string()),
                expires_at: Some(OffsetDateTime::now_utc() - Duration::minutes(5)),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            &format!("/api/v1/users/{mem_id}/timeout"),
            Some(&mod_token),
            Some(&ModerationRequest {
                reason: Some("cool down".to_string()),
                expires_at: Some(OffsetDateTime::now_utc() + Duration::minutes(30)),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let timeout_dto: ModerationActionDto = serde_json::from_slice(&bytes).expect("parse timeout");
        assert_eq!(timeout_dto.action, ModerationActionKind::Timeout);

        // Moderator CANNOT kick or timeout an Admin
        let (status, _) = json_request::<()>(
            &app,
            Method::POST,
            &format!("/api/v1/users/{admin_id}/kick"),
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = json_request(
            &app,
            Method::POST,
            &format!("/api/v1/users/{admin_id}/timeout"),
            Some(&mod_token),
            Some(&ModerationRequest {
                reason: Some("nope".to_string()),
                expires_at: Some(OffsetDateTime::now_utc() + Duration::minutes(10)),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Moderator can view audit logs and never sees invite code in metadata
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/audit-logs?limit=50",
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let logs: Page<AuditLogDto> = serde_json::from_slice(&bytes).expect("parse audit logs");
        assert!(logs.items.iter().any(|l| l.action == "user.approved"));
        assert!(logs.items.iter().any(|l| l.action == "user.rejected"));
        assert!(logs.items.iter().any(|l| l.action == "invite.created"));
        assert!(logs.items.iter().any(|l| l.action == "invite.revoked"));
        for entry in &logs.items {
            let meta_str = entry.metadata.to_string();
            assert!(
                !meta_str.contains(&invite.code),
                "invite code must never be logged in audit_logs.metadata"
            );
        }

        // Moderator CANNOT ban, edit roles, or access/edit workspace or roles endpoints
        let forbidden_calls = [
            (Method::POST, format!("/api/v1/users/{mem_id}/ban")),
            (Method::DELETE, format!("/api/v1/users/{mem_id}/ban")),
            (Method::GET, "/api/v1/admin/workspace".to_string()),
            (Method::PATCH, "/api/v1/admin/workspace".to_string()),
            (Method::GET, "/api/v1/admin/roles".to_string()),
            (Method::POST, "/api/v1/admin/roles".to_string()),
        ];
        for (method, path) in forbidden_calls {
            let (status, _) =
                json_request::<serde_json::Value>(&app, method, &path, Some(&mod_token), None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "expected 403 for {path}");
        }
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/users/{mem_id}/roles"),
            Some(&mod_token),
            Some(&UpdateUserRolesRequest {
                role_ids: vec![member_role_id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            "/api/v1/admin/workspace",
            Some(&mod_token),
            Some(&UpdateWorkspaceRequest {
                name: Some("Hacked".to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    })
    .await;

    db.cleanup().await;
    result.expect(
        "moderator_can_approve_pending_users_and_view_audit_logs_but_cannot_edit_roles_or_workspace failed",
    );
}

#[tokio::test]
async fn ban_revokes_all_sessions_and_records_moderation_and_audit_log() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, admin_id, _) = setup_app(&pool).await;
        let admin_login = login_user(&app, "admin_root", "admin-password-123", "AdminPC").await;
        let admin_token = admin_login.tokens.expect("admin tokens").access_token;

        let member_reg = register_with_role(&app, &pool, "target_user", "Member", None).await;
        let member_id = member_reg.user.id.as_uuid();
        let tokens1 = member_reg.tokens.expect("session 1");
        let login2 = login_user(&app, "target_user", "member-password-123", "Phone").await;
        let tokens2 = login2.tokens.expect("session 2");

        // Kick revokes all active sessions but leaves account active
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            &format!("/api/v1/users/{member_id}/kick"),
            Some(&admin_token),
            Some(&ModerationRequest {
                reason: Some("restart session".to_string()),
                expires_at: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let kick_dto: ModerationActionDto = serde_json::from_slice(&bytes).expect("parse kick");
        assert_eq!(kick_dto.action, ModerationActionKind::Kick);

        for tok in [&tokens1.access_token, &tokens2.access_token] {
            let (s, _) =
                json_request::<()>(&app, Method::GET, "/api/v1/me", Some(tok), None).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED);
        }

        // Kicked user can log in again on 2 new sessions
        let login3 = login_user(&app, "target_user", "member-password-123", "Laptop3").await;
        let tokens3 = login3.tokens.expect("session 3");
        let login4 = login_user(&app, "target_user", "member-password-123", "Phone4").await;
        let tokens4 = login4.tokens.expect("session 4");

        // Ban revokes all active sessions, sets account_state = banned, writes moderation_actions, audit_logs, event_log
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            &format!("/api/v1/users/{member_id}/ban"),
            Some(&admin_token),
            Some(&ModerationRequest {
                reason: Some("spamming".to_string()),
                expires_at: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ban_dto: ModerationActionDto = serde_json::from_slice(&bytes).expect("parse ban");
        assert_eq!(ban_dto.action, ModerationActionKind::Ban);
        assert_eq!(ban_dto.target_user_id.as_uuid(), member_id);
        assert_eq!(ban_dto.actor_id.as_uuid(), admin_id);
        assert_eq!(ban_dto.reason.as_deref(), Some("spamming"));

        for tok in [&tokens3.access_token, &tokens4.access_token] {
            let (s, _) =
                json_request::<()>(&app, Method::GET, "/api/v1/me", Some(tok), None).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED);
        }
        let active_sessions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sessions WHERE user_id = $1 AND revoked_at IS NULL",
        )
        .bind(member_id)
        .fetch_one(&pool)
        .await
        .expect("count active sessions after ban");
        assert_eq!(active_sessions, 0, "ban must revoke all active sessions");

        for rt in [&tokens3.refresh_token, &tokens4.refresh_token] {
            let (s, _) = json_request(
                &app,
                Method::POST,
                "/api/v1/auth/refresh",
                None,
                Some(&RefreshRequest {
                    refresh_token: rt.clone(),
                }),
            )
            .await;
            assert_eq!(s, StatusCode::FORBIDDEN);
        }
        let (login_status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "target_user".to_string(),
                password: "member-password-123".to_string(),
                device: device("PC", "linux"),
            }),
        )
        .await;
        assert_eq!(login_status, StatusCode::FORBIDDEN);

        let mod_row = sqlx::query(
            "SELECT action::text AS action, actor_id, reason \
             FROM moderation_actions \
             WHERE target_user_id = $1 AND action = 'ban' \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(member_id)
        .fetch_one(&pool)
        .await
        .expect("fetch ban moderation row");
        assert_eq!(mod_row.get::<String, _>("action"), "ban");
        assert_eq!(mod_row.get::<Uuid, _>("actor_id"), admin_id);
        assert_eq!(mod_row.get::<Option<String>, _>("reason").as_deref(), Some("spamming"));

        let audit_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM audit_logs \
                 WHERE actor_id = $1 AND action = 'moderation.ban' AND target_id = $2 \
             )",
        )
        .bind(admin_id)
        .bind(member_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("check audit row");
        assert!(audit_exists);

        let ban_events: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT payload FROM event_log \
             WHERE scope = 'user' AND scope_id = $1 AND event_type = 'session_revoked' \
               AND payload->>'reason' = 'banned'",
        )
        .bind(member_id)
        .fetch_all(&pool)
        .await
        .expect("fetch ban session_revoked events");
        assert_eq!(ban_events.len(), 2);

        // Unban restores active state and allows login again
        let (status, bytes) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/users/{member_id}/ban"),
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let unban_dto: ModerationActionDto = serde_json::from_slice(&bytes).expect("parse unban");
        assert_eq!(unban_dto.action, ModerationActionKind::Unban);
        let _ = login_user(&app, "target_user", "member-password-123", "BackAgain").await;
    })
    .await;

    db.cleanup().await;
    result.expect("ban_revokes_all_sessions_and_records_moderation_and_audit_log failed");
}

#[tokio::test]
async fn member_cannot_access_admin_endpoints_or_invites() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _, _) = setup_app(&pool).await;
        let m1 = register_with_role(&app, &pool, "member_one", "Member", Some("m1@example.lan"))
            .await;
        let m2 = register_with_role(&app, &pool, "member_two", "Member", Some("m2@example.lan"))
            .await;
        let m1_token = m1.tokens.expect("m1 tokens").access_token;
        let m2_id = m2.user.id.as_uuid();
        let fake_id = Uuid::now_v7();

        let forbidden_endpoints = [
            (Method::GET, "/api/v1/admin/workspace".to_string()),
            (Method::PATCH, "/api/v1/admin/workspace".to_string()),
            (Method::GET, "/api/v1/admin/roles".to_string()),
            (Method::POST, "/api/v1/admin/roles".to_string()),
            (Method::PATCH, format!("/api/v1/admin/roles/{fake_id}")),
            (Method::DELETE, format!("/api/v1/admin/roles/{fake_id}")),
            (Method::GET, "/api/v1/admin/invites".to_string()),
            (Method::POST, "/api/v1/admin/invites".to_string()),
            (Method::DELETE, format!("/api/v1/admin/invites/{fake_id}")),
            (Method::GET, "/api/v1/admin/pending-users".to_string()),
            (
                Method::POST,
                format!("/api/v1/admin/pending-users/{fake_id}/approve"),
            ),
            (
                Method::POST,
                format!("/api/v1/admin/pending-users/{fake_id}/reject"),
            ),
            (Method::GET, "/api/v1/admin/audit-logs".to_string()),
            (Method::PATCH, format!("/api/v1/users/{m2_id}/roles")),
            (Method::POST, format!("/api/v1/users/{m2_id}/kick")),
            (Method::POST, format!("/api/v1/users/{m2_id}/ban")),
            (Method::DELETE, format!("/api/v1/users/{m2_id}/ban")),
            (Method::POST, format!("/api/v1/users/{m2_id}/timeout")),
        ];

        for (method, path) in forbidden_endpoints {
            let body = if method == Method::PATCH && path.ends_with("/roles") {
                Some(serde_json::json!({ "role_ids": [] }))
            } else if method == Method::POST && path.ends_with("/roles") {
                Some(serde_json::json!({ "name": "Nope", "permissions": Permission::empty() }))
            } else if method == Method::PATCH && path.ends_with("/workspace") {
                Some(serde_json::json!({ "name": "Nope" }))
            } else if method == Method::POST && path.ends_with("/invites") {
                Some(serde_json::json!({}))
            } else if method == Method::POST && path.ends_with("/timeout") {
                Some(serde_json::json!({ "expires_at": (OffsetDateTime::now_utc() + Duration::minutes(10)).format(&time::format_description::well_known::Rfc3339).unwrap() }))
            } else {
                None
            };
            let (status, _) =
                json_request(&app, method.clone(), &path, Some(&m1_token), body.as_ref()).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "expected 403 for member calling {method} {path}"
            );
        }

        // Member can paginate /api/v1/users
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/users?limit=2",
            Some(&m1_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let page1: Page<UserSummary> = serde_json::from_slice(&bytes).expect("parse users page 1");
        assert_eq!(page1.items.len(), 2);
        assert!(page1.has_more);
        let cursor = page1.next_cursor.expect("next_cursor");

        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/users?limit=2&after={cursor}"),
            Some(&m1_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let page2: Page<UserSummary> = serde_json::from_slice(&bytes).expect("parse users page 2");
        assert_eq!(page2.items.len(), 1);
        assert!(!page2.has_more);

        // Member viewing another member's profile has email redacted
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/users/{m2_id}"),
            Some(&m1_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let profile: UserProfile = serde_json::from_slice(&bytes).expect("parse user profile");
        assert_eq!(profile.username, "member_two");
        assert_eq!(profile.email, None);
    })
    .await;

    db.cleanup().await;
    result.expect("member_cannot_access_admin_endpoints_or_invites failed");
}

#[tokio::test]
async fn custom_role_crud_and_role_assignment_roundtrip() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _, general_channel_id) = setup_app(&pool).await;
        let admin_login = login_user(&app, "admin_root", "admin-password-123", "AdminPC").await;
        let admin_token = admin_login.tokens.expect("admin tokens").access_token;
        let admin_role_id = role_id_by_name(&pool, "Admin").await;

        let mem = register_with_role(&app, &pool, "dev_user", "Member", None).await;
        let mem_id = mem.user.id;

        // Workspace settings GET/PATCH
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/workspace",
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ws: WorkspaceSettingsDto = serde_json::from_slice(&bytes).expect("parse workspace");
        assert_eq!(ws.name, "RBAC Lab");

        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            "/api/v1/admin/workspace",
            Some(&admin_token),
            Some(&UpdateWorkspaceRequest {
                name: Some("Grid Lab v3".to_string()),
                description: Some(Some("LAN workspace".to_string())),
                registration_mode: Some(RegistrationMode::Open),
                max_upload_bytes: Some(50_000_000),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ws_updated: WorkspaceSettingsDto =
            serde_json::from_slice(&bytes).expect("parse updated workspace");
        assert_eq!(ws_updated.name, "Grid Lab v3");
        assert_eq!(ws_updated.description.as_deref(), Some("LAN workspace"));
        assert_eq!(ws_updated.registration_mode, RegistrationMode::Open);
        assert_eq!(ws_updated.max_upload_bytes, 50_000_000);

        // Create custom role
        let initial_perms = Permission::VIEW_CHANNEL
            | Permission::SEND_MESSAGES
            | Permission::MANAGE_CHANNELS
            | Permission::MANAGE_MESSAGES;
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/admin/roles",
            Some(&admin_token),
            Some(&CreateRoleRequest {
                name: "Maintainer".to_string(),
                color: Some("#2563eb".to_string()),
                position: Some(30),
                permissions: initial_perms,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let created_role: RoleDto = serde_json::from_slice(&bytes).expect("parse created role");
        assert_eq!(created_role.name, "Maintainer");
        assert!(!created_role.is_system);
        assert_eq!(created_role.permissions, initial_perms);

        // List roles includes system + custom role
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/roles",
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let all_roles: Vec<RoleDto> = serde_json::from_slice(&bytes).expect("parse roles");
        assert!(all_roles.iter().any(|r| r.id == created_role.id));
        assert!(all_roles.iter().any(|r| r.name == "Admin" && r.is_system));

        // Cannot rename/delete system Admin role or strip its permissions
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/admin/roles/{admin_role_id}"),
            Some(&admin_token),
            Some(&UpdateRoleRequest {
                name: Some("SuperAdmin".to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/admin/roles/{admin_role_id}"),
            Some(&admin_token),
            Some(&UpdateRoleRequest {
                permissions: Some(Permission::VIEW_CHANNEL),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/admin/roles/{admin_role_id}"),
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Update custom role
        let updated_perms = initial_perms | Permission::ATTACH_FILES;
        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/admin/roles/{}", created_role.id),
            Some(&admin_token),
            Some(&UpdateRoleRequest {
                name: Some("Channel Maintainer".to_string()),
                color: Some(Some("#16a34a".to_string())),
                position: Some(40),
                permissions: Some(updated_perms),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let updated_role: RoleDto = serde_json::from_slice(&bytes).expect("parse updated role");
        assert_eq!(updated_role.name, "Channel Maintainer");
        assert_eq!(updated_role.position, 40);
        assert_eq!(updated_role.permissions, updated_perms);

        // Assign custom role to user
        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/users/{mem_id}/roles"),
            Some(&admin_token),
            Some(&UpdateUserRolesRequest {
                role_ids: vec![created_role.id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let profile: UserProfile = serde_json::from_slice(&bytes).expect("parse profile");
        assert_eq!(profile.roles.len(), 1);
        assert_eq!(profile.roles[0].id, created_role.id);

        // Permission helpers reflect workspace role + channel role override + member override
        assert!(
            has_workspace_perm(&pool, mem_id, Permission::MANAGE_CHANNELS)
                .await
                .expect("check manage_channels")
        );
        assert!(
            !has_workspace_perm(&pool, mem_id, Permission::MANAGE_ROLES)
                .await
                .expect("check manage_roles")
        );

        sqlx::query(
            "INSERT INTO channel_role_overrides (channel_id, role_id, allow, deny) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(general_channel_id)
        .bind(created_role.id.as_uuid())
        .bind(Permission::MENTION_EVERYONE.bits() as i64)
        .bind(Permission::SEND_MESSAGES.bits() as i64)
        .execute(&pool)
        .await
        .expect("insert role override");

        sqlx::query(
            "INSERT INTO channel_member_overrides (channel_id, user_id, allow, deny) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(general_channel_id)
        .bind(mem_id.as_uuid())
        .bind(Permission::SEND_MESSAGES.bits() as i64)
        .bind(Permission::ATTACH_FILES.bits() as i64)
        .execute(&pool)
        .await
        .expect("insert member override");

        let eff = effective_channel_perms(
            &pool,
            mem_id,
            grid_proto::ChannelId::from_uuid(general_channel_id),
        )
        .await
        .expect("effective channel perms");
        assert!(eff.contains(Permission::SEND_MESSAGES));
        assert!(eff.contains(Permission::MENTION_EVERYONE));
        assert!(!eff.contains(Permission::ATTACH_FILES));

        // Delete custom role and confirm removal from user profile
        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/admin/roles/{}", created_role.id),
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            &format!("/api/v1/users/{mem_id}"),
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let after_delete: UserProfile = serde_json::from_slice(&bytes).expect("parse profile");
        assert!(after_delete.roles.is_empty());

        // Audit log records workspace and role mutations
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/audit-logs?target_type=role",
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let role_logs: Page<AuditLogDto> = serde_json::from_slice(&bytes).expect("parse role logs");
        assert!(role_logs.items.iter().any(|l| l.action == "role.created"));
        assert!(role_logs.items.iter().any(|l| l.action == "role.updated"));
        assert!(role_logs.items.iter().any(|l| l.action == "role.deleted"));

        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/audit-logs?action=workspace.updated",
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ws_logs: Page<AuditLogDto> = serde_json::from_slice(&bytes).expect("parse ws logs");
        assert_eq!(ws_logs.items.len(), 1);
    })
    .await;

    db.cleanup().await;
    result.expect("custom_role_crud_and_role_assignment_roundtrip failed");
}

#[tokio::test]
async fn moderator_cannot_list_or_revoke_admin_or_higher_privilege_invites() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _, _) = setup_app(&pool).await;
        let admin_login = login_user(&app, "admin_root", "admin-password-123", "AdminPC").await;
        let admin_token = admin_login.tokens.expect("admin tokens").access_token;
        let admin_role_id = role_id_by_name(&pool, "Admin").await;
        let member_role_id = role_id_by_name(&pool, "Member").await;

        let mod_reg = register_with_role(&app, &pool, "mod_scoped", "Moderator", None).await;
        let mod_token = mod_reg.tokens.expect("mod tokens").access_token;

        // Admin creates a custom role exceeding Moderator permissions
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/admin/roles",
            Some(&admin_token),
            Some(&CreateRoleRequest {
                name: "BanEnforcer".to_string(),
                color: None,
                position: Some(60),
                permissions: Permission::VIEW_CHANNEL | Permission::BAN_MEMBERS,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let higher_role: RoleDto = serde_json::from_slice(&bytes).expect("parse higher role");

        let create_as_admin = |role_id: Option<RoleId>| {
            let app = app.clone();
            let token = admin_token.clone();
            async move {
                let (status, bytes) = json_request(
                    &app,
                    Method::POST,
                    "/api/v1/admin/invites",
                    Some(&token),
                    Some(&CreateInviteRequest {
                        role_id,
                        max_uses: Some(1),
                        expires_in_hours: Some(24),
                    }),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED);
                serde_json::from_slice::<InviteDto>(&bytes).expect("parse invite")
            }
        };

        let admin_invite = create_as_admin(Some(admin_role_id)).await;
        let higher_invite = create_as_admin(Some(higher_role.id)).await;
        let member_invite = create_as_admin(Some(member_role_id)).await;
        let default_invite = create_as_admin(None).await;

        // Moderator list_invites MUST omit Admin and higher-privilege invites while keeping default & Member invites
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/invites",
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mod_invites: Vec<InviteDto> = serde_json::from_slice(&bytes).expect("parse invites");
        let raw_json = String::from_utf8_lossy(&bytes);
        assert!(!mod_invites.iter().any(|i| i.id == admin_invite.id));
        assert!(!mod_invites.iter().any(|i| i.id == higher_invite.id));
        assert!(!raw_json.contains(&admin_invite.code));
        assert!(!raw_json.contains(&higher_invite.code));
        assert!(mod_invites.iter().any(|i| i.id == member_invite.id));
        assert!(mod_invites.iter().any(|i| i.id == default_invite.id));

        // Moderator cannot revoke Admin or higher-privilege invites
        for protected_id in [admin_invite.id, higher_invite.id] {
            let (status, _) = json_request::<()>(
                &app,
                Method::DELETE,
                &format!("/api/v1/admin/invites/{protected_id}"),
                Some(&mod_token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // Moderator can revoke default (role_id = NULL) invite
        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/admin/invites/{}", default_invite.id),
            Some(&mod_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Admin still sees Admin and higher-privilege invites unrevoked
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/admin/invites",
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let admin_invites: Vec<InviteDto> =
            serde_json::from_slice(&bytes).expect("parse admin invites");
        assert!(admin_invites
            .iter()
            .any(|i| i.id == admin_invite.id && i.revoked_at.is_none()));
        assert!(admin_invites
            .iter()
            .any(|i| i.id == higher_invite.id && i.revoked_at.is_none()));
    })
    .await;

    db.cleanup().await;
    result.expect("moderator_cannot_list_or_revoke_admin_or_higher_privilege_invites failed");
}

#[tokio::test]
async fn non_admin_manage_roles_holder_cannot_modify_delete_or_strip_higher_privilege_roles() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _, _) = setup_app(&pool).await;
        let admin_login = login_user(&app, "admin_root", "admin-password-123", "AdminPC").await;
        let admin_token = admin_login.tokens.expect("admin tokens").access_token;
        let admin_role_id = role_id_by_name(&pool, "Admin").await;

        let create_role_as_admin = |name: &'static str, perms: Permission| {
            let app = app.clone();
            let token = admin_token.clone();
            async move {
                let (status, bytes) = json_request(
                    &app,
                    Method::POST,
                    "/api/v1/admin/roles",
                    Some(&token),
                    Some(&CreateRoleRequest {
                        name: name.to_string(),
                        color: None,
                        position: Some(20),
                        permissions: perms,
                    }),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED);
                serde_json::from_slice::<RoleDto>(&bytes).expect("parse role")
            }
        };

        let role_helper =
            create_role_as_admin("RoleHelper", Permission::VIEW_CHANNEL | Permission::MANAGE_ROLES)
                .await;
        let security_lead =
            create_role_as_admin("SecurityLead", Permission::VIEW_CHANNEL | Permission::BAN_MEMBERS)
                .await;
        let helper = create_role_as_admin("Helper", Permission::VIEW_CHANNEL).await;

        let delegated = register_with_role(&app, &pool, "delegated_mgr", "RoleHelper", None).await;
        let delegated_token = delegated.tokens.expect("delegated tokens").access_token;
        let victim = register_with_role(&app, &pool, "sec_victim", "SecurityLead", None).await;
        let victim_id = victim.user.id;
        let plain_user = register_with_role(&app, &pool, "plain_helper", "Helper", None).await;
        let plain_user_id = plain_user.user.id;

        // Cannot edit Admin metadata (color/position) even when permissions is omitted
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/admin/roles/{admin_role_id}"),
            Some(&delegated_token),
            Some(&UpdateRoleRequest {
                color: Some(Some("#ff0000".to_string())),
                position: Some(1),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Cannot alter or strip higher-privilege custom role
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/admin/roles/{}", security_lead.id),
            Some(&delegated_token),
            Some(&UpdateRoleRequest {
                color: Some(Some("#00ff00".to_string())),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/admin/roles/{}", security_lead.id),
            Some(&delegated_token),
            Some(&UpdateRoleRequest {
                permissions: Some(Permission::VIEW_CHANNEL),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Cannot delete Admin or higher-privilege custom role
        for protected_role_id in [admin_role_id, security_lead.id] {
            let (status, _) = json_request::<()>(
                &app,
                Method::DELETE,
                &format!("/api/v1/admin/roles/{protected_role_id}"),
                Some(&delegated_token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // Cannot strip a higher-privilege existing role from a user
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/users/{victim_id}/roles"),
            Some(&delegated_token),
            Some(&UpdateUserRolesRequest {
                role_ids: vec![helper.id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Cannot rename a lower-privilege role to "Admin"
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/admin/roles/{}", helper.id),
            Some(&delegated_token),
            Some(&UpdateRoleRequest {
                name: Some("Admin".to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Can still update, assign, and delete roles within own permissions
        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/admin/roles/{}", helper.id),
            Some(&delegated_token),
            Some(&UpdateRoleRequest {
                color: Some(Some("#334155".to_string())),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = json_request(
            &app,
            Method::PATCH,
            &format!("/api/v1/users/{plain_user_id}/roles"),
            Some(&delegated_token),
            Some(&UpdateUserRolesRequest {
                role_ids: vec![helper.id, role_helper.id],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/admin/roles/{}", helper.id),
            Some(&delegated_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    })
    .await;

    db.cleanup().await;
    result.expect("non_admin_manage_roles_holder_cannot_modify_delete_or_strip_higher_privilege_roles failed");
}
