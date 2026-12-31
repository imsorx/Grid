mod common;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use common::TestDb;
use grid_proto::{Permission, RegistrationMode, ServerInfoResponse, WS_PROTOCOL_VERSION};
use grid_server::admin::{create_invite, reset_password, revoke_sessions, MAX_INVITE_HOURS};
use grid_server::auth::crypto::verify_password;
use grid_server::{
    bootstrap_workspace, build_router, AppState, BootstrapAdmin, BootstrapError, Config,
    ServerError,
};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use time::{Duration, OffsetDateTime};
use tokio::sync::Barrier;
use tower::ServiceExt;
use uuid::Uuid;

const EXPECTED_TABLES: &[&str] = &[
    "workspace_settings",
    "users",
    "user_recovery_codes",
    "devices",
    "device_keys",
    "sessions",
    "roles",
    "role_assignments",
    "invites",
    "channel_categories",
    "channels",
    "channel_members",
    "channel_role_overrides",
    "channel_member_overrides",
    "messages",
    "message_edits",
    "reactions",
    "mentions",
    "read_states",
    "thread_read_states",
    "attachments",
    "upload_sessions",
    "upload_session_chunks",
    "call_rooms",
    "call_participants",
    "moderation_actions",
    "audit_logs",
    "event_log",
];

const EXPECTED_ENUMS: &[&str] = &[
    "encryption_mode",
    "registration_mode",
    "account_state",
    "status_mode",
    "channel_kind",
    "notify_level",
    "moderation_action_kind",
    "call_kind",
    "call_status",
];

#[tokio::test]
async fn migration_smoke() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        verify_schema_and_behavior(&pool).await;
    })
    .await;

    db.cleanup().await;
    result.expect("migration smoke assertions failed");

    verify_config_reads_password_file();
}

