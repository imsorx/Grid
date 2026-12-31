use clap::{Parser, Subcommand};
use grid_server::admin::{create_invite, reset_password, revoke_sessions};
use grid_server::{
    bootstrap_workspace, build_router, connect_and_migrate, AppState, BootstrapAdmin, Config,
};
use std::error::Error;
use std::fs;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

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
            let state = AppState::new(pool, config);
            let shutdown_hub = state.event_hub.clone();
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let maintenance_handle =
                grid_server::services::jobs::spawn_maintenance_loop(state.clone(), shutdown_rx);
            let app = build_router(state);
            let listener = tokio::net::TcpListener::bind(bind_addr).await?;
            tracing::info!(addr = %bind_addr, "grid-server listening");
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
                .with_graceful_shutdown(async move {
                    shutdown_signal().await;
                    let _ = shutdown_tx.send(true);
                    shutdown_hub.shutdown();
                })
                .await?;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), maintenance_handle)
                .await;
            tracing::info!("grid-server shut down cleanly");
        }
        Command::Admin { command } => match command {
            AdminCommand::ResetPassword {
                username,
                password_file,
            } => {
                let password = read_reset_password(password_file.as_deref())?;
                let revoked = reset_password(&pool, &username, password).await?;
                println!("password reset for '{username}' (revoked {revoked} active session(s))");
            }
            AdminCommand::CreateInvite {
                role,
                max_uses,
                expires_hours,
            } => {
                let code = create_invite(&pool, role.as_deref(), max_uses, expires_hours).await?;
                println!("{code}");
            }
            AdminCommand::RevokeSessions { username } => {
                let revoked = revoke_sessions(&pool, &username).await?;
                println!("revoked {revoked} active session(s) for '{username}'");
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
    eprint!("New password: ");
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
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
