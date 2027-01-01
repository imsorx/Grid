mod app;
mod notify;
mod ui;

use app::{BackendCommand, ClientApp, UiUpdate};
use grid_client_core::error::ClientError;
use grid_client_core::net::http::GridHttpClient;
use grid_client_core::net::mdns::MdnsBrowser;
use grid_client_core::net::tls::TlsTrustPolicy;
use grid_client_core::net::ws::{WsClientHandle, WsEvent, spawn_ws_loop};
use grid_client_core::state::{AppAction, ConnectionStatus, Screen};
use grid_client_core::store::profiles::{ProfileStore, ServerProfile};
use grid_client_core::store::secrets::{FileSecretStore, SecretStore, StoredSessionTokens};
use grid_proto::models::{
    CreateMessageRequest, DeviceInfoInput, LoginRequest, RegisterRequest, SearchFilesQuery,
    SearchMessagesQuery, TotpVerifyRequest,
};
use grid_proto::pagination::PageQuery;
use rune::AppSpec;
use std::sync::{Mutex, OnceLock, mpsc};
use tokio::sync::mpsc as tokio_mpsc;
use url::Url;

static INIT_CHANNELS: OnceLock<
    Mutex<Option<(tokio_mpsc::UnboundedSender<BackendCommand>, mpsc::Receiver<UiUpdate>)>>,
> = OnceLock::new();

fn init_client_app() -> ClientApp {
    let pair = INIT_CHANNELS
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|mut g| g.take())
        .expect("backend channels initialized once");
    ClientApp::with_channels(pair.0, pair.1)
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel::<BackendCommand>();
    let (update_tx, update_rx) = mpsc::channel::<UiUpdate>();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(backend_actor_loop(cmd_rx, update_tx));
    });

    let _ = INIT_CHANNELS.set(Mutex::new(Some((cmd_tx, update_rx))));

    rune::run(AppSpec::<ClientApp> {
        ..AppSpec::new("Grid", (1280.0, 820.0), init_client_app, ui::view)
    });
}

struct ActorContext {
    profiles: Option<ProfileStore>,
    secrets: Option<FileSecretStore>,
    http: Option<GridHttpClient>,
    base_url: Option<Url>,
    tls_policy: Option<TlsTrustPolicy>,
    ws_handle: Option<WsClientHandle>,
    ws_events_rx: Option<tokio_mpsc::Receiver<WsEvent>>,
    last_seq: Option<i64>,
}

impl ActorContext {
    fn new() -> Self {
        Self {
            profiles: None,
            secrets: None,
            http: None,
            base_url: None,
            tls_policy: None,
            ws_handle: None,
            ws_events_rx: None,
            last_seq: None,
        }
    }
}

async fn backend_actor_loop(
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<BackendCommand>,
    update_tx: mpsc::Sender<UiUpdate>,
) {
    let mut ctx = ActorContext::new();

    // Load persisted profiles & UI preferences
    if let Ok(path) = ProfileStore::default_path() {
        if let Ok(store) = ProfileStore::load(path) {
            let _ = update_tx.send(UiUpdate::UiPrefsLoaded(store.ui_prefs().clone()));
            let _ = update_tx.send(UiUpdate::Action(AppAction::SetProfiles {
                profiles: store.profiles().to_vec(),
                active_profile_id: store.active_profile_id(),
            }));
            ctx.profiles = Some(store);
        }
    }
    if let Ok(path) = FileSecretStore::default_path() {
        ctx.secrets = Some(FileSecretStore::new(path));
    }

    // Start LAN mDNS discovery
    let mut mdns_rx = MdnsBrowser::start().ok().map(|b| b.subscribe());

    loop {
        tokio::select! {
            Some(cmd) = cmd_rx.recv() => {
                handle_command(&mut ctx, &update_tx, cmd).await;
            }
            Some(ws_ev) = async {
                match ctx.ws_events_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let WsEvent::Connected { current_seq, .. } = &ws_ev {
                    ctx.last_seq = Some(*current_seq);
                }
                if let WsEvent::Frame(frame) = &ws_ev {
                    if let grid_proto::ws::ServerFrame::MessageCreated { message, .. } = frame {
                        if let Some(body) = &message.body {
                            notify::send_toast("New Grid message", body);
                        }
                    }
                }
                let _ = update_tx.send(UiUpdate::Action(AppAction::Ws(ws_ev)));
            }
            Ok(()) = async {
                match mdns_rx.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(rx) = mdns_rx.as_ref() {
                    let servers = rx.borrow().clone();
                    let _ = update_tx.send(UiUpdate::Action(AppAction::SetDiscoveredServers(servers)));
                }
            }
        }
    }
}