async fn verify_schema_and_behavior(pool: &PgPool) {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public'",
    )
    .fetch_all(pool)
    .await
    .expect("query tables");

    for expected in EXPECTED_TABLES {
        assert!(
            tables.iter().any(|t| t == expected),
            "missing table: {expected}"
        );
    }

    let enums: Vec<String> = sqlx::query_scalar(
        "SELECT t.typname FROM pg_type t \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE n.nspname = 'public' AND t.typtype = 'e'",
    )
    .fetch_all(pool)
    .await
    .expect("query enums");

    for expected in EXPECTED_ENUMS {
        assert!(
            enums.iter().any(|e| e == expected),
            "missing enum: {expected}"
        );
    }

    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname = 'public'",
    )
    .fetch_all(pool)
    .await
    .expect("query indexes");

    let has_index = |needle: &str| indexes.iter().any(|def| def.contains(needle));
    assert!(
        has_index("UNIQUE") && has_index("(channel_id, author_id, client_nonce)"),
        "missing unique partial index on messages client_nonce"
    );
    assert!(
        has_index("USING gin (search_tsv)"),
        "missing GIN index on messages search_tsv"
    );
    assert!(
        has_index("(channel_id, id DESC)"),
        "missing btree index on messages (channel_id, id DESC)"
    );
    assert!(
        has_index("(thread_root_id, id)"),
        "missing btree index on messages (thread_root_id, id ASC)"
    );
    assert!(
        has_index("ON public.event_log USING btree (seq)"),
        "missing btree index on event_log (seq)"
    );
    assert!(
        has_index("ON public.sessions USING btree (refresh_token_hash)"),
        "missing btree index on sessions (refresh_token_hash)"
    );
    assert!(
        has_index("UNIQUE") && has_index("ON public.channels USING btree (dm_pair_key)"),
        "missing unique partial index on channels (dm_pair_key)"
    );
    assert!(
        has_index("idx_event_log_channel_id"),
        "missing partial index idx_event_log_channel_id on event_log (channel_id)"
    );
    assert!(
        has_index("idx_roles_single_default"),
        "missing unique partial index idx_roles_single_default on roles (is_default)"
    );

    sqlx::query("INSERT INTO workspace_settings (name) VALUES ('Lab Grid')")
        .execute(pool)
        .await
        .expect("insert workspace_settings");

    let user_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash) \
         VALUES ($1, 'Alice', 'Alice Admin', 'argon2-placeholder')",
    )
    .bind(user_id)
    .execute(pool)
    .await
    .expect("insert user");

    let channel_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, kind, slug, name, created_by) \
         VALUES ($1, 'public_text', 'general', 'general', $2)",
    )
    .bind(channel_id)
    .bind(user_id)
    .execute(pool)
    .await
    .expect("insert channel");

    let plain_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO messages (id, channel_id, author_id, encryption, body, client_nonce) \
         VALUES ($1, $2, $3, 'none', 'Calibrate the oscilloscope probe', 'nonce-1')",
    )
    .bind(plain_id)
    .bind(channel_id)
    .bind(user_id)
    .execute(pool)
    .await
    .expect("insert plaintext message");

    let enc_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO messages (id, channel_id, author_id, encryption, body, ciphertext, encryption_meta) \
         VALUES ($1, $2, $3, 'e2ee_v1', NULL, $4, $5)",
    )
    .bind(enc_id)
    .bind(channel_id)
    .bind(user_id)
    .bind(vec![1_u8, 2, 3, 4])
    .bind(serde_json::json!({ "alg": "xchacha20poly1305" }))
    .execute(pool)
    .await
    .expect("insert encrypted message");

    let e2ee_body_err = sqlx::query(
        "INSERT INTO messages (id, channel_id, author_id, encryption, body, ciphertext) \
         VALUES ($1, $2, $3, 'e2ee_v1', 'must-fail', $4)",
    )
    .bind(Uuid::now_v7())
    .bind(channel_id)
    .bind(user_id)
    .bind(vec![1_u8])
    .execute(pool)
    .await
    .expect_err("e2ee_v1 message with non-null body must fail");
    assert_eq!(
        e2ee_body_err.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );

    let plain_row = sqlx::query(
        "SELECT search_tsv IS NOT NULL AS has_tsv, \
                search_tsv @@ to_tsquery('simple', 'oscilloscope') AS matched \
         FROM messages WHERE id = $1",
    )
    .bind(plain_id)
    .fetch_one(pool)
    .await
    .expect("query plaintext search_tsv");
    assert!(plain_row.get::<bool, _>("has_tsv"));
    assert!(plain_row.get::<bool, _>("matched"));

    let enc_has_tsv: bool = sqlx::query_scalar(
        "SELECT search_tsv IS NOT NULL FROM messages WHERE id = $1",
    )
    .bind(enc_id)
    .fetch_one(pool)
    .await
    .expect("query encrypted search_tsv");
    assert!(!enc_has_tsv, "encrypted message must have NULL search_tsv");

    let dup_err = sqlx::query(
        "INSERT INTO messages (id, channel_id, author_id, encryption, body, client_nonce) \
         VALUES ($1, $2, $3, 'none', 'duplicate nonce', 'nonce-1')",
    )
    .bind(Uuid::now_v7())
    .bind(channel_id)
    .bind(user_id)
    .execute(pool)
    .await
    .expect_err("duplicate client_nonce must fail");
    assert_eq!(dup_err.as_database_error().unwrap().code().as_deref(), Some("23505"));

    for _ in 0..2 {
        sqlx::query(
            "INSERT INTO messages (id, channel_id, author_id, encryption, body, client_nonce) \
             VALUES ($1, $2, $3, 'none', 'null nonce ok', NULL)",
        )
        .bind(Uuid::now_v7())
        .bind(channel_id)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("multiple NULL client_nonce rows must succeed");
    }

    let edit_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO message_edits (id, message_id, previous_body, edited_by) \
         VALUES ($1, $2, 'old body', $3)",
    )
    .bind(edit_id)
    .bind(plain_id)
    .bind(user_id)
    .execute(pool)
    .await
    .expect("insert message_edits");

    let mention_err = sqlx::query(
        "INSERT INTO mentions (id, message_id, kind, target_id) \
         VALUES ($1, $2, 'user', NULL)",
    )
    .bind(Uuid::now_v7())
    .bind(plain_id)
    .execute(pool)
    .await
    .expect_err("user mention without target_id must fail");
    assert_eq!(
        mention_err.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );

    sqlx::query(
        "INSERT INTO roles (id, name, position, permissions, is_default) \
         VALUES ($1, 'DefaultA', 1, 0, true)",
    )
    .bind(Uuid::now_v7())
    .execute(pool)
    .await
    .expect("insert first default role");

    let dup_default_role_err = sqlx::query(
        "INSERT INTO roles (id, name, position, permissions, is_default) \
         VALUES ($1, 'DefaultB', 1, 0, true)",
    )
    .bind(Uuid::now_v7())
    .execute(pool)
    .await
    .expect_err("second default role must fail");
    assert_eq!(
        dup_default_role_err
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("23505")
    );

    let upload_session_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO upload_sessions (id, uploader_id, channel_id, filename, expected_size, received_bytes, chunk_dir, expires_at) \
         VALUES ($1, $2, $3, 'test.bin', 100, 0, 'tmp/u1', now() + interval '1 hour')",
    )
    .bind(upload_session_id)
    .bind(user_id)
    .bind(channel_id)
    .execute(pool)
    .await
    .expect("insert upload_session");

    let chunk_size: i64 = sqlx::query_scalar(
        "SELECT chunk_size_bytes FROM upload_sessions WHERE id = $1",
    )
    .bind(upload_session_id)
    .fetch_one(pool)
    .await
    .expect("fetch chunk_size_bytes default");
    assert_eq!(chunk_size, 2_097_152);

    let over_recv_err = sqlx::query(
        "INSERT INTO upload_sessions (id, uploader_id, channel_id, filename, expected_size, received_bytes, chunk_dir, expires_at) \
         VALUES ($1, $2, $3, 'bad.bin', 10, 11, 'tmp/u2', now() + interval '1 hour')",
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(channel_id)
    .execute(pool)
    .await
    .expect_err("received_bytes > expected_size must fail");
    assert_eq!(
        over_recv_err.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );

    sqlx::query(
        "INSERT INTO upload_session_chunks (session_id, chunk_index, size_bytes, sha256) \
         VALUES ($1, 0, 100, $2)",
    )
    .bind(upload_session_id)
    .bind("ab".repeat(32))
    .execute(pool)
    .await
    .expect("insert upload_session_chunk");

    let neg_chunk_err = sqlx::query(
        "INSERT INTO upload_session_chunks (session_id, chunk_index, size_bytes, sha256) \
         VALUES ($1, -1, 100, $2)",
    )
    .bind(upload_session_id)
    .bind("cd".repeat(32))
    .execute(pool)
    .await
    .expect_err("negative chunk_index must fail");
    assert_eq!(
        neg_chunk_err.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
}

fn verify_config_reads_password_file() {
    let dir = std::env::temp_dir().join(format!("grid_cfg_test_{}", Uuid::now_v7().simple()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let pw_file = dir.join("admin_pw");
    std::fs::write(&pw_file, "super-secret-pass\r\n").expect("write pw file");

    let vars = [
        ("GRID_DATABASE_URL", "postgres://grid:pass@127.0.0.1:5432/grid".to_string()),
        ("GRID_JWT_SECRET", "jwt-secret-value".to_string()),
        ("GRID_MASTER_KEY", "00".repeat(32)),
        ("GRID_ADMIN_USERNAME", "admin".to_string()),
        ("GRID_ADMIN_PASSWORD_FILE", pw_file.to_string_lossy().into_owned()),
    ];
    for (k, v) in &vars {
        std::env::set_var(k, v);
    }

    let cfg = Config::from_env_and_file(None).expect("load config from env");
    assert_eq!(
        cfg.admin_bootstrap_password.as_deref(),
        Some("super-secret-pass")
    );
    assert_eq!(cfg.admin_bootstrap_username.as_deref(), Some("admin"));
    assert_eq!(cfg.master_key, [0_u8; 32]);
    assert_eq!(cfg.access_ttl_secs, 900);
    assert_eq!(cfg.refresh_ttl_days, 30);
    assert_eq!(cfg.event_log_retention_rows, 50_000);
    assert!(!cfg.e2ee_enabled);

    for (k, _) in &vars {
        std::env::remove_var(k);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn test_config(e2ee_enabled: bool) -> Config {
    let env = HashMap::from([
        (
            "GRID_DATABASE_URL".to_string(),
            "postgres://grid:unused@127.0.0.1:5432/grid".to_string(),
        ),
        ("GRID_JWT_SECRET".to_string(), "test-jwt-secret".to_string()),
        ("GRID_MASTER_KEY".to_string(), "aa".repeat(32)),
        (
            "GRID_E2EE_ENABLED".to_string(),
            if e2ee_enabled { "true" } else { "false" }.to_string(),
        ),
    ]);
    let mut cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned())
        .expect("build test config");
    cfg.data_dir = PathBuf::from("./test-data");
    cfg
}

fn sample_admin(username: &str, password: &str) -> BootstrapAdmin {
    BootstrapAdmin {
        username: username.to_string(),
        password: password.to_string(),
        display_name: Some("Lab Admin".to_string()),
    }
}

#[tokio::test]
async fn serve_refuses_empty_db_without_admin_credentials() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let err = bootstrap_workspace(&pool, "Lab Grid", None)
            .await
            .expect_err("empty db without admin credentials must fail");
        assert!(
            matches!(err, ServerError::Bootstrap(BootstrapError::NoAdminConfigured)),
            "expected NoAdminConfigured, got: {err:?}"
        );

        let admin_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM users u \
             JOIN role_assignments ra ON ra.user_id = u.id \
             JOIN roles r ON r.id = ra.role_id \
             WHERE r.name = 'Admin'",
        )
        .fetch_one(&pool)
        .await
        .expect("count admins");
        assert_eq!(admin_count, 0);

        let ws_count: i64 = sqlx::query_scalar("SELECT count(*) FROM workspace_settings")
            .fetch_one(&pool)
            .await
            .expect("count workspace_settings");
        assert_eq!(
            ws_count, 0,
            "failed bootstrap must roll back seeded workspace_settings"
        );
    })
    .await;

    db.cleanup().await;
    result.expect("serve_refuses_empty_db_without_admin_credentials failed");
}

