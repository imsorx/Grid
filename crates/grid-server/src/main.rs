use clap::{Parser, Subcommand};
use grid_server::admin::{create_invite, reset_password, revoke_sessions};
use grid_server::backup::{create_backup, restore_backup_with_options};
use grid_server::net::mdns::{normalize_dns_hostname, MdnsResponder};
use grid_server::net::tls::{
    cert_sha256_fingerprint, generate_local_ca_and_leaf_with_options, load_rustls_config,
};
use grid_server::{
    bootstrap_workspace, build_router, connect_and_migrate, AppState, BootstrapAdmin, Config,
};
use std::error::Error;
use std::fs;
use std::io::{self, BufRead};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

        /// Regenerate the local CA and server TLS certificate even if they already exist.
        #[arg(long)]
        rotate_tls: bool,

        /// Additional DNS name or IP address to include in the server certificate SAN list.
        #[arg(long = "san", value_name = "DNS_OR_IP")]
        san: Vec<String>,
    },

    /// Start the HTTP/WebSocket server (refuses to boot if no active Admin exists).
    Serve,

    /// Break-glass local administration commands.
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },

    /// Create a verified backup archive containing the database dump, uploads, and TLS files.
    Backup {
        /// Destination path for the `.tar.gz` backup archive.
        path: PathBuf,
    },

    /// Verify and restore a backup archive into the database and data directory.
    Restore {
        /// Path to the `.tar.gz` backup archive.
        path: PathBuf,

        /// Allow overwriting non-empty uploads/ or tls/ directories.
        #[arg(long)]
        force: bool,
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

    match cli.command {
        Command::Backup { path } => {
            let (database_url, data_dir) = Config::storage_env_and_file(cli.config.as_deref())?;
            let archive_path = path.clone();
            let manifest = tokio::task::spawn_blocking(move || {
                create_backup(&database_url, &data_dir, &archive_path)
            })
            .await??;
            tracing::info!(
                archive = %path.display(),
                file_count = manifest.files.len(),
                "backup archive created"
            );
            println!(
                "backup created at {} ({} file(s))",
                path.display(),
                manifest.files.len()
            );
            return Ok(());
        }
        Command::Restore { path, force } => {
            let (database_url, data_dir) = Config::storage_env_and_file(cli.config.as_deref())?;
            let archive_path = path.clone();
            let manifest = tokio::task::spawn_blocking(move || {
                restore_backup_with_options(&database_url, &data_dir, &archive_path, force)
            })
            .await??;
            tracing::info!(
                archive = %path.display(),
                file_count = manifest.files.len(),
                "backup archive restored"
            );
            println!(
                "backup restored from {} ({} file(s))",
                path.display(),
                manifest.files.len()
            );
            return Ok(());
        }
        _ => {}
    }

    let config = Config::from_env_and_file(cli.config.as_deref())?;
    let pool = connect_and_migrate(&config.database_url).await?;

    match cli.command {
        Command::Backup { .. } | Command::Restore { .. } => unreachable!("handled above"),
        Command::Init {
            workspace,
            admin_username,
            admin_password_file,
            rotate_tls,
            san,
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

            let tls_dir = config.data_dir.join("tls");
            let (san_names, san_ips) = build_init_sans(&san, config.mdns_hostname.as_deref())?;
            let tls_paths =
                generate_local_ca_and_leaf_with_options(&tls_dir, &san_names, &san_ips, rotate_tls)?;
            let tls_fingerprint = cert_sha256_fingerprint(&tls_paths.server_cert)?;

            tracing::info!(
                workspace_created = outcome.workspace_created,
                admin_created = outcome.admin_created,
                admin_user_id = %outcome.admin_user_id,
                general_channel_id = %outcome.general_channel_id,
                ca_cert = %tls_paths.ca_cert.display(),
                tls_fingerprint = %tls_fingerprint,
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
            println!("tls ca cert: {}", tls_paths.ca_cert.display());
            println!("tls sha256 fingerprint: {tls_fingerprint}");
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
            let tls_enabled = config.tls_enabled;
            let mdns_enabled = config.mdns_enabled;
            let mdns_hostname = config.mdns_hostname.clone();

            let (tls_setup, tls_fingerprint) = if tls_enabled {
                let (cert_path, key_path) = resolve_tls_paths(&config)?;
                let fingerprint = cert_sha256_fingerprint(&cert_path)?;
                let rustls_config = load_rustls_config(&cert_path, &key_path).await?;
                (Some(rustls_config), Some(fingerprint))
            } else {
                (None, None)
            };

            let state = AppState::new(pool, config).with_tls_fingerprint(tls_fingerprint.clone());
            let shutdown_hub = state.event_hub.clone();
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let maintenance_handle =
                grid_server::services::jobs::spawn_maintenance_loop(state.clone(), shutdown_rx);
            let app = build_router(state);

            if let Some(rustls_config) = tls_setup {
                let handle = axum_server::Handle::new();
                let server_handle = handle.clone();
                let mut server_task = tokio::spawn(async move {
                    axum_server::bind_rustls(bind_addr, rustls_config)
                        .handle(server_handle)
                        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                        .await
                });

                let bound_addr = tokio::select! {
                    addr = handle.listening() => addr,
                    res = &mut server_task => {
                        let _ = shutdown_tx.send(true);
                        shutdown_hub.shutdown();
                        let _ = tokio::time::timeout(Duration::from_secs(5), maintenance_handle).await;
                        res??;
                        return Err("TLS server exited before binding".into());
                    }
                };
                let Some(bound_addr) = bound_addr else {
                    let _ = shutdown_tx.send(true);
                    shutdown_hub.shutdown();
                    let _ = tokio::time::timeout(Duration::from_secs(5), maintenance_handle).await;
                    server_task.await??;
                    return Err("TLS server failed to bind".into());
                };

                let mdns = if mdns_enabled {
                    match MdnsResponder::start(
                        &workspace_name,
                        bound_addr.port(),
                        tls_fingerprint.as_deref(),
                        mdns_hostname.as_deref(),
                    ) {
                        Ok(responder) => Some(responder),
                        Err(err) => {
                            let _ = shutdown_tx.send(true);
                            shutdown_hub.shutdown();
                            handle.graceful_shutdown(Some(Duration::from_secs(5)));
                            let _ = server_task.await;
                            let _ = tokio::time::timeout(Duration::from_secs(5), maintenance_handle)
                                .await;
                            return Err(err.into());
                        }
                    }
                } else {
                    None
                };

                tracing::info!(
                    addr = %bound_addr,
                    tls = true,
                    tls_fingerprint = tls_fingerprint.as_deref().unwrap_or(""),
                    "grid-server listening"
                );

                let serve_result = tokio::select! {
                    () = shutdown_signal() => {
                        let _ = shutdown_tx.send(true);
                        shutdown_hub.shutdown();
                        handle.graceful_shutdown(Some(Duration::from_secs(10)));
                        let mdns_shutdown = spawn_mdns_shutdown(mdns);
                        let res = server_task.await?;
                        await_mdns_shutdown(mdns_shutdown).await;
                        res
                    }
                    res = &mut server_task => {
                        let _ = shutdown_tx.send(true);
                        shutdown_hub.shutdown();
                        let mdns_shutdown = spawn_mdns_shutdown(mdns);
                        await_mdns_shutdown(mdns_shutdown).await;
                        res?
                    }
                };
                let _ = tokio::time::timeout(Duration::from_secs(5), maintenance_handle).await;
                serve_result?;
            } else {
                let listener = tokio::net::TcpListener::bind(bind_addr).await?;
                let bound_addr = listener.local_addr()?;
                let mdns = if mdns_enabled {
                    match MdnsResponder::start(
                        &workspace_name,
                        bound_addr.port(),
                        None,
                        mdns_hostname.as_deref(),
                    ) {
                        Ok(responder) => Some(responder),
                        Err(err) => {
                            let _ = shutdown_tx.send(true);
                            shutdown_hub.shutdown();
                            let _ = tokio::time::timeout(Duration::from_secs(5), maintenance_handle)
                                .await;
                            return Err(err.into());
                        }
                    }
                } else {
                    None
                };

                let mdns_slot = std::sync::Arc::new(std::sync::Mutex::new(mdns));
                let mdns_shutdown_slot =
                    std::sync::Arc::new(std::sync::Mutex::new(None::<tokio::task::JoinHandle<()>>));
                let mdns_for_signal = std::sync::Arc::clone(&mdns_slot);
                let mdns_task_for_signal = std::sync::Arc::clone(&mdns_shutdown_slot);

                tracing::info!(addr = %bound_addr, tls = false, "grid-server listening");
                let serve_result = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    shutdown_signal().await;
                    let _ = shutdown_tx.send(true);
                    shutdown_hub.shutdown();
                    let responder = mdns_for_signal
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    *mdns_task_for_signal
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = spawn_mdns_shutdown(responder);
                })
                .await;
                let mut mdns_shutdown = mdns_shutdown_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let remaining_mdns = mdns_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if remaining_mdns.is_some() {
                    mdns_shutdown = spawn_mdns_shutdown(remaining_mdns);
                }
                await_mdns_shutdown(mdns_shutdown).await;
                let _ = tokio::time::timeout(Duration::from_secs(5), maintenance_handle).await;
                serve_result?;
            }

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

fn build_init_sans(
    extra_sans: &[String],
    mdns_hostname: Option<&str>,
) -> Result<(Vec<String>, Vec<IpAddr>), Box<dyn Error + Send + Sync>> {
    let mut san_names = vec!["localhost".to_string()];
    let mut san_ips = vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];

    if let Some(host) = mdns_hostname.map(str::trim).filter(|s| !s.is_empty()) {
        let normalized = normalize_dns_hostname(host)?;
        if !san_names.iter().any(|n| n.eq_ignore_ascii_case(&normalized)) {
            san_names.push(normalized);
        }
    }

    for raw in extra_sans {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("--san value must not be empty".into());
        }
        if let Ok(ip) = trimmed.parse::<IpAddr>() {
            if !san_ips.contains(&ip) {
                san_ips.push(ip);
            }
        } else if !san_names.iter().any(|n| n == trimmed) {
            san_names.push(trimmed.to_string());
        }
    }

    Ok((san_names, san_ips))
}

fn resolve_tls_paths(config: &Config) -> Result<(PathBuf, PathBuf), Box<dyn Error + Send + Sync>> {
    match (&config.tls_cert_path, &config.tls_key_path) {
        (Some(cert), Some(key)) => Ok((cert.clone(), key.clone())),
        (None, None) => {
            let tls_dir = config.data_dir.join("tls");
            Ok((tls_dir.join("server.crt"), tls_dir.join("server.key")))
        }
        _ => Err(
            "GRID_TLS_CERT_PATH and GRID_TLS_KEY_PATH must both be set when configuring custom TLS files"
                .into(),
        ),
    }
}

fn spawn_mdns_shutdown(mdns: Option<MdnsResponder>) -> Option<tokio::task::JoinHandle<()>> {
    mdns.map(|responder| tokio::task::spawn_blocking(move || responder.shutdown()))
}

async fn await_mdns_shutdown(task: Option<tokio::task::JoinHandle<()>>) {
    if let Some(handle) = task {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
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
