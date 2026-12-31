mod common;

use common::TestDb;
use grid_server::Config;
use sqlx::{PgPool, Row};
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
         VALUES ($1, $2, $3, 'e2ee_v1', 'should-not-index', $4, $5)",
    )
    .bind(enc_id)
    .bind(channel_id)
    .bind(user_id)
    .bind(vec![1_u8, 2, 3, 4])
    .bind(serde_json::json!({ "alg": "xchacha20poly1305" }))
    .execute(pool)
    .await
    .expect("insert encrypted message");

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