#[tokio::test]
async fn bootstrap_creates_workspace_roles_general_and_admin_once() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let first = bootstrap_workspace(
            &pool,
            "Physics Lab",
            Some(sample_admin("admin_01", "correct-horse-battery")),
        )
        .await
        .expect("initial bootstrap succeeds");

        assert!(first.workspace_created);
        assert!(first.admin_created);

        let ws = sqlx::query(
            "SELECT id, name, registration_mode::text AS registration_mode \
             FROM workspace_settings",
        )
        .fetch_one(&pool)
        .await
        .expect("fetch workspace_settings");
        assert_eq!(ws.get::<i16, _>("id"), 1);
        assert_eq!(ws.get::<String, _>("name"), "Physics Lab");
        assert_eq!(ws.get::<String, _>("registration_mode"), "invite_only");

        let roles = sqlx::query(
            "SELECT name, permissions, is_default, is_system FROM roles ORDER BY position DESC",
        )
        .fetch_all(&pool)
        .await
        .expect("fetch roles");
        assert_eq!(roles.len(), 4);

        let expected_roles = [
            ("Admin", Permission::admin_defaults().bits() as i64, false, true),
            (
                "Moderator",
                Permission::moderator_defaults().bits() as i64,
                false,
                true,
            ),
            (
                "Member",
                Permission::member_defaults().bits() as i64,
                true,
                true,
            ),
            ("Guest", Permission::guest_defaults().bits() as i64, false, true),
        ];
        for (idx, (name, perms, is_default, is_system)) in expected_roles.into_iter().enumerate() {
            assert_eq!(roles[idx].get::<String, _>("name"), name);
            assert_eq!(roles[idx].get::<i64, _>("permissions"), perms);
            assert_eq!(roles[idx].get::<bool, _>("is_default"), is_default);
            assert_eq!(roles[idx].get::<bool, _>("is_system"), is_system);
        }

        let admin_row = sqlx::query(
            "SELECT id, username::text AS username, display_name, password_hash, \
                    account_state::text AS account_state \
             FROM users WHERE id = $1",
        )
        .bind(first.admin_user_id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("fetch admin user");
        assert_eq!(admin_row.get::<String, _>("username"), "admin_01");
        assert_eq!(admin_row.get::<String, _>("display_name"), "Lab Admin");
        assert_eq!(admin_row.get::<String, _>("account_state"), "active");

        let hash = admin_row.get::<String, _>("password_hash");
        assert!(hash.starts_with("$argon2id$"), "expected argon2id hash, got {hash}");
        assert!(verify_password("correct-horse-battery".to_string(), hash.clone())
            .await
            .expect("verify valid password"));
        assert!(!verify_password("wrong-password-123".to_string(), hash.clone())
            .await
            .expect("verify invalid password"));

        let general = sqlx::query(
            "SELECT c.id, c.kind::text AS kind, c.slug, c.name, cat.name AS category_name \
             FROM channels c \
             JOIN channel_categories cat ON cat.id = c.category_id \
             WHERE c.slug = 'general'",
        )
        .fetch_one(&pool)
        .await
        .expect("fetch #general channel");
        assert_eq!(general.get::<Uuid, _>("id"), first.general_channel_id.as_uuid());
        assert_eq!(general.get::<String, _>("kind"), "public_text");
        assert_eq!(general.get::<String, _>("name"), "general");
        assert_eq!(general.get::<String, _>("category_name"), "General");

        let is_member: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM channel_members WHERE channel_id = $1 AND user_id = $2)",
        )
        .bind(first.general_channel_id.as_uuid())
        .bind(first.admin_user_id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("check admin membership in #general");
        assert!(is_member, "initial admin must auto-join #general");

        let second = bootstrap_workspace(
            &pool,
            "Different Name Should Not Overwrite",
            Some(sample_admin("other_admin", "another-valid-password")),
        )
        .await
        .expect("second bootstrap is idempotent");
        assert!(!second.workspace_created);
        assert!(!second.admin_created);
        assert_eq!(second.admin_user_id, first.admin_user_id);
        assert_eq!(second.general_channel_id, first.general_channel_id);

        let third = bootstrap_workspace(&pool, "Ignored Name", None)
            .await
            .expect("serve without bootstrap creds succeeds once admin exists");
        assert!(!third.workspace_created);
        assert!(!third.admin_created);
        assert_eq!(third.admin_user_id, first.admin_user_id);

        let ws_name: String = sqlx::query_scalar("SELECT name FROM workspace_settings WHERE id = 1")
            .fetch_one(&pool)
            .await
            .expect("fetch workspace name");
        assert_eq!(ws_name, "Physics Lab");

        let stored_hash: String =
            sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
                .bind(first.admin_user_id.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("fetch stored password hash");
        assert_eq!(stored_hash, hash, "existing admin must not be modified");
    })
    .await;

    db.cleanup().await;
    result.expect("bootstrap_creates_workspace_roles_general_and_admin_once failed");
}

