use crate::auth::crypto::hash_password;
use crate::error::ServerError;
use grid_proto::{validate_password, validate_username, ChannelId, Permission, UserId};
use sqlx::{PgConnection, PgPool};
use std::fmt;
use thiserror::Error;
use uuid::Uuid;

pub const BOOTSTRAP_ADVISORY_LOCK_KEY: i64 = 7_123_456_789;
pub const DEFAULT_CATEGORY_NAME: &str = "General";
pub const DEFAULT_CHANNEL_SLUG: &str = "general";
pub const DEFAULT_CHANNEL_NAME: &str = "general";

#[derive(Clone)]
pub struct BootstrapAdmin {
    pub username: String,
    pub password: String,
    pub display_name: Option<String>,
}

impl fmt::Debug for BootstrapAdmin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootstrapAdmin")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("display_name", &self.display_name)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapOutcome {
    pub workspace_created: bool,
    pub admin_created: bool,
    pub admin_user_id: UserId,
    pub general_channel_id: ChannelId,
}

#[derive(Debug, Error)]
pub enum BootstrapError {
    #[error(
        "no active Admin user exists in the database and no bootstrap admin credentials were provided; \
         run `grid-server init --workspace <name> --admin-username <username> --admin-password-file <path>` \
         or set GRID_ADMIN_USERNAME and GRID_ADMIN_PASSWORD (or GRID_ADMIN_PASSWORD_FILE)"
    )]
    NoAdminConfigured,
}

pub async fn bootstrap_workspace(
    pool: &PgPool,
    workspace_name: &str,
    admin: Option<BootstrapAdmin>,
) -> Result<BootstrapOutcome, ServerError> {
    let workspace_name = workspace_name.trim();
    if workspace_name.is_empty() {
        return Err(ServerError::Validation(
            "workspace name must not be empty".to_string(),
        ));
    }

    let mut tx = pool.begin().await?;

    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(BOOTSTRAP_ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await?;

    let ws_result = sqlx::query(
        "INSERT INTO workspace_settings (id, name, registration_mode) \
         VALUES (1, $1, 'invite_only') \
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(workspace_name)
    .execute(&mut *tx)
    .await?;
    let workspace_created = ws_result.rows_affected() > 0;

    let admin_role_id = seed_default_roles(&mut tx).await?;

    let existing_admin_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT u.id \
         FROM users u \
         JOIN role_assignments ra ON ra.user_id = u.id \
         JOIN roles r ON r.id = ra.role_id \
         WHERE r.name = 'Admin' AND u.account_state = 'active' \
         ORDER BY u.created_at ASC, u.id ASC \
         LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?;

    let (admin_user_id, admin_created) = match existing_admin_id {
        Some(id) => (id, false),
        None => {
            let admin_input = admin.ok_or(BootstrapError::NoAdminConfigured)?;
            let id = create_initial_admin(&mut tx, admin_role_id, admin_input).await?;
            (id, true)
        }
    };

    let (general_channel_id, general_created) =
        ensure_default_general_channel(&mut tx, admin_user_id).await?;

    if admin_created || general_created {
        sqlx::query(
            "INSERT INTO channel_members (channel_id, user_id) \
             VALUES ($1, $2) \
             ON CONFLICT (channel_id, user_id) DO NOTHING",
        )
        .bind(general_channel_id)
        .bind(admin_user_id)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;

    Ok(BootstrapOutcome {
        workspace_created,
        admin_created,
        admin_user_id: UserId::from_uuid(admin_user_id),
        general_channel_id: ChannelId::from_uuid(general_channel_id),
    })
}

async fn seed_default_roles(conn: &mut PgConnection) -> Result<Uuid, ServerError> {
    let default_roles = [
        ("Admin", 100_i32, Permission::admin_defaults(), false),
        ("Moderator", 50_i32, Permission::moderator_defaults(), false),
        ("Member", 10_i32, Permission::member_defaults(), true),
        ("Guest", 1_i32, Permission::guest_defaults(), false),
    ];

    for (name, position, perms, is_default) in default_roles {
        sqlx::query(
            "INSERT INTO roles (id, name, position, permissions, is_default, is_system) \
             VALUES ($1, $2, $3, $4, $5, TRUE) \
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(name)
        .bind(position)
        .bind(perms.bits() as i64)
        .bind(is_default)
        .execute(&mut *conn)
        .await?;
    }

    let admin_role_id: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE name = 'Admin'")
        .fetch_one(&mut *conn)
        .await?;
    Ok(admin_role_id)
}

async fn create_initial_admin(
    conn: &mut PgConnection,
    admin_role_id: Uuid,
    admin: BootstrapAdmin,
) -> Result<Uuid, ServerError> {
    validate_username(&admin.username).map_err(|err| ServerError::Validation(err.to_string()))?;
    validate_password(&admin.password).map_err(|err| ServerError::Validation(err.to_string()))?;

    let password_hash = hash_password(admin.password).await?;
    let display_name = admin
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&admin.username)
        .to_string();

    let user_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, account_state) \
         VALUES ($1, $2, $3, $4, 'active')",
    )
    .bind(user_id)
    .bind(&admin.username)
    .bind(&display_name)
    .bind(&password_hash)
    .execute(&mut *conn)
    .await
    .map_err(|err| {
        if err.as_database_error().and_then(|d| d.code()).as_deref() == Some("23505") {
            ServerError::Conflict(format!(
                "bootstrap admin username '{}' already exists",
                admin.username
            ))
        } else {
            ServerError::Database(err)
        }
    })?;

    sqlx::query(
        "INSERT INTO role_assignments (user_id, role_id) \
         VALUES ($1, $2) \
         ON CONFLICT (user_id, role_id) DO NOTHING",
    )
    .bind(user_id)
    .bind(admin_role_id)
    .execute(&mut *conn)
    .await?;

    Ok(user_id)
}

async fn ensure_default_general_channel(
    conn: &mut PgConnection,
    created_by: Uuid,
) -> Result<(Uuid, bool), ServerError> {
    let existing_channel_id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM channels WHERE slug = $1 LIMIT 1")
            .bind(DEFAULT_CHANNEL_SLUG)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(id) = existing_channel_id {
        return Ok((id, false));
    }

    let existing_category_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM channel_categories \
         WHERE name = $1 \
         ORDER BY position ASC, created_at ASC \
         LIMIT 1",
    )
    .bind(DEFAULT_CATEGORY_NAME)
    .fetch_optional(&mut *conn)
    .await?;

    let category_id = match existing_category_id {
        Some(id) => id,
        None => {
            let id = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO channel_categories (id, name, position) VALUES ($1, $2, 0)",
            )
            .bind(id)
            .bind(DEFAULT_CATEGORY_NAME)
            .execute(&mut *conn)
            .await?;
            id
        }
    };

    let channel_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO channels (id, category_id, kind, slug, name, position, created_by) \
         VALUES ($1, $2, 'public_text', $3, $4, 0, $5)",
    )
    .bind(channel_id)
    .bind(category_id)
    .bind(DEFAULT_CHANNEL_SLUG)
    .bind(DEFAULT_CHANNEL_NAME)
    .bind(created_by)
    .execute(&mut *conn)
    .await?;

    Ok((channel_id, true))
}
