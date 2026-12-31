use clap::{Parser, Subcommand};
use grid_proto::validate_password;
use grid_server::auth::crypto::hash_password;
use grid_server::{
    bootstrap_workspace, build_router, connect_and_migrate, AppState, BootstrapAdmin,
    BootstrapError, Config, ServerError,
};
use rand::rngs::OsRng;
use rand::RngCore;
use std::error::Error;
use std::fs;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const DEFAULT_WORKSPACE_NAME: &str = "Grid";

#[derive(Debug, Parser)]
#[command(name = "grid-server", version, about = "Grid v3 LAN messenger server")]
struct Cli {
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialize workspace settings, default roles, #general, and the initial Admin user.
    Init {
        #[arg(long)]
        workspace: String,

        #[arg(long)]
        admin_username: String,

        #[arg(long, value_name = "PATH")]
        admin_password_file: Option<PathBuf>,
    },

    /// Start the HTTP/WebSocket server (refuses to boot if no active Admin exists).
    Serve,

    /// Break-glass local administration commands.
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
}

#[derive(Debug, Subcommand)]
enum AdminCommand {
    /// Reset a user's password and revoke all of their active sessions.
    ResetPassword {
        username: String,

        #[arg(long, value_name = "PATH")]
        password_file: Option<PathBuf>,
    },

    /// Create an invite code attributed to an active Admin user.
    CreateInvite {
        #[arg(long)]
        role: Option<String>,

        #[arg(long)]
        max_uses: Option<i32>,

        #[arg(long)]
        expires_hours: Option<u32>,
    },

    /// Revoke all active sessions for a user.
    RevokeSessions { username: String },
}

#[tokio::main]
async fn main() {
    init_tracing();

    if let Err(err) = run().await {
        tracing::error!(error = %err, "grid-server exited with error");
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

async fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let cli = Cli::parse();
    let config = Config::from_env_and_file(cli.config.as_deref())?;
    let pool = connect_and_migrate(&config.database_url).await?;

    match cli.command {
        Command::Init {
            workspace,
            admin_username,
            admin_password_file,
        } => {
            let password = resolve_init_password(admin_password_file.as_deref(), &config)?;
            let outcome = bootstrap_workspace(
                &pool,
                &workspace,
                Some(BootstrapAdmin {
                    username: admin_username.clone(),
                    password,
                    display_name: config.admin_bootstrap_display_name.clone(),
                }),
            )
            .await?;

            tracing::info!(
                workspace_created = outcome.workspace_created,
                admin_created = outcome.admin_created,
                admin_user_id = %outcome.admin_user_id,
                general_channel_id = %outcome.general_channel_id,
                "workspace initialization complete"
            );
            println!(
                "initialized workspace '{}' (workspace_created={}, admin_created={}, admin_user_id={}, general_channel_id={})",
                workspace,
                outcome.workspace_created,
                outcome.admin_created,
                outcome.admin_user_id,
                outcome.general_channel_id
            );
        }
        Command::Serve => {
            let bootstrap_admin = match (
                config.admin_bootstrap_username.clone(),
                config.admin_bootstrap_password.clone(),
            ) {
                (Some(username), Some(password)) => Some(BootstrapAdmin {
                    username,
                    password,
                    display_name: config.admin_bootstrap_display_name.clone(),
                }),
                (None, None) => None,
                _ => {
                    return Err(
                        "both GRID_ADMIN_USERNAME and GRID_ADMIN_PASSWORD (or GRID_ADMIN_PASSWORD_FILE) must be set together"
                            .into(),
                    );
                }
            };

            let workspace_name = std::env::var("GRID_WORKSPACE_NAME")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_WORKSPACE_NAME.to_string());

            let outcome = bootstrap_workspace(&pool, &workspace_name, bootstrap_admin).await?;
            tracing::info!(
                workspace_created = outcome.workspace_created,
                admin_created = outcome.admin_created,
                admin_user_id = %outcome.admin_user_id,
                general_channel_id = %outcome.general_channel_id,
                "bootstrap complete"
            );

            let bind_addr = config.bind_addr;
            let app = build_router(AppState::new(pool, config));
            let listener = tokio::net::TcpListener::bind(bind_addr).await?;
            tracing::info!(addr = %bind_addr, "grid-server listening");
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await?;
            tracing::info!("grid-server shut down cleanly");
        }
        Command::Admin { command } => match command {
            AdminCommand::ResetPassword {
                username,
                password_file,
            } => {
                let password = read_reset_password(password_file.as_deref())?;
                reset_password(&pool, &username, password).await?;
            }
            AdminCommand::CreateInvite {
                role,
                max_uses,
                expires_hours,
            } => {
                create_invite(&pool, role.as_deref(), max_uses, expires_hours).await?;
            }
            AdminCommand::RevokeSessions { username } => {
                revoke_sessions(&pool, &username).await?;
            }
        },
    }

    Ok(())
}