#[tokio::test]
async fn concurrent_bootstrap_is_idempotent() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::with_capacity(4);
        for i in 0..4 {
            let p = pool.clone();
            let b = barrier.clone();
            handles.push(tokio::spawn(async move {
                b.wait().await;
                bootstrap_workspace(
                    &p,
                    "Concurrent Lab",
                    Some(sample_admin(&format!("admin_{i}"), "concurrent-pass-123")),
                )
                .await
            }));
        }

        let mut outcomes = Vec::with_capacity(4);
        for h in handles {
            outcomes.push(h.await.expect("task join").expect("bootstrap succeeds"));
        }

        let created_admins = outcomes.iter().filter(|o| o.admin_created).count();
        let created_workspaces = outcomes.iter().filter(|o| o.workspace_created).count();
        assert_eq!(created_admins, 1, "exactly one caller should create admin");
        assert_eq!(
            created_workspaces, 1,
            "exactly one caller should create workspace"
        );

        let admin_id = outcomes[0].admin_user_id;
        let general_id = outcomes[0].general_channel_id;
        for o in &outcomes {
            assert_eq!(o.admin_user_id, admin_id);
            assert_eq!(o.general_channel_id, general_id);
        }

        let admin_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM users u \
             JOIN role_assignments ra ON ra.user_id = u.id \
             JOIN roles r ON r.id = ra.role_id \
             WHERE r.name = 'Admin'",
        )
        .fetch_one(&pool)
        .await
        .expect("count admins");
        let role_count: i64 = sqlx::query_scalar("SELECT count(*) FROM roles")
            .fetch_one(&pool)
            .await
            .expect("count roles");
        let general_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM channels WHERE slug = 'general'")
                .fetch_one(&pool)
                .await
                .expect("count #general");
        let category_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM channel_categories WHERE name = 'General'")
                .fetch_one(&pool)
                .await
                .expect("count General category");

        assert_eq!(admin_count, 1);
        assert_eq!(role_count, 4);
        assert_eq!(general_count, 1);
        assert_eq!(category_count, 1);
    })
    .await;

    db.cleanup().await;
    result.expect("concurrent_bootstrap_is_idempotent failed");
}