async fn handle_command(
    ctx: &mut ActorContext,
    update_tx: &mpsc::Sender<UiUpdate>,
    cmd: BackendCommand,
) {
    match cmd {
        BackendCommand::SelectProfile { profile_id } => {
            if let Some(store) = ctx.profiles.as_mut() {
                let _ = store.set_active_profile(Some(profile_id));
                let _ = store.save();
            }
        }
        BackendCommand::ConnectServer {
            base_url,
            name,
            pinned_fingerprint,
        } => {
            let Ok(url) = Url::parse(&base_url) else {
                send_err(update_tx, "Invalid server URL");
                return;
            };
            let policy = match pinned_fingerprint {
                Some(fp) => TlsTrustPolicy::PinnedSha256(fp),
                None => TlsTrustPolicy::PromptOnFirstUse,
            };
            match GridHttpClient::new(url.clone(), policy.clone(), None) {
                Ok(client) => match client.get_server_info().await {
                    Ok(_) => {
                        ctx.http = Some(client);
                        ctx.base_url = Some(url);
                        ctx.tls_policy = Some(policy);
                        let _ = update_tx.send(UiUpdate::Action(AppAction::Navigate(Screen::Auth)));
                    }
                    Err(ClientError::TlsUntrusted {
                        fingerprint_sha256,
                        ..
                    }) => {
                        let _ = update_tx.send(UiUpdate::Action(AppAction::PromptTofu {
                            base_url,
                            fingerprint_sha256,
                            server_name: name,
                        }));
                    }
                    Err(e) => send_err(update_tx, e.to_string()),
                },
                Err(e) => send_err(update_tx, e.to_string()),
            }
        }
        BackendCommand::ConfirmTofu {
            base_url,
            fingerprint_sha256,
            server_name,
        } => {
            let Ok(url) = Url::parse(&base_url) else {
                send_err(update_tx, "Invalid server URL");
                return;
            };
            let policy = TlsTrustPolicy::PinnedSha256(fingerprint_sha256.clone());
            if let Some(store) = ctx.profiles.as_mut() {
                let mut profile = ServerProfile::new(
                    server_name.unwrap_or_else(|| base_url.clone()),
                    base_url.clone(),
                );
                profile.pinned_fingerprint_sha256 = Some(fingerprint_sha256);
                let id = store.add_profile(profile);
                let _ = store.set_active_profile(Some(id));
                let _ = store.save();
                let _ = update_tx.send(UiUpdate::Action(AppAction::SetProfiles {
                    profiles: store.profiles().to_vec(),
                    active_profile_id: store.active_profile_id(),
                }));
            }
            if let Ok(client) = GridHttpClient::new(url.clone(), policy.clone(), None) {
                ctx.http = Some(client);
                ctx.base_url = Some(url);
                ctx.tls_policy = Some(policy);
                let _ = update_tx.send(UiUpdate::Action(AppAction::Navigate(Screen::Auth)));
            }
        }
        BackendCommand::Login { username, password } => {
            let Some(http) = ctx.http.clone() else {
                send_err(update_tx, "No server connected");
                return;
            };
            let req = LoginRequest {
                username,
                password,
                device: DeviceInfoInput {
                    name: "Grid Desktop".to_string(),
                    platform: std::env::consts::OS.to_string(),
                },
            };
            match http.login(&req).await {
                Ok(resp) if resp.totp_required => {
                    if let Some(token) = resp.totp_challenge {
                        let _ = update_tx.send(UiUpdate::AuthRequiresTotp {
                            challenge_token: token,
                        });
                    }
                }
                Ok(resp) => {
                    if let (Some(tokens), Some(user)) = (resp.tokens, resp.user) {
                        complete_sign_in(ctx, update_tx, &http, tokens, user).await;
                    }
                }
                Err(e) => send_err(update_tx, e.to_string()),
            }
        }
        BackendCommand::Register {
            username,
            display_name,
            password,
            invite_code,
        } => {
            let Some(http) = ctx.http.clone() else {
                send_err(update_tx, "No server connected");
                return;
            };
            let req = RegisterRequest {
                username,
                display_name: Some(display_name),
                password,
                email: None,
                invite_code,
                device: DeviceInfoInput {
                    name: "Grid Desktop".to_string(),
                    platform: std::env::consts::OS.to_string(),
                },
            };
            match http.register(&req).await {
                Ok(resp) => {
                    if let Some(tokens) = resp.tokens {
                        let stored = StoredSessionTokens::from_auth_tokens(&tokens, Some(resp.user.id));
                        http.set_tokens(Some(stored)).await;
                        if let Ok(me) = http.get_me().await {
                            complete_sign_in(ctx, update_tx, &http, tokens, me).await;
                        }
                    } else {
                        send_err(update_tx, "Account created and awaiting admin approval");
                    }
                }
                Err(e) => send_err(update_tx, e.to_string()),
            }
        }
        BackendCommand::VerifyTotp {
            challenge_token,
            code,
        } => {
            let Some(http) = ctx.http.clone() else {
                send_err(update_tx, "No server connected");
                return;
            };
            let req = TotpVerifyRequest {
                challenge_token,
                code,
            };
            match http.totp_verify(&req).await {
                Ok(resp) => {
                    if let (Some(tokens), Some(user)) = (resp.tokens, resp.user) {
                        complete_sign_in(ctx, update_tx, &http, tokens, user).await;
                    }
                }
                Err(e) => send_err(update_tx, e.to_string()),
            }
        }
        BackendCommand::LoadChannelMessages { channel_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            if let Ok(page) = http.list_messages(channel_id, &PageQuery::default()).await {
                let _ = update_tx.send(UiUpdate::Action(AppAction::SetChannelMessages {
                    channel_id,
                    messages: page.items,
                    has_more_before: page.has_more,
                    replace: true,
                }));
            }
        }
        BackendCommand::SendMessage {
            channel_id,
            client_nonce,
            body,
            reply_to_id,
            thread_root_id,
            attachment_ids,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = CreateMessageRequest {
                body: Some(body),
                reply_to_id,
                thread_root_id,
                client_nonce: Some(client_nonce.clone()),
                attachment_ids,
                ..Default::default()
            };
            match http.create_message(channel_id, &req).await {
                Ok(_) => {
                    let _ = update_tx.send(UiUpdate::Action(AppAction::RemovePendingMessage {
                        channel_id,
                        client_nonce,
                    }));
                }
                Err(e) => {
                    let _ = update_tx.send(UiUpdate::Action(AppAction::MarkPendingMessageFailed {
                        channel_id,
                        client_nonce,
                        error: e.to_string(),
                    }));
                }
            }
        }
        BackendCommand::OpenThread {
            root_message_id, ..
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            if let Ok(thread) = http
                .get_thread(root_message_id, &PageQuery::default())
                .await
            {
                let _ = update_tx.send(UiUpdate::Action(AppAction::SetThreadReplies {
                    root_message_id,
                    root: Some(thread.root),
                    replies: thread.replies.items,
                    has_more: thread.replies.has_more,
                    replace: true,
                }));
            }
        }
        BackendCommand::ToggleReaction {
            message_id,
            emoji,
            remove,
            ..
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let res = if remove {
                http.remove_reaction(message_id, &emoji, None).await
            } else {
                http.add_reaction(message_id, &emoji).await
            };
            if let Err(e) = res {
                send_err(update_tx, e.to_string());
            }
        }
        BackendCommand::Search { query } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let msg_q = SearchMessagesQuery {
                q: query.clone(),
                ..Default::default()
            };
            let file_q = SearchFilesQuery {
                q: Some(query),
                ..Default::default()
            };
            let messages = http
                .search_messages(&msg_q)
                .await
                .map(|p| p.items)
                .unwrap_or_default();
            let files = http
                .search_files(&file_q)
                .await
                .map(|p| p.items)
                .unwrap_or_default();
            let _ = update_tx.send(UiUpdate::SearchResults { messages, files });
        }
        BackendCommand::Logout => {
            if let Some(ws) = ctx.ws_handle.take() {
                ws.shutdown();
            }
            ctx.ws_events_rx = None;
            if let Some(http) = ctx.http.as_ref() {
                let _ = http.logout().await;
            }
            let _ = update_tx.send(UiUpdate::Action(AppAction::SignedOut));
        }
    }
}

