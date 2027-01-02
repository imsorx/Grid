mod common;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::TestDb;
use grid_proto::{
    AccountState, AuthTokens, DeviceInfoInput, LoginRequest, LoginResponse, LogoutRequest,
    RefreshRequest, RegisterRequest, RegisterResponse, SessionDto, StatusMode, TotpDisableRequest,
    TotpEnableRequest, TotpEnableResponse, TotpSetupResponse, TotpVerifyRequest, UpdateMeRequest,
    UserProfile,
};
use grid_server::admin::create_invite;
use grid_server::{bootstrap_workspace, build_router, AppState, BootstrapAdmin, Config};
use serde::Serialize;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::path::PathBuf;
use time::{Duration, OffsetDateTime};
use totp_rs::{Algorithm, Secret, TOTP};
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
            "test-jwt-secret-for-auth-suite".to_string(),
        ),
        ("GRID_MASTER_KEY".to_string(), "3c".repeat(32)),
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
        "Auth Lab",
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

fn totp_code(secret_base32: &str) -> String {
    let secret = Secret::Encoded(secret_base32.to_string())
        .to_bytes()
        .expect("decode base32 secret");
    let totp = TOTP::new(
        Algorithm::SHA1,
        6,
        1,
        30,
        secret,
        Some("Grid".to_string()),
        "user".to_string(),
    )
    .expect("construct TOTP");
    totp.generate_current().expect("generate current TOTP code")
}