#[tokio::test]
async fn server_info_and_health_endpoints_return_200() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        bootstrap_workspace(
            &pool,
            "Chemistry Lab",
            Some(sample_admin("chem_admin", "strong-password-42")),
        )
        .await
        .expect("bootstrap succeeds");

        sqlx::query("UPDATE workspace_settings SET description = 'Spectroscopy team' WHERE id = 1")
            .execute(&pool)
            .await
            .expect("set workspace description");

        let app = build_router(AppState::new(pool.clone(), test_config(true)));

        let health_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("healthz request");
        assert_eq!(health_res.status(), StatusCode::OK);
        let health_bytes = to_bytes(health_res.into_body(), 4096).await.unwrap();
        let health_json: serde_json::Value = serde_json::from_slice(&health_bytes).unwrap();
        assert_eq!(health_json["status"], "ok");

        let ready_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("readyz request");
        assert_eq!(ready_res.status(), StatusCode::OK);

        let info_res = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/server/info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("server info request");
        assert_eq!(info_res.status(), StatusCode::OK);
        let info_bytes = to_bytes(info_res.into_body(), 16 * 1024).await.unwrap();
        let info: ServerInfoResponse = serde_json::from_slice(&info_bytes).unwrap();
        assert_eq!(info.workspace_name, "Chemistry Lab");
        assert_eq!(info.description.as_deref(), Some("Spectroscopy team"));
        assert_eq!(info.registration_mode, RegistrationMode::InviteOnly);
        assert_eq!(info.protocol_version, WS_PROTOCOL_VERSION);
        assert_eq!(info.max_upload_bytes, 26_214_400);
        assert!(info.capabilities.e2ee_v1);
        assert!(!info.capabilities.voice_calls);
        assert!(info.capabilities.uploads);

        pool.close().await;
        let closed_app = build_router(AppState::new(pool, test_config(false)));
        let unready_res = closed_app
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("readyz request on closed pool");
        assert_eq!(unready_res.status(), StatusCode::SERVICE_UNAVAILABLE);
    })
    .await;

    db.cleanup().await;
    result.expect("server_info_and_health_endpoints_return_200 failed");
}