async fn complete_sign_in(
    ctx: &mut ActorContext,
    update_tx: &mpsc::Sender<UiUpdate>,
    http: &GridHttpClient,
    tokens: grid_proto::AuthTokens,
    user: grid_proto::models::UserProfile,
) {
    let stored = StoredSessionTokens::from_auth_tokens(&tokens, Some(user.id));
    http.set_tokens(Some(stored.clone())).await;

    if let (Some(secrets), Some(profile_id)) = (
        ctx.secrets.as_ref(),
        ctx.profiles.as_ref().and_then(|p| p.active_profile_id()),
    ) {
        let _ = secrets.save_tokens(profile_id, &stored);
    }

    let _ = update_tx.send(UiUpdate::Action(AppAction::SignedIn {
        user: user.clone(),
        session_id: tokens.session_id,
    }));

    if let (Ok(workspace), Ok(categories), Ok(channels), Ok(roles), Ok(users_page)) = (
        http.get_workspace().await,
        http.list_categories().await,
        http.list_channels().await,
        http.list_roles().await,
        http.list_users(&PageQuery::default()).await,
    ) {
        let _ = update_tx.send(UiUpdate::Action(AppAction::ApplyBootstrap {
            workspace,
            current_user: user,
            categories,
            channels,
            roles,
            users: users_page.items,
            read_states: Vec::new(),
        }));
    }

    if let (Some(base_url), Some(policy)) = (ctx.base_url.clone(), ctx.tls_policy.clone()) {
        if let Ok((handle, rx)) = spawn_ws_loop(base_url, policy, tokens.access_token, ctx.last_seq)
        {
            ctx.ws_handle = Some(handle);
            ctx.ws_events_rx = Some(rx);
            let _ = update_tx.send(UiUpdate::Action(AppAction::SetConnectionStatus(
                ConnectionStatus::Connecting,
            )));
        }
    }

    let _ = update_tx.send(UiUpdate::Action(AppAction::Navigate(Screen::Workspace)));
}

fn send_err(update_tx: &mpsc::Sender<UiUpdate>, msg: impl Into<String>) {
    let _ = update_tx.send(UiUpdate::Action(AppAction::SetError(Some(msg.into()))));
}