fn read_secret_file(path: &Path) -> Result<String, Box<dyn Error + Send + Sync>> {
    let raw = fs::read_to_string(path)?;
    Ok(raw.trim_end_matches(&['\r', '\n'][..]).to_string())
}

fn resolve_init_password(
    password_file: Option<&Path>,
    config: &Config,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    if let Some(path) = password_file {
        let pw = read_secret_file(path)?;
        if pw.is_empty() {
            return Err("admin password file is empty".into());
        }
        return Ok(pw);
    }
    if let Some(pw) = config.admin_bootstrap_password.clone() {
        return Ok(pw);
    }
    Err(
        "admin password required: pass --admin-password-file <path> or set GRID_ADMIN_PASSWORD / GRID_ADMIN_PASSWORD_FILE"
            .into(),
    )
}

fn read_reset_password(password_file: Option<&Path>) -> Result<String, Box<dyn Error + Send + Sync>> {
    if let Some(path) = password_file {
        return read_secret_file(path);
    }
    if let Ok(pw) = std::env::var("GRID_ADMIN_PASSWORD") {
        if !pw.is_empty() {
            return Ok(pw);
        }
    }
    eprint!("New password: ");
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
}

async fn reset_password(
    pool: &sqlx::PgPool,
    username: &str,
    new_password: String,
) -> Result<(), ServerError> {
    validate_password(&new_password).map_err(|err| ServerError::Validation(err.to_string()))?;
    let password_hash = hash_password(new_password).await?;

    let mut tx = pool.begin().await?;
    let user_id: Uuid = sqlx::query_scalar(
        "UPDATE users \
         SET password_hash = $1, updated_at = now() \
         WHERE username = $2 \
         RETURNING id",
    )
    .bind(&password_hash)
    .bind(username)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound(format!("user '{username}' not found")))?;

    let revoked = sqlx::query(
        "UPDATE sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, target_id, metadata) \
         VALUES ($1, NULL, 'admin.cli.reset_password', 'user', $2, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(user_id.to_string())
    .bind(serde_json::json!({ "revoked_sessions": revoked }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    println!("password reset for '{username}' (revoked {revoked} active session(s))");
    Ok(())
}

async fn create_invite(
    pool: &sqlx::PgPool,
    role_name: Option<&str>,
    max_uses: Option<i32>,
    expires_hours: Option<u32>,
) -> Result<(), ServerError> {
    if let Some(n) = max_uses {
        if n <= 0 {
            return Err(ServerError::Validation(
                "max-uses must be greater than 0".to_string(),
            ));
        }
    }
    if let Some(h) = expires_hours {
        if h == 0 {
            return Err(ServerError::Validation(
                "expires-hours must be greater than 0".to_string(),
            ));
        }
    }

    let mut tx = pool.begin().await?;
    let admin_id: Uuid = sqlx::query_scalar(
        "SELECT u.id \
         FROM users u \
         JOIN role_assignments ra ON ra.user_id = u.id \
         JOIN roles r ON r.id = ra.role_id \
         WHERE r.name = 'Admin' AND u.account_state = 'active' \
         ORDER BY u.created_at ASC, u.id ASC \
         LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(BootstrapError::NoAdminConfigured)?;

    let role_id = match role_name {
        Some(name) => {
            let id: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE name = $1")
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| ServerError::NotFound(format!("role '{name}' not found")))?;
            Some(id)
        }
        None => None,
    };

    let expires_at = expires_hours
        .map(|h| OffsetDateTime::now_utc() + Duration::hours(i64::from(h)));

    let mut code_bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut code_bytes);
    let code = hex::encode(code_bytes);
    let invite_id = Uuid::now_v7();

    sqlx::query(
        "INSERT INTO invites (id, code, created_by, role_id, max_uses, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(invite_id)
    .bind(&code)
    .bind(admin_id)
    .bind(role_id)
    .bind(max_uses)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, target_id, metadata) \
         VALUES ($1, NULL, 'admin.cli.create_invite', 'invite', $2, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(invite_id.to_string())
    .bind(serde_json::json!({
        "role": role_name,
        "max_uses": max_uses,
        "expires_hours": expires_hours,
    }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    println!("{code}");
    Ok(())
}

async fn revoke_sessions(pool: &sqlx::PgPool, username: &str) -> Result<(), ServerError> {
    let mut tx = pool.begin().await?;
    let user_id: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE username = $1")
        .bind(username)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::NotFound(format!("user '{username}' not found")))?;

    let revoked = sqlx::query(
        "UPDATE sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, target_id, metadata) \
         VALUES ($1, NULL, 'admin.cli.revoke_sessions', 'user', $2, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(user_id.to_string())
    .bind(serde_json::json!({ "revoked_sessions": revoked }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    println!("revoked {revoked} active session(s) for '{username}'");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