#[tokio::test]
async fn bootstrap_rejects_invalid_admin_username_or_password() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let bad_user = bootstrap_workspace(
            &pool,
            "Lab Grid",
            Some(sample_admin("Bad User", "valid-password-123")),
        )
        .await
        .expect_err("invalid username must fail");
        assert!(matches!(bad_user, ServerError::Validation(_)));

        let bad_pass = bootstrap_workspace(
            &pool,
            "Lab Grid",
            Some(sample_admin("valid_user", "short")),
        )
        .await
        .expect_err("short password must fail");
        assert!(matches!(bad_pass, ServerError::Validation(_)));
    })
    .await;

    db.cleanup().await;
    result.expect("bootstrap_rejects_invalid_admin_username_or_password failed");
}

async fn insert_test_sessions(pool: &PgPool, user_id: Uuid) -> (Uuid, Uuid, Uuid) {
    let device_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO devices (id, user_id, name, platform) \
         VALUES ($1, $2, 'Workstation', 'linux')",
    )
    .bind(device_id)
    .bind(user_id)
    .execute(pool)
    .await
    .expect("insert device");

    let expires_at = OffsetDateTime::now_utc() + Duration::days(30);
    let active_1 = Uuid::now_v7();
    let active_2 = Uuid::now_v7();
    let already_revoked = Uuid::now_v7();

    for sid in [active_1, active_2] {
        sqlx::query(
            "INSERT INTO sessions (id, user_id, device_id, refresh_token_hash, token_family_id, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(sid)
        .bind(user_id)
        .bind(device_id)
        .bind(format!("hash_{sid}"))
        .bind(Uuid::now_v7())
        .bind(expires_at)
        .execute(pool)
        .await
        .expect("insert active session");
    }

    sqlx::query(
        "INSERT INTO sessions (id, user_id, device_id, refresh_token_hash, token_family_id, expires_at, revoked_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(already_revoked)
    .bind(user_id)
    .bind(device_id)
    .bind(format!("hash_{already_revoked}"))
    .bind(Uuid::now_v7())
    .bind(expires_at)
    .bind(OffsetDateTime::now_utc() - Duration::hours(1))
    .execute(pool)
    .await
    .expect("insert already revoked session");

    (active_1, active_2, already_revoked)
}

#[tokio::test]
async fn admin_reset_password_updates_hash_revokes_sessions_and_audits() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let outcome = bootstrap_workspace(
            &pool,
            "Ops Lab",
            Some(sample_admin("ops_admin", "initial-password-123")),
        )
        .await
        .expect("bootstrap succeeds");
        let admin_id = outcome.admin_user_id.as_uuid();

        let (active_1, active_2, already_revoked) = insert_test_sessions(&pool, admin_id).await;
        let orig_revoked_at: OffsetDateTime =
            sqlx::query_scalar("SELECT revoked_at FROM sessions WHERE id = $1")
                .bind(already_revoked)
                .fetch_one(&pool)
                .await
                .expect("fetch original revoked_at");

        let short_err = reset_password(&pool, "ops_admin", "short".to_string())
            .await
            .expect_err("short password must fail");
        assert!(matches!(short_err, ServerError::Validation(_)));

        let empty_err = reset_password(&pool, "ops_admin", String::new())
            .await
            .expect_err("empty password must fail");
        assert!(matches!(empty_err, ServerError::Validation(_)));

        let missing_err =
            reset_password(&pool, "ghost_user", "valid-new-password-99".to_string())
                .await
                .expect_err("unknown username must fail");
        assert!(matches!(missing_err, ServerError::NotFound(_)));

        let active_still_open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sessions WHERE user_id = $1 AND revoked_at IS NULL",
        )
        .bind(admin_id)
        .fetch_one(&pool)
        .await
        .expect("count active sessions");
        assert_eq!(active_still_open, 2, "failed resets must not revoke sessions");

        let revoked_count =
            reset_password(&pool, "OPS_ADMIN", "new-strong-password-42".to_string())
                .await
                .expect("reset password succeeds");
        assert_eq!(revoked_count, 2);

        let updated_hash: String =
            sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
                .bind(admin_id)
                .fetch_one(&pool)
                .await
                .expect("fetch updated hash");
        assert!(verify_password("new-strong-password-42".to_string(), updated_hash.clone())
            .await
            .expect("verify new password"));
        assert!(!verify_password("initial-password-123".to_string(), updated_hash)
            .await
            .expect("verify old password"));

        let unrevoked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sessions WHERE id IN ($1, $2) AND revoked_at IS NULL",
        )
        .bind(active_1)
        .bind(active_2)
        .fetch_one(&pool)
        .await
        .expect("count unrevoked active sessions");
        assert_eq!(unrevoked, 0);

        let after_revoked_at: OffsetDateTime =
            sqlx::query_scalar("SELECT revoked_at FROM sessions WHERE id = $1")
                .bind(already_revoked)
                .fetch_one(&pool)
                .await
                .expect("fetch already_revoked timestamp");
        assert_eq!(
            after_revoked_at, orig_revoked_at,
            "already-revoked session timestamp must not change"
        );

        let audit = sqlx::query(
            "SELECT actor_id, action, target_type, target_id, metadata \
             FROM audit_logs \
             WHERE action = 'admin.cli.reset_password'",
        )
        .fetch_one(&pool)
        .await
        .expect("fetch reset_password audit log");
        assert_eq!(audit.get::<Option<Uuid>, _>("actor_id"), None);
        assert_eq!(audit.get::<String, _>("target_type"), "user");
        assert_eq!(audit.get::<Option<String>, _>("target_id"), Some(admin_id.to_string()));
        assert_eq!(
            audit.get::<serde_json::Value, _>("metadata")["revoked_sessions"],
            serde_json::json!(2)
        );
    })
    .await;

    db.cleanup().await;
    result.expect("admin_reset_password_updates_hash_revokes_sessions_and_audits failed");
}