#[tokio::test]
async fn register_respects_invite_only_admin_approval_and_open_modes() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, admin_id, general_id) = setup_app(&pool).await;

        // invite_only (default): missing invite -> 403
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(&RegisterRequest {
                username: "alice_noinv".to_string(),
                password: "strong-password-123".to_string(),
                display_name: Some("Alice".to_string()),
                email: None,
                invite_code: None,
                device: device("Laptop", "linux"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Create single-use Moderator invite
        let mod_invite = create_invite(&pool, Some("Moderator"), Some(1), Some(24))
            .await
            .expect("create moderator invite");

        // Valid invite registers active user, increments uses, assigns Moderator role, joins #general
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(&RegisterRequest {
                username: "bob_mod".to_string(),
                password: "strong-password-123".to_string(),
                display_name: Some("Bob Mod".to_string()),
                email: Some("bob@example.lan".to_string()),
                invite_code: Some(mod_invite.clone()),
                device: device("Workstation", "linux"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let reg: RegisterResponse = serde_json::from_slice(&bytes).expect("parse register response");
        assert_eq!(reg.account_state, AccountState::Active);
        assert!(reg.tokens.is_some());
        let bob_id = reg.user.id.as_uuid();

        let uses: i32 = sqlx::query_scalar("SELECT uses FROM invites WHERE code = $1")
            .bind(&mod_invite)
            .fetch_one(&pool)
            .await
            .expect("fetch invite uses");
        assert_eq!(uses, 1);

        let role_names: Vec<String> = sqlx::query_scalar(
            "SELECT r.name FROM roles r \
             JOIN role_assignments ra ON ra.role_id = r.id \
             WHERE ra.user_id = $1",
        )
        .bind(bob_id)
        .fetch_all(&pool)
        .await
        .expect("fetch bob roles");
        assert_eq!(role_names, vec!["Moderator"]);

        let in_general: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM channel_members WHERE channel_id = $1 AND user_id = $2)",
        )
        .bind(general_id)
        .bind(bob_id)
        .fetch_one(&pool)
        .await
        .expect("check general membership");
        assert!(in_general, "registered user must auto-join #general");

        // Reusing maxed invite -> 403
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(&RegisterRequest {
                username: "charlie_max".to_string(),
                password: "strong-password-123".to_string(),
                display_name: None,
                email: None,
                invite_code: Some(mod_invite),
                device: device("Phone", "android"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Expired invite -> 403
        let expired_code = "expired-invite-code-001";
        sqlx::query(
            "INSERT INTO invites (id, code, created_by, max_uses, expires_at) \
             VALUES ($1, $2, $3, 5, $4)",
        )
        .bind(Uuid::now_v7())
        .bind(expired_code)
        .bind(admin_id)
        .bind(OffsetDateTime::now_utc() - Duration::minutes(5))
        .execute(&pool)
        .await
        .expect("insert expired invite");

        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(&RegisterRequest {
                username: "dave_exp".to_string(),
                password: "strong-password-123".to_string(),
                display_name: None,
                email: None,
                invite_code: Some(expired_code.to_string()),
                device: device("Phone", "ios"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Switch to admin_approval: creates pending user with no tokens, cannot log in
        sqlx::query("UPDATE workspace_settings SET registration_mode = 'admin_approval' WHERE id = 1")
            .execute(&pool)
            .await
            .expect("switch to admin_approval");

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(&RegisterRequest {
                username: "eve_pending".to_string(),
                password: "strong-password-123".to_string(),
                display_name: None,
                email: None,
                invite_code: None,
                device: device("Browser", "web"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let pending_reg: RegisterResponse = serde_json::from_slice(&bytes).expect("parse pending");
        assert_eq!(pending_reg.account_state, AccountState::Pending);
        assert!(pending_reg.tokens.is_none());

        let (login_status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "eve_pending".to_string(),
                password: "strong-password-123".to_string(),
                device: device("Browser", "web"),
            }),
        )
        .await;
        assert_eq!(login_status, StatusCode::FORBIDDEN);

        // Switch to open: registers active user with default Member role and joins #general
        sqlx::query("UPDATE workspace_settings SET registration_mode = 'open' WHERE id = 1")
            .execute(&pool)
            .await
            .expect("switch to open");

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(&RegisterRequest {
                username: "frank_open".to_string(),
                password: "strong-password-123".to_string(),
                display_name: Some("Frank".to_string()),
                email: None,
                invite_code: None,
                device: device("Desktop", "macos"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let open_reg: RegisterResponse = serde_json::from_slice(&bytes).expect("parse open");
        assert_eq!(open_reg.account_state, AccountState::Active);
        assert!(open_reg.tokens.is_some());

        let frank_roles: Vec<String> = sqlx::query_scalar(
            "SELECT r.name FROM roles r \
             JOIN role_assignments ra ON ra.role_id = r.id \
             WHERE ra.user_id = $1",
        )
        .bind(open_reg.user.id.as_uuid())
        .fetch_all(&pool)
        .await
        .expect("fetch frank roles");
        assert_eq!(frank_roles, vec!["Member"]);
    })
    .await;

    db.cleanup().await;
    result.expect("register_respects_invite_only_admin_approval_and_open_modes failed");
}

#[tokio::test]
async fn login_refresh_rotation_and_reuse_detection_revokes_family() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, admin_id, _) = setup_app(&pool).await;

        // Unknown username returns the exact same 401 message as wrong password
        let (unknown_status, unknown_bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "does_not_exist".to_string(),
                password: "wrong-password-123".to_string(),
                device: device("Main PC", "linux"),
            }),
        )
        .await;
        let (wrong_status, wrong_bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "admin_root".to_string(),
                password: "wrong-password-123".to_string(),
                device: device("Main PC", "linux"),
            }),
        )
        .await;
        assert_eq!(unknown_status, StatusCode::UNAUTHORIZED);
        assert_eq!(wrong_status, StatusCode::UNAUTHORIZED);
        assert_eq!(unknown_bytes, wrong_bytes);

        // Case-insensitive username login (exercises ::citext cast)
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "ADMIN_ROOT".to_string(),
                password: "admin-password-123".to_string(),
                device: device("Main PC", "linux"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let login: LoginResponse = serde_json::from_slice(&bytes).expect("parse login");
        assert!(!login.totp_required);
        let tokens1 = login.tokens.expect("login tokens");
        let refresh1 = tokens1.refresh_token.clone();

        // /me works with access token and PATCH /me updates fields
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me",
            Some(&tokens1.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let me: UserProfile = serde_json::from_slice(&bytes).expect("parse me");
        assert_eq!(me.id.as_uuid(), admin_id);
        assert_eq!(me.username, "admin_root");

        let (status, bytes) = json_request(
            &app,
            Method::PATCH,
            "/api/v1/me",
            Some(&tokens1.access_token),
            Some(&UpdateMeRequest {
                display_name: Some("Updated Admin".to_string()),
                status_mode: Some(StatusMode::Dnd),
                custom_status: Some(Some("In the lab".to_string())),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let updated_me: UserProfile = serde_json::from_slice(&bytes).expect("parse updated me");
        assert_eq!(updated_me.display_name, "Updated Admin");
        assert_eq!(updated_me.status_mode, StatusMode::Dnd);
        assert_eq!(updated_me.custom_status.as_deref(), Some("In the lab"));

        // Rotate refresh1 -> refresh2
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/refresh",
            None,
            Some(&RefreshRequest {
                refresh_token: refresh1.clone(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tokens2: AuthTokens = serde_json::from_slice(&bytes).expect("parse refresh2 tokens");
        assert_ne!(tokens2.refresh_token, refresh1);
        assert_ne!(tokens2.session_id, tokens1.session_id);

        // Old access token from revoked session1 is rejected by AuthUser
        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me",
            Some(&tokens1.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Refresh2's access token works before replay
        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me",
            Some(&tokens2.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Replay refresh1 -> 401 AND entire family revoked AND session_revoked event logged
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/refresh",
            None,
            Some(&RefreshRequest {
                refresh_token: refresh1,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let family_id: Uuid = sqlx::query_scalar("SELECT token_family_id FROM sessions WHERE id = $1")
            .bind(tokens1.session_id.as_uuid())
            .fetch_one(&pool)
            .await
            .expect("fetch token_family_id");

        let unrevoked_in_family: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sessions WHERE token_family_id = $1 AND revoked_at IS NULL",
        )
        .bind(family_id)
        .fetch_one(&pool)
        .await
        .expect("count unrevoked in family");
        assert_eq!(
            unrevoked_in_family, 0,
            "reuse detection must commit revocation of the entire session family"
        );

        let event_row = sqlx::query(
            "SELECT scope, scope_id, event_type, payload \
             FROM event_log \
             WHERE event_type = 'session_revoked' \
             ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .expect("session_revoked must be appended to event_log");
        assert_eq!(event_row.get::<String, _>("scope"), "user");
        assert_eq!(event_row.get::<Option<Uuid>, _>("scope_id"), Some(admin_id));
        let payload: serde_json::Value = event_row.get("payload");
        assert_eq!(
            payload["session_id"].as_str(),
            Some(tokens2.session_id.to_string().as_str())
        );

        // Using refresh2 or access2 now fails
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/refresh",
            None,
            Some(&RefreshRequest {
                refresh_token: tokens2.refresh_token,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me",
            Some(&tokens2.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    })
    .await;

    db.cleanup().await;
    result.expect("login_refresh_rotation_and_reuse_detection_revokes_family failed");
}

#[tokio::test]
async fn banned_or_deactivated_user_cannot_login_or_refresh() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _, _) = setup_app(&pool).await;
        sqlx::query("UPDATE workspace_settings SET registration_mode = 'open' WHERE id = 1")
            .execute(&pool)
            .await
            .expect("open registration");

        for (username, target_state) in [("banned_u", "banned"), ("deact_u", "deactivated")] {
            let (status, bytes) = json_request(
                &app,
                Method::POST,
                "/api/v1/auth/register",
                None,
                Some(&RegisterRequest {
                    username: username.to_string(),
                    password: "strong-password-123".to_string(),
                    display_name: None,
                    email: None,
                    invite_code: None,
                    device: device("PC", "linux"),
                }),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            let reg: RegisterResponse = serde_json::from_slice(&bytes).expect("parse register");
            let tokens = reg.tokens.expect("active tokens");
            let old_refresh_token = tokens.refresh_token.clone();

            // Rotate once so `old_refresh_token` is revoked before banning/deactivating.
            let (status, rotated_bytes) = json_request(
                &app,
                Method::POST,
                "/api/v1/auth/refresh",
                None,
                Some(&RefreshRequest {
                    refresh_token: tokens.refresh_token,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let rotated: AuthTokens = serde_json::from_slice(&rotated_bytes).expect("parse rotated");

            sqlx::query(&format!(
                "UPDATE users SET account_state = '{target_state}' WHERE id = $1"
            ))
            .bind(reg.user.id.as_uuid())
            .execute(&pool)
            .await
            .expect("update account_state");

            // Access token rejected
            let (status, _) = json_request::<()>(
                &app,
                Method::GET,
                "/api/v1/me",
                Some(&rotated.access_token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);

            // Login rejected
            let (status, _) = json_request(
                &app,
                Method::POST,
                "/api/v1/auth/login",
                None,
                Some(&LoginRequest {
                    username: username.to_string(),
                    password: "strong-password-123".to_string(),
                    device: device("PC", "linux"),
                }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);

            // Active refresh rejected
            let (status, _) = json_request(
                &app,
                Method::POST,
                "/api/v1/auth/refresh",
                None,
                Some(&RefreshRequest {
                    refresh_token: rotated.refresh_token,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);

            // Revoked refresh token must return 403 without logging false reuse detection.
            let (status, _) = json_request(
                &app,
                Method::POST,
                "/api/v1/auth/refresh",
                None,
                Some(&RefreshRequest {
                    refresh_token: old_refresh_token,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);

            let reuse_audits: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM audit_logs \
                 WHERE actor_id = $1 AND action = 'auth.refresh_reuse_detected'",
            )
            .bind(reg.user.id.as_uuid())
            .fetch_one(&pool)
            .await
            .expect("count reuse audits");
            assert_eq!(reuse_audits, 0);
        }
    })
    .await;

    db.cleanup().await;
    result.expect("banned_or_deactivated_user_cannot_login_or_refresh failed");
}

#[tokio::test]
async fn totp_setup_enable_challenge_recovery_code_and_disable() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _, _) = setup_app(&pool).await;

        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "admin_root".to_string(),
                password: "admin-password-123".to_string(),
                device: device("Laptop", "linux"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let initial_login: LoginResponse = serde_json::from_slice(&bytes).expect("parse login");
        let access = initial_login.tokens.expect("tokens").access_token;

        // Setup TOTP
        let (status, bytes) = json_request::<()>(
            &app,
            Method::POST,
            "/api/v1/me/totp/setup",
            Some(&access),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let setup: TotpSetupResponse = serde_json::from_slice(&bytes).expect("parse totp setup");
        assert!(setup.otpauth_uri.starts_with("otpauth://totp/"));
        assert!(!setup.secret_base32.is_empty());

        // Secret stored encrypted in DB (not plaintext base32 or raw secret)
        let stored_enc: Vec<u8> =
            sqlx::query_scalar("SELECT totp_secret_enc FROM users WHERE username = 'admin_root'::citext")
                .fetch_one(&pool)
                .await
                .expect("fetch totp_secret_enc");
        let raw_secret = Secret::Encoded(setup.secret_base32.clone())
            .to_bytes()
            .expect("decode secret");
        assert_ne!(stored_enc, raw_secret);
        assert!(stored_enc.len() >= 12 + raw_secret.len() + 16);

        // Enable TOTP with wrong code -> 401
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/me/totp/enable",
            Some(&access),
            Some(&TotpEnableRequest {
                code: "000000".to_string(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Enable TOTP with valid code -> recovery codes returned
        let code = totp_code(&setup.secret_base32);
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/me/totp/enable",
            Some(&access),
            Some(&TotpEnableRequest { code }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let enabled: TotpEnableResponse = serde_json::from_slice(&bytes).expect("parse enable");
        assert!(enabled.recovery_codes.len() >= 8);
        let recovery_code = enabled.recovery_codes[0].clone();

        // Login now returns totp_challenge instead of tokens
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "admin_root".to_string(),
                password: "admin-password-123".to_string(),
                device: device("Phone", "ios"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let challenge_res: LoginResponse = serde_json::from_slice(&bytes).expect("parse challenge");
        assert!(challenge_res.totp_required);
        assert!(challenge_res.tokens.is_none());
        let challenge_token = challenge_res.totp_challenge.expect("totp challenge token");

        // totp_pending token MUST NOT be accepted as an access token by AuthUser
        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me",
            Some(&challenge_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Verify with valid TOTP code issues session
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/totp/verify",
            None,
            Some(&TotpVerifyRequest {
                challenge_token: challenge_token.clone(),
                code: totp_code(&setup.secret_base32),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let verified: LoginResponse = serde_json::from_slice(&bytes).expect("parse totp verify");
        assert!(!verified.totp_required);
        assert!(verified.tokens.is_some());

        // Replaying the consumed totp_pending challenge MUST fail with 401
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/totp/verify",
            None,
            Some(&TotpVerifyRequest {
                challenge_token,
                code: totp_code(&setup.secret_base32),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Fresh login challenge for recovery code verification
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "admin_root".to_string(),
                password: "admin-password-123".to_string(),
                device: device("Phone", "ios"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let challenge_token_2 = serde_json::from_slice::<LoginResponse>(&bytes)
            .expect("parse challenge 2")
            .totp_challenge
            .expect("totp challenge token 2");

        // Verify with single-use recovery code works once
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/totp/verify",
            None,
            Some(&TotpVerifyRequest {
                challenge_token: challenge_token_2.clone(),
                code: recovery_code.clone(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let rec_login: LoginResponse = serde_json::from_slice(&bytes).expect("parse recovery login");
        assert!(rec_login.tokens.is_some());

        // Replaying the consumed recovery challenge fails with 401
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/totp/verify",
            None,
            Some(&TotpVerifyRequest {
                challenge_token: challenge_token_2,
                code: totp_code(&setup.secret_base32),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Fresh login challenge: reusing the same recovery code fails with 401
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "admin_root".to_string(),
                password: "admin-password-123".to_string(),
                device: device("Phone", "ios"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let challenge_token_3 = serde_json::from_slice::<LoginResponse>(&bytes)
            .expect("parse challenge 3")
            .totp_challenge
            .expect("totp challenge token 3");

        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/totp/verify",
            None,
            Some(&TotpVerifyRequest {
                challenge_token: challenge_token_3,
                code: recovery_code,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Disable TOTP with valid password and TOTP code
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/me/totp/disable",
            Some(&access),
            Some(&TotpDisableRequest {
                password: "admin-password-123".to_string(),
                code: totp_code(&setup.secret_base32),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Login now succeeds directly without challenge
        let (status, bytes) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "admin_root".to_string(),
                password: "admin-password-123".to_string(),
                device: device("Tablet", "android"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let after_disable: LoginResponse = serde_json::from_slice(&bytes).expect("parse after disable");
        assert!(!after_disable.totp_required);
        assert!(after_disable.tokens.is_some());

        let remaining_codes: i64 =
            sqlx::query_scalar("SELECT count(*) FROM user_recovery_codes")
                .fetch_one(&pool)
                .await
                .expect("count recovery codes");
        assert_eq!(remaining_codes, 0);
    })
    .await;

    db.cleanup().await;
    result.expect("totp_setup_enable_challenge_recovery_code_and_disable failed");
}

#[tokio::test]
async fn me_sessions_lists_and_revokes_specific_device() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let (app, _, _) = setup_app(&pool).await;

        let (_, bytes1) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "admin_root".to_string(),
                password: "admin-password-123".to_string(),
                device: device("Desktop", "linux"),
            }),
        )
        .await;
        let tokens1 = serde_json::from_slice::<LoginResponse>(&bytes1)
            .expect("login 1")
            .tokens
            .expect("tokens 1");

        let (_, bytes2) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(&LoginRequest {
                username: "admin_root".to_string(),
                password: "admin-password-123".to_string(),
                device: device("Phone", "ios"),
            }),
        )
        .await;
        let tokens2 = serde_json::from_slice::<LoginResponse>(&bytes2)
            .expect("login 2")
            .tokens
            .expect("tokens 2");

        // List sessions from device 1
        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me/sessions",
            Some(&tokens1.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sessions: Vec<SessionDto> = serde_json::from_slice(&bytes).expect("parse sessions");
        assert_eq!(sessions.len(), 2);

        let desktop = sessions
            .iter()
            .find(|s| s.id == tokens1.session_id)
            .expect("desktop session listed");
        assert!(desktop.is_current);
        assert_eq!(desktop.device_name, "Desktop");

        let phone = sessions
            .iter()
            .find(|s| s.id == tokens2.session_id)
            .expect("phone session listed");
        assert!(!phone.is_current);
        assert_eq!(phone.device_name, "Phone");

        // Revoke phone session from desktop
        let (status, _) = json_request::<()>(
            &app,
            Method::DELETE,
            &format!("/api/v1/me/sessions/{}", tokens2.session_id),
            Some(&tokens1.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Phone access token is now rejected, desktop still works
        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me",
            Some(&tokens2.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, bytes) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me/sessions",
            Some(&tokens1.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let remaining: Vec<SessionDto> = serde_json::from_slice(&bytes).expect("parse remaining");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, tokens1.session_id);

        // Logout desktop session
        let (status, _) = json_request(
            &app,
            Method::POST,
            "/api/v1/auth/logout",
            Some(&tokens1.access_token),
            Some(&LogoutRequest {
                refresh_token: Some(tokens1.refresh_token),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = json_request::<()>(
            &app,
            Method::GET,
            "/api/v1/me",
            Some(&tokens1.access_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    })
    .await;

    db.cleanup().await;
    result.expect("me_sessions_lists_and_revokes_specific_device failed");
}