#[tokio::test]
async fn admin_create_invite_happy_path_and_edge_cases() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let no_admin_err = create_invite(&pool, None, None, None)
            .await
            .expect_err("create_invite without active admin must fail");
        assert!(matches!(
            no_admin_err,
            ServerError::Bootstrap(BootstrapError::NoAdminConfigured)
        ));

        let outcome = bootstrap_workspace(
            &pool,
            "Invite Lab",
            Some(sample_admin("invite_admin", "strong-admin-pass-1")),
        )
        .await
        .expect("bootstrap succeeds");
        let admin_id = outcome.admin_user_id.as_uuid();

        assert!(matches!(
            create_invite(&pool, None, Some(0), None).await,
            Err(ServerError::Validation(_))
        ));
        assert!(matches!(
            create_invite(&pool, None, Some(-3), None).await,
            Err(ServerError::Validation(_))
        ));
        assert!(matches!(
            create_invite(&pool, None, None, Some(0)).await,
            Err(ServerError::Validation(_))
        ));
        assert!(matches!(
            create_invite(&pool, None, None, Some(MAX_INVITE_HOURS + 1)).await,
            Err(ServerError::Validation(_))
        ));
        assert!(matches!(
            create_invite(&pool, None, None, Some(u32::MAX)).await,
            Err(ServerError::Validation(_))
        ));
        assert!(matches!(
            create_invite(&pool, Some("NonExistentRole"), None, None).await,
            Err(ServerError::NotFound(_))
        ));

        let mod_code = create_invite(&pool, Some("Moderator"), Some(3), Some(24))
            .await
            .expect("create moderator invite succeeds");
        assert_eq!(mod_code.len(), 32);
        assert!(mod_code.bytes().all(|b| b.is_ascii_hexdigit()));

        let mod_role_id: Uuid =
            sqlx::query_scalar("SELECT id FROM roles WHERE name = 'Moderator'")
                .fetch_one(&pool)
                .await
                .expect("fetch Moderator role id");

        let invite_row = sqlx::query(
            "SELECT id, created_by, role_id, max_uses, uses, expires_at, revoked_at \
             FROM invites WHERE code = $1",
        )
        .bind(&mod_code)
        .fetch_one(&pool)
        .await
        .expect("fetch created invite");
        let invite_id: Uuid = invite_row.get("id");
        assert_eq!(invite_row.get::<Uuid, _>("created_by"), admin_id);
        assert_eq!(invite_row.get::<Option<Uuid>, _>("role_id"), Some(mod_role_id));
        assert_eq!(invite_row.get::<Option<i32>, _>("max_uses"), Some(3));
        assert_eq!(invite_row.get::<i32, _>("uses"), 0);
        assert!(invite_row.get::<Option<OffsetDateTime>, _>("expires_at").is_some());
        assert!(invite_row.get::<Option<OffsetDateTime>, _>("revoked_at").is_none());

        let default_code = create_invite(&pool, None, None, None)
            .await
            .expect("create default invite succeeds");
        let default_row = sqlx::query(
            "SELECT role_id, max_uses, expires_at FROM invites WHERE code = $1",
        )
        .bind(&default_code)
        .fetch_one(&pool)
        .await
        .expect("fetch default invite");
        assert_eq!(default_row.get::<Option<Uuid>, _>("role_id"), None);
        assert_eq!(default_row.get::<Option<i32>, _>("max_uses"), None);
        assert_eq!(default_row.get::<Option<OffsetDateTime>, _>("expires_at"), None);

        let audit = sqlx::query(
            "SELECT actor_id, target_type, target_id, metadata \
             FROM audit_logs \
             WHERE action = 'admin.cli.create_invite' AND target_id = $1",
        )
        .bind(invite_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("fetch create_invite audit log");
        assert_eq!(audit.get::<Option<Uuid>, _>("actor_id"), None);
        assert_eq!(audit.get::<String, _>("target_type"), "invite");
        let meta: serde_json::Value = audit.get("metadata");
        assert_eq!(meta["role"], "Moderator");
        assert_eq!(meta["max_uses"], 3);
        assert_eq!(meta["expires_hours"], 24);
    })
    .await;

    db.cleanup().await;
    result.expect("admin_create_invite_happy_path_and_edge_cases failed");
}

#[tokio::test]
async fn admin_revoke_sessions_happy_path_and_unknown_user() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();

    let result = tokio::spawn(async move {
        let outcome = bootstrap_workspace(
            &pool,
            "Session Lab",
            Some(sample_admin("sess_admin", "strong-admin-pass-2")),
        )
        .await
        .expect("bootstrap succeeds");
        let admin_id = outcome.admin_user_id.as_uuid();

        let (active_1, active_2, already_revoked) = insert_test_sessions(&pool, admin_id).await;
        let orig_revoked_at: OffsetDateTime =
            sqlx::query_scalar("SELECT revoked_at FROM sessions WHERE id = $1")
                .bind(already_revoked)
                .fetch_one(&pool)
                .await
                .expect("fetch original revoked_at");

        let missing_err = revoke_sessions(&pool, "nobody")
            .await
            .expect_err("unknown username must fail");
        assert!(matches!(missing_err, ServerError::NotFound(_)));

        let revoked_first = revoke_sessions(&pool, "SESS_ADMIN")
            .await
            .expect("revoke_sessions succeeds");
        assert_eq!(revoked_first, 2);

        let revoked_second = revoke_sessions(&pool, "sess_admin")
            .await
            .expect("second revoke_sessions succeeds");
        assert_eq!(revoked_second, 0);

        let unrevoked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sessions WHERE id IN ($1, $2) AND revoked_at IS NULL",
        )
        .bind(active_1)
        .bind(active_2)
        .fetch_one(&pool)
        .await
        .expect("count unrevoked");
        assert_eq!(unrevoked, 0);

        let after_revoked_at: OffsetDateTime =
            sqlx::query_scalar("SELECT revoked_at FROM sessions WHERE id = $1")
                .bind(already_revoked)
                .fetch_one(&pool)
                .await
                .expect("fetch already_revoked timestamp");
        assert_eq!(after_revoked_at, orig_revoked_at);

        let audits = sqlx::query(
            "SELECT actor_id, target_type, target_id, metadata \
             FROM audit_logs \
             WHERE action = 'admin.cli.revoke_sessions' \
             ORDER BY id ASC",
        )
        .fetch_all(&pool)
        .await
        .expect("fetch revoke_sessions audit logs");
        assert_eq!(audits.len(), 2);
        assert_eq!(audits[0].get::<Option<Uuid>, _>("actor_id"), None);
        assert_eq!(audits[0].get::<String, _>("target_type"), "user");
        assert_eq!(
            audits[0].get::<Option<String>, _>("target_id"),
            Some(admin_id.to_string())
        );
        assert_eq!(
            audits[0].get::<serde_json::Value, _>("metadata")["revoked_sessions"],
            serde_json::json!(2)
        );
        assert_eq!(
            audits[1].get::<serde_json::Value, _>("metadata")["revoked_sessions"],
            serde_json::json!(0)
        );
    })
    .await;

    db.cleanup().await;
    result.expect("admin_revoke_sessions_happy_path_and_unknown_user failed");
}
