#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod notify;
mod ui;

use app::{BackendCommand, ClientApp, UiUpdate};
use grid_client_core::error::ClientError;
use grid_client_core::net::http::{GridHttpClient, TokenRefreshHook};
use grid_client_core::net::mdns::MdnsBrowser;
use grid_client_core::net::tls::TlsTrustPolicy;
use grid_client_core::net::ws::{WsClientHandle, WsEvent, spawn_ws_loop};
use grid_client_core::state::{
    AppAction, ConnectionStatus, Screen, UploadItem, UploadItemStatus,
};
use grid_client_core::store::profiles::{ProfileStore, ServerProfile, UiPrefs};
use grid_client_core::store::secrets::{FileSecretStore, SecretStore, StoredSessionTokens};
use grid_proto::models::{
    AuditLogQuery, CreateCategoryRequest, CreateChannelRequest, CreateDmRequest,
    CreateInviteRequest, CreateMessageRequest, CreateRoleRequest, DeviceInfoInput, LoginRequest,
    ModerationRequest, RegisterRequest, RegistrationMode, SearchFilesQuery, SearchMessagesQuery,
    TotpDisableRequest, TotpEnableRequest, TotpVerifyRequest, UpdateChannelRequest,
    UpdateMeRequest, UpdateMessageRequest, UpdateReadStateRequest, UpdateWorkspaceRequest,
    WorkspaceSettingsDto,
};
use grid_proto::pagination::PageQuery;
use grid_proto::{ChannelId, UserId};
use rune::{AppSpec, Waker};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use tokio::sync::mpsc as tokio_mpsc;
use url::Url;
use uuid::Uuid;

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

    let mut spec = AppSpec::new("Grid", (1280.0, 820.0), init_client_app, ui::view);
    spec.setup = Some(|s: &mut ClientApp, waker| s.set_waker(waker));
    spec.poll = Some(|s: &mut ClientApp, _, _| s.poll_updates());
    rune::App::new(spec)
        .titlebar(rune::Titlebar::new(42.0).own_frame(true))
        .chrome(rune::Chrome {
            full_size_content: true,
            traffic_lights: if cfg!(target_os = "macos") {
                Some((16.0, 15.0))
            } else {
                None
            },
            drag_regions: true,
        })
        .run();
}

struct ActorContext {
    waker: Option<Waker>,
    profiles: Option<ProfileStore>,
    secrets: Option<Arc<FileSecretStore>>,
    ui_prefs: UiPrefs,
    http: Option<GridHttpClient>,
    base_url: Option<Url>,
    tls_policy: Option<TlsTrustPolicy>,
    ws_handle: Arc<Mutex<Option<WsClientHandle>>>,
    ws_events_rx: Option<tokio_mpsc::Receiver<WsEvent>>,
    last_seq: Option<i64>,
    current_user_id: Option<UserId>,
    active_channel_id: Option<ChannelId>,
}

impl ActorContext {
    fn new() -> Self {
        Self {
            waker: None,
            profiles: None,
            secrets: None,
            ui_prefs: UiPrefs::default(),
            http: None,
            base_url: None,
            tls_policy: None,
            ws_handle: Arc::new(Mutex::new(None)),
            ws_events_rx: None,
            last_seq: None,
            current_user_id: None,
            active_channel_id: None,
        }
    }

    fn push(&self, update_tx: &mpsc::Sender<UiUpdate>, update: UiUpdate) {
        let _ = update_tx.send(update);
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    fn active_profile_id(&self) -> Option<Uuid> {
        self.profiles.as_ref().and_then(|p| p.active_profile_id())
    }
}

fn build_http_client(
    ctx: &ActorContext,
    profile_id: Option<Uuid>,
    url: Url,
    policy: TlsTrustPolicy,
    initial_tokens: Option<StoredSessionTokens>,
) -> grid_client_core::error::Result<GridHttpClient> {
    let client = GridHttpClient::new(url, policy, initial_tokens)?;
    let secrets = ctx.secrets.clone();
    let ws_handle = Arc::clone(&ctx.ws_handle);

    let hook: TokenRefreshHook = Arc::new(move |maybe_tokens| {
        if let (Some(store), Some(pid)) = (&secrets, profile_id) {
            match maybe_tokens {
                Some(tokens) => {
                    let _ = store.save_tokens(pid, tokens);
                }
                None => {
                    let _ = store.delete_tokens(pid);
                }
            }
        }
        if let Some(tokens) = maybe_tokens {
            if let Ok(guard) = ws_handle.lock() {
                if let Some(ws) = guard.as_ref() {
                    ws.update_access_token(&tokens.access_token);
                }
            }
        }
    });

    Ok(client.with_token_hook(hook))
}

async fn teardown_active_session(
    ctx: &mut ActorContext,
    update_tx: &mpsc::Sender<UiUpdate>,
    navigate_to: Option<Screen>,
    keep_server: bool,
) {
    if let Ok(mut guard) = ctx.ws_handle.lock() {
        if let Some(ws) = guard.take() {
            ws.shutdown();
        }
    }
    ctx.ws_events_rx = None;
    ctx.last_seq = None;
    ctx.current_user_id = None;
    ctx.active_channel_id = None;

    if keep_server {
        if let Some(http) = &ctx.http {
            http.set_tokens(None).await;
        }
    } else {
        // Drop the previous HTTP client without calling `set_tokens(None)` so switching
        // servers/profiles never deletes the previous profile's persisted tokens.
        let _ = ctx.http.take();
        ctx.base_url = None;
        ctx.tls_policy = None;
    }

    ctx.push(update_tx, UiUpdate::Action(AppAction::SignedOut));
    if let Some(screen) = navigate_to {
        ctx.push(update_tx, UiUpdate::Action(AppAction::Navigate(screen)));
    }
}

async fn backend_actor_loop(
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<BackendCommand>,
    update_tx: mpsc::Sender<UiUpdate>,
) {
    let mut ctx = ActorContext::new();

    if let Ok(path) = ProfileStore::default_path() {
        if let Ok(store) = ProfileStore::load(path) {
            ctx.ui_prefs = store.ui_prefs().clone();
            ctx.push(&update_tx, UiUpdate::UiPrefsLoaded(ctx.ui_prefs.clone()));
            ctx.push(
                &update_tx,
                UiUpdate::Action(AppAction::SetProfiles {
                    profiles: store.profiles().to_vec(),
                    active_profile_id: store.active_profile_id(),
                }),
            );
            ctx.profiles = Some(store);
        }
    }
    if let Ok(path) = FileSecretStore::default_path() {
        ctx.secrets = Some(Arc::new(FileSecretStore::new(path)));
    }

    // Silent session restore if the active profile has saved tokens.
    if let (Some(store), Some(secrets)) = (&ctx.profiles, &ctx.secrets) {
        if let Some(profile_id) = store.active_profile_id() {
            if secrets.load_tokens(profile_id).ok().flatten().is_some() {
                handle_command(&mut ctx, &update_tx, BackendCommand::SelectProfile { profile_id })
                    .await;
            }
        }
    }

    // Keep MdnsBrowser alive for the full lifetime of the actor loop.
    let _mdns_browser = MdnsBrowser::start().ok();
    let mut mdns_rx = _mdns_browser.as_ref().map(|b| b.subscribe());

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
                if let WsEvent::Connected { user_id, current_seq, .. } = &ws_ev {
                    ctx.last_seq = Some(*current_seq);
                    ctx.current_user_id = Some(*user_id);
                }
                if let WsEvent::Frame(frame) = &ws_ev {
                    if let grid_proto::ws::ServerFrame::MessageCreated { message, .. } = frame {
                        let should_notify = ctx.ui_prefs.notifications_enabled
                            && Some(message.author_id) != ctx.current_user_id
                            && Some(message.channel_id) != ctx.active_channel_id;
                        if should_notify {
                            if let Some(body) = &message.body {
                                notify::send_toast("New Grid message", body);
                            }
                        }
                    }
                }
                ctx.push(&update_tx, UiUpdate::Action(AppAction::Ws(ws_ev)));
            }
            Ok(()) = async {
                match mdns_rx.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(rx) = mdns_rx.as_ref() {
                    let servers = rx.borrow().clone();
                    ctx.push(&update_tx, UiUpdate::Action(AppAction::SetDiscoveredServers(servers)));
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
        BackendCommand::SetWaker(waker) => {
            ctx.waker = Some(waker);
        }
        BackendCommand::SavePrefs(prefs) => {
            ctx.ui_prefs = prefs.clone();
            if let Some(store) = ctx.profiles.as_mut() {
                *store.ui_prefs_mut() = prefs;
                if let Err(e) = store.save() {
                    send_err(ctx, update_tx, e.to_string());
                }
            }
        }
        BackendCommand::SelectProfile { profile_id } => {
            teardown_active_session(ctx, update_tx, Some(Screen::ServerPicker), false).await;
            let profile = if let Some(store) = ctx.profiles.as_mut() {
                if let Err(e) = store.set_active_profile(Some(profile_id)) {
                    send_err(ctx, update_tx, e.to_string());
                    return;
                }
                let _ = store.save();
                store.get(profile_id).cloned()
            } else {
                None
            };
            let Some(profile) = profile else {
                send_err(ctx, update_tx, "Selected server profile not found");
                return;
            };
            let Ok(url) = profile.parse_base_url() else {
                send_err(ctx, update_tx, "Invalid profile server URL");
                return;
            };
            let policy = if let Some(fp) = profile.pinned_fingerprint_sha256.clone() {
                TlsTrustPolicy::PinnedSha256(fp)
            } else if let Some(pem) = profile.local_ca_pem.clone() {
                TlsTrustPolicy::LocalCaPem(pem)
            } else {
                TlsTrustPolicy::PromptOnFirstUse
            };
            let stored_tokens = ctx
                .secrets
                .as_ref()
                .and_then(|s| s.load_tokens(profile_id).ok().flatten());
            let http = match build_http_client(
                ctx,
                Some(profile_id),
                url.clone(),
                policy.clone(),
                stored_tokens.clone(),
            ) {
                Ok(c) => c,
                Err(e) => {
                    send_err(ctx, update_tx, e.to_string());
                    return;
                }
            };
            ctx.base_url = Some(url);
            ctx.tls_policy = Some(policy);
            ctx.http = Some(http.clone());

            if let Some(tokens) = stored_tokens {
                match http.get_me().await {
                    Ok(user) => {
                        let current_tokens = http.tokens().await.unwrap_or(tokens);
                        let expires_in_secs = current_tokens
                            .access_expires_at
                            .and_then(|exp| {
                                u64::try_from(
                                    (exp - time::OffsetDateTime::now_utc())
                                        .whole_seconds()
                                        .max(0),
                                )
                                .ok()
                            })
                            .unwrap_or(900);
                        let auth_tokens = grid_proto::AuthTokens {
                            access_token: current_tokens.access_token,
                            refresh_token: current_tokens.refresh_token,
                            expires_in_secs,
                            session_id: current_tokens.session_id,
                            device_id: current_tokens.device_id,
                        };
                        complete_sign_in(ctx, update_tx, &http, auth_tokens, user).await;
                        return;
                    }
                    Err(ClientError::AuthRequired) => {
                        http.set_tokens(None).await;
                        ctx.push(update_tx, UiUpdate::Action(AppAction::Navigate(Screen::Auth)));
                        return;
                    }
                    Err(ClientError::TlsUntrusted {
                        fingerprint_sha256, ..
                    }) => {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::PromptTofu {
                                base_url: profile.base_url,
                                fingerprint_sha256,
                                server_name: Some(profile.name),
                                is_mismatch: false,
                            }),
                        );
                        return;
                    }
                    Err(ClientError::TlsFingerprintMismatch { actual, .. }) => {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::PromptTofu {
                                base_url: profile.base_url,
                                fingerprint_sha256: actual,
                                server_name: Some(profile.name),
                                is_mismatch: true,
                            }),
                        );
                        return;
                    }
                    Err(e) => {
                        send_err(ctx, update_tx, e.to_string());
                        return;
                    }
                }
            } else {
                match http.get_server_info().await {
                    Ok(info) => {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::SetServerInfo(Some(info))),
                        );
                        ctx.push(update_tx, UiUpdate::Action(AppAction::Navigate(Screen::Auth)));
                        return;
                    }
                    Err(ClientError::TlsUntrusted {
                        fingerprint_sha256, ..
                    }) => {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::PromptTofu {
                                base_url: profile.base_url,
                                fingerprint_sha256,
                                server_name: Some(profile.name),
                                is_mismatch: false,
                            }),
                        );
                        return;
                    }
                    Err(ClientError::TlsFingerprintMismatch { actual, .. }) => {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::PromptTofu {
                                base_url: profile.base_url,
                                fingerprint_sha256: actual,
                                server_name: Some(profile.name),
                                is_mismatch: true,
                            }),
                        );
                        return;
                    }
                    Err(e) => {
                        send_err(ctx, update_tx, e.to_string());
                        return;
                    }
                }
            }
        }
        BackendCommand::RemoveProfile { profile_id } => {
            if let Some(secrets) = &ctx.secrets {
                let _ = secrets.delete_tokens(profile_id);
            }
            let profile_snapshot = if let Some(store) = ctx.profiles.as_mut() {
                store.remove_profile(profile_id);
                let _ = store.save();
                Some((store.profiles().to_vec(), store.active_profile_id()))
            } else {
                None
            };
            if let Some((profiles, active_profile_id)) = profile_snapshot {
                ctx.push(
                    update_tx,
                    UiUpdate::Action(AppAction::SetProfiles {
                        profiles,
                        active_profile_id,
                    }),
                );
            }
        }
        BackendCommand::ConnectServer {
            base_url,
            name,
            pinned_fingerprint,
        } => {
            teardown_active_session(ctx, update_tx, Some(Screen::ServerPicker), false).await;
            let Ok(url) = Url::parse(&base_url) else {
                send_err(ctx, update_tx, "Invalid server URL");
                return;
            };
            let (matched_profile_id, profiles_snapshot) = if let Some(store) = ctx.profiles.as_mut()
            {
                let matched = store
                    .profiles()
                    .iter()
                    .find(|p| p.base_url == base_url)
                    .map(|p| p.id);
                let _ = store.set_active_profile(matched);
                let _ = store.save();
                (
                    matched,
                    Some((store.profiles().to_vec(), store.active_profile_id())),
                )
            } else {
                (None, None)
            };
            if let Some((profiles, active_profile_id)) = profiles_snapshot {
                ctx.push(
                    update_tx,
                    UiUpdate::Action(AppAction::SetProfiles {
                        profiles,
                        active_profile_id,
                    }),
                );
            }
            let policy = match pinned_fingerprint {
                Some(fp) => TlsTrustPolicy::PinnedSha256(fp),
                None => TlsTrustPolicy::PromptOnFirstUse,
            };
            match build_http_client(ctx, matched_profile_id, url.clone(), policy.clone(), None) {
                Ok(client) => match client.get_server_info().await {
                    Ok(info) => {
                        ctx.http = Some(client);
                        ctx.base_url = Some(url);
                        ctx.tls_policy = Some(policy);
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::SetServerInfo(Some(info))),
                        );
                        ctx.push(update_tx, UiUpdate::Action(AppAction::Navigate(Screen::Auth)));
                    }
                    Err(ClientError::TlsUntrusted {
                        fingerprint_sha256, ..
                    }) => {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::PromptTofu {
                                base_url,
                                fingerprint_sha256,
                                server_name: name,
                                is_mismatch: false,
                            }),
                        );
                    }
                    Err(ClientError::TlsFingerprintMismatch { actual, .. }) => {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::PromptTofu {
                                base_url,
                                fingerprint_sha256: actual,
                                server_name: name,
                                is_mismatch: true,
                            }),
                        );
                    }
                    Err(e) => send_err(ctx, update_tx, e.to_string()),
                },
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::ConfirmTofu {
            base_url,
            fingerprint_sha256,
            server_name,
        } => {
            teardown_active_session(ctx, update_tx, Some(Screen::ServerPicker), false).await;
            let Ok(url) = Url::parse(&base_url) else {
                send_err(ctx, update_tx, "Invalid server URL");
                return;
            };
            let policy = TlsTrustPolicy::PinnedSha256(fingerprint_sha256.clone());
            let probe = match GridHttpClient::new(url.clone(), policy.clone(), None) {
                Ok(c) => c,
                Err(e) => {
                    send_err(ctx, update_tx, e.to_string());
                    return;
                }
            };
            if let Err(e) = probe.get_server_info().await {
                send_err(ctx, update_tx, format!("TLS verification failed: {e}"));
                return;
            }

            let (profile_id, profiles_snapshot) = if let Some(store) = ctx.profiles.as_mut() {
                let existing_id = store
                    .profiles()
                    .iter()
                    .find(|p| p.base_url == base_url)
                    .map(|p| p.id);
                let id = if let Some(id) = existing_id {
                    if let Some(existing) = store.get_mut(id) {
                        existing.pinned_fingerprint_sha256 = Some(fingerprint_sha256);
                        if let Some(name) = server_name {
                            existing.name = name;
                        }
                    }
                    id
                } else {
                    let mut profile = ServerProfile::new(
                        server_name.unwrap_or_else(|| base_url.clone()),
                        base_url.clone(),
                    );
                    profile.pinned_fingerprint_sha256 = Some(fingerprint_sha256);
                    store.add_profile(profile)
                };
                let _ = store.set_active_profile(Some(id));
                let _ = store.save();
                (
                    Some(id),
                    Some((store.profiles().to_vec(), store.active_profile_id())),
                )
            } else {
                (None, None)
            };
            if let Some((profiles, active_profile_id)) = profiles_snapshot {
                ctx.push(
                    update_tx,
                    UiUpdate::Action(AppAction::SetProfiles {
                        profiles,
                        active_profile_id,
                    }),
                );
            }

            let client = match build_http_client(ctx, profile_id, url.clone(), policy.clone(), None)
            {
                Ok(c) => c,
                Err(e) => {
                    send_err(ctx, update_tx, e.to_string());
                    return;
                }
            };
            ctx.http = Some(client);
            ctx.base_url = Some(url);
            ctx.tls_policy = Some(policy);
            ctx.push(update_tx, UiUpdate::Action(AppAction::Navigate(Screen::Auth)));
        }
        BackendCommand::Login { username, password } => {
            let Some(http) = ctx.http.clone() else {
                send_err(ctx, update_tx, "No server connected");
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
                        ctx.push(
                            update_tx,
                            UiUpdate::AuthRequiresTotp {
                                challenge_token: token,
                            },
                        );
                    } else {
                        send_err(ctx, update_tx, "Missing TOTP challenge token");
                    }
                }
                Ok(resp) => {
                    if let (Some(tokens), Some(user)) = (resp.tokens, resp.user) {
                        complete_sign_in(ctx, update_tx, &http, tokens, user).await;
                    } else {
                        send_err(ctx, update_tx, "Login response missing session tokens");
                    }
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::Register {
            username,
            display_name,
            password,
            invite_code,
        } => {
            let Some(http) = ctx.http.clone() else {
                send_err(ctx, update_tx, "No server connected");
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
                        let stored =
                            StoredSessionTokens::from_auth_tokens(&tokens, Some(resp.user.id));
                        http.set_tokens(Some(stored)).await;
                        match http.get_me().await {
                            Ok(me) => complete_sign_in(ctx, update_tx, &http, tokens, me).await,
                            Err(e) => send_err(ctx, update_tx, e.to_string()),
                        }
                    } else {
                        ctx.push(update_tx, UiUpdate::RegistrationAwaitingApproval);
                    }
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::VerifyTotp {
            challenge_token,
            code,
        } => {
            let Some(http) = ctx.http.clone() else {
                send_err(ctx, update_tx, "No server connected");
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
                    } else {
                        send_err(ctx, update_tx, "TOTP verification missing session tokens");
                    }
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::LoadChannelMessages { channel_id } => {
            ctx.active_channel_id = Some(channel_id);
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.list_messages(channel_id, &PageQuery::default()).await {
                Ok(page) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::SetChannelMessages {
                            channel_id,
                            messages: page.items,
                            has_more_before: page.has_more,
                            replace: true,
                        }),
                    );
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::LoadOlderMessages { channel_id, before } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            ctx.push(
                update_tx,
                UiUpdate::Action(AppAction::SetLoadingOlder {
                    channel_id,
                    loading: true,
                }),
            );
            let q = PageQuery {
                before: Some(before.as_uuid()),
                after: None,
                limit: Some(50),
            };
            match http.list_messages(channel_id, &q).await {
                Ok(page) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::SetChannelMessages {
                            channel_id,
                            messages: page.items,
                            has_more_before: page.has_more,
                            replace: false,
                        }),
                    );
                }
                Err(e) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::SetLoadingOlder {
                            channel_id,
                            loading: false,
                        }),
                    );
                    send_err(ctx, update_tx, e.to_string());
                }
            }
        }
        BackendCommand::MarkRead {
            channel_id,
            message_id,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = UpdateReadStateRequest {
                last_read_message_id: message_id,
                thread_root_id: None,
            };
            let _ = http.update_read_state(channel_id, &req).await;
        }
        BackendCommand::LoadPins { channel_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.list_pins(channel_id).await {
                Ok(pins) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::SetChannelPins { channel_id, pins }),
                    );
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::UploadFile { channel_id, path } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment")
                .to_string();
            let total_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let local_id = Uuid::now_v7();
            ctx.push(
                update_tx,
                UiUpdate::Action(AppAction::QueueUpload(UploadItem {
                    local_id,
                    session_id: None,
                    channel_id,
                    filename: filename.clone(),
                    total_bytes,
                    bytes_uploaded: 0,
                    status: UploadItemStatus::Uploading,
                })),
            );
            let tx_prog = update_tx.clone();
            let waker = ctx.waker.clone();
            match http
                .upload_file_chunked(Some(channel_id), &filename, &path, None, None, move |p| {
                    let _ = tx_prog.send(UiUpdate::Action(AppAction::UpdateUploadProgress {
                        local_id,
                        session_id: Some(p.session_id),
                        bytes_uploaded: p.bytes_uploaded,
                        total_bytes: p.total_bytes,
                    }));
                    if let Some(w) = &waker {
                        w();
                    }
                })
                .await
            {
                Ok(att) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::CompleteUpload {
                            local_id,
                            attachment_id: att.id,
                        }),
                    );
                    ctx.push(update_tx, UiUpdate::Action(AppAction::RemoveUpload(local_id)));
                    ctx.push(update_tx, UiUpdate::AttachmentStaged(att));
                }
                Err(e) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::FailUpload {
                            local_id,
                            error: e.to_string(),
                        }),
                    );
                    send_err(ctx, update_tx, e.to_string());
                }
            }
        }
        BackendCommand::EditMessage {
            channel_id: _,
            message_id,
            body,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = UpdateMessageRequest {
                body: Some(body),
                ..Default::default()
            };
            match http.update_message(message_id, &req).await {
                Ok(msg) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::UpdateMessageLocal(msg)),
                    );
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::DeleteMessage {
            channel_id,
            message_id,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.delete_message(message_id).await {
                Ok(()) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::RemoveMessageLocal {
                            channel_id,
                            message_id,
                        }),
                    );
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::PinMessage {
            channel_id,
            message_id,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.pin_message(channel_id, message_id).await {
                Ok(_) => {
                    if let Ok(pins) = http.list_pins(channel_id).await {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::SetChannelPins { channel_id, pins }),
                        );
                    }
                    ctx.push(update_tx, UiUpdate::Info("Message pinned.".to_string()));
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::UnpinMessage {
            channel_id,
            message_id,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.unpin_message(channel_id, message_id).await {
                Ok(()) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::RemovePinLocal {
                            channel_id,
                            message_id,
                        }),
                    );
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::DownloadAttachment {
            attachment_id,
            save_path,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.get_attachment(attachment_id).await {
                Ok(bytes) => {
                    if let Err(e) = std::fs::write(&save_path, &bytes) {
                        send_err(ctx, update_tx, format!("Failed to save file: {e}"));
                    } else {
                        ctx.push(
                            update_tx,
                            UiUpdate::Info(format!("Saved to {}", save_path.display())),
                        );
                    }
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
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
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::RemovePendingMessage {
                            channel_id,
                            client_nonce,
                        }),
                    );
                }
                Err(e) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::MarkPendingMessageFailed {
                            channel_id,
                            client_nonce,
                            error: e.to_string(),
                        }),
                    );
                }
            }
        }
        BackendCommand::OpenThread { root_message_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http
                .get_thread(root_message_id, &PageQuery::default())
                .await
            {
                Ok(thread) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::SetThreadReplies {
                            root_message_id,
                            root: Some(thread.root),
                            replies: thread.replies.items,
                            has_more: thread.replies.has_more,
                            replace: true,
                        }),
                    );
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::ToggleReaction {
            message_id,
            emoji,
            remove,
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
                send_err(ctx, update_tx, e.to_string());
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
            match (
                http.search_messages(&msg_q).await,
                http.search_files(&file_q).await,
            ) {
                (Ok(msgs), Ok(files)) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::SearchResults {
                            messages: msgs.items,
                            files: files.items,
                        },
                    );
                }
                (Err(e), _) | (_, Err(e)) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::CreateChannel {
            name,
            kind,
            category_id,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = CreateChannelRequest {
                category_id,
                kind,
                slug: None,
                name,
                topic: None,
                position: None,
                slowmode_secs: None,
                member_ids: Vec::new(),
            };
            match http.create_channel(&req).await {
                Ok(_) => match http.list_channels().await {
                    Ok(channels) => {
                        ctx.push(update_tx, UiUpdate::Action(AppAction::SetChannels(channels)));
                    }
                    Err(e) => send_err(ctx, update_tx, e.to_string()),
                },
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::CreateCategory { name } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = CreateCategoryRequest {
                name,
                position: None,
            };
            match http.create_category(&req).await {
                Ok(_) => match http.list_categories().await {
                    Ok(categories) => {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::SetCategories(categories)),
                        );
                    }
                    Err(e) => send_err(ctx, update_tx, e.to_string()),
                },
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::UpdateChannel {
            channel_id,
            name,
            topic,
            slowmode_secs,
            archived,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = UpdateChannelRequest {
                name,
                topic,
                slowmode_secs,
                archived,
                ..Default::default()
            };
            match http.update_channel(channel_id, &req).await {
                Ok(ch) => {
                    ctx.push(update_tx, UiUpdate::Action(AppAction::UpsertChannel(ch)));
                    ctx.push(update_tx, UiUpdate::Action(AppAction::SetActiveModal(None)));
                    ctx.push(update_tx, UiUpdate::Info("Channel updated.".to_string()));
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::DeleteChannel { channel_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.delete_channel(channel_id).await {
                Ok(()) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::RemoveChannel(channel_id)),
                    );
                    ctx.push(update_tx, UiUpdate::Action(AppAction::SetActiveModal(None)));
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::StartDm { user_ids } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = CreateDmRequest {
                recipient_ids: user_ids,
                name: None,
            };
            match http.create_dm(&req).await {
                Ok(dm) => {
                    if let Ok(channels) = http.list_channels().await {
                        ctx.push(update_tx, UiUpdate::Action(AppAction::SetChannels(channels)));
                    }
                    ctx.active_channel_id = Some(dm.id);
                    ctx.push(update_tx, UiUpdate::Action(AppAction::SelectChannel(dm.id)));
                    ctx.push(update_tx, UiUpdate::Action(AppAction::SetRightDrawer(None)));
                    if let Ok(page) = http.list_messages(dm.id, &PageQuery::default()).await {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::SetChannelMessages {
                                channel_id: dm.id,
                                messages: page.items,
                                has_more_before: page.has_more,
                                replace: true,
                            }),
                        );
                    }
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::CreateRole { name, permissions } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = CreateRoleRequest {
                name,
                color: None,
                position: None,
                permissions,
            };
            match http.create_role(&req).await {
                Ok(role) => {
                    ctx.push(update_tx, UiUpdate::Action(AppAction::UpsertRole(role)));
                    ctx.push(update_tx, UiUpdate::Info("Role created.".to_string()));
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::DeleteRole { role_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.delete_role(role_id).await {
                Ok(()) => {
                    ctx.push(update_tx, UiUpdate::Action(AppAction::RemoveRole(role_id)));
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::KickUser { user_id, reason } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = ModerationRequest {
                reason,
                expires_at: None,
            };
            match http.kick_user(user_id, Some(&req)).await {
                Ok(_) => ctx.push(update_tx, UiUpdate::Info("User kicked.".to_string())),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::BanUser { user_id, reason } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = ModerationRequest {
                reason,
                expires_at: None,
            };
            match http.ban_user(user_id, Some(&req)).await {
                Ok(_) => ctx.push(update_tx, UiUpdate::Info("User banned.".to_string())),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::UnbanUser { user_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.unban_user(user_id).await {
                Ok(_) => ctx.push(update_tx, UiUpdate::Info("User unbanned.".to_string())),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::TimeoutUser {
            user_id,
            duration_secs,
            reason,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let expires_at =
                time::OffsetDateTime::now_utc() + time::Duration::seconds(duration_secs);
            let req = ModerationRequest {
                reason,
                expires_at: Some(expires_at),
            };
            match http.timeout_user(user_id, &req).await {
                Ok(_) => ctx.push(update_tx, UiUpdate::Info("User timed out.".to_string())),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::CreateInvite => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.create_invite(&CreateInviteRequest::default()).await {
                Ok(_) => match http.list_invites().await {
                    Ok(invites) => ctx.push(update_tx, UiUpdate::InvitesLoaded(invites)),
                    Err(e) => send_err(ctx, update_tx, e.to_string()),
                },
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::RevokeInvite { invite_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.revoke_invite(invite_id).await {
                Ok(()) => match http.list_invites().await {
                    Ok(invites) => ctx.push(update_tx, UiUpdate::InvitesLoaded(invites)),
                    Err(e) => send_err(ctx, update_tx, e.to_string()),
                },
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::ApprovePendingUser { user_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.approve_pending_user(user_id).await {
                Ok(_) => match http.list_pending_users().await {
                    Ok(pending) => ctx.push(update_tx, UiUpdate::PendingUsersLoaded(pending)),
                    Err(e) => send_err(ctx, update_tx, e.to_string()),
                },
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::RejectPendingUser { user_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.reject_pending_user(user_id).await {
                Ok(_) => match http.list_pending_users().await {
                    Ok(pending) => ctx.push(update_tx, UiUpdate::PendingUsersLoaded(pending)),
                    Err(e) => send_err(ctx, update_tx, e.to_string()),
                },
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::UpdateWorkspaceSettings {
            name,
            registration_mode,
            max_upload_bytes,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = UpdateWorkspaceRequest {
                name: Some(name),
                registration_mode: Some(registration_mode),
                max_upload_bytes,
                ..Default::default()
            };
            match http.update_workspace(&req).await {
                Ok(ws) => {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::UpdateWorkspaceSettings(ws)),
                    );
                    ctx.push(
                        update_tx,
                        UiUpdate::Info("Workspace settings updated.".to_string()),
                    );
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::UpdateProfile {
            display_name,
            status_mode,
            custom_status,
        } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let req = UpdateMeRequest {
                display_name,
                email: None,
                status_mode,
                custom_status,
                status_expires_at: None,
            };
            match http.update_me(&req).await {
                Ok(profile) => {
                    ctx.push(update_tx, UiUpdate::Action(AppAction::UpdateCurrentUser(profile)));
                    ctx.push(update_tx, UiUpdate::Info("Profile updated.".to_string()));
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::TotpSetup => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.totp_setup().await {
                Ok(res) => ctx.push(
                    update_tx,
                    UiUpdate::TotpSetupReady {
                        secret_base32: res.secret_base32,
                    },
                ),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::TotpEnable { code } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.totp_enable(&TotpEnableRequest { code }).await {
                Ok(_) => {
                    if let Ok(profile) = http.get_me().await {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::UpdateCurrentUser(profile)),
                        );
                    }
                    ctx.push(update_tx, UiUpdate::Info("2FA enabled.".to_string()));
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::TotpDisable { code, password } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.totp_disable(&TotpDisableRequest { code, password }).await {
                Ok(()) => {
                    if let Ok(profile) = http.get_me().await {
                        ctx.push(
                            update_tx,
                            UiUpdate::Action(AppAction::UpdateCurrentUser(profile)),
                        );
                    }
                    ctx.push(update_tx, UiUpdate::Info("2FA disabled.".to_string()));
                }
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::LoadSessions => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.list_sessions().await {
                Ok(sessions) => ctx.push(update_tx, UiUpdate::SessionsLoaded(sessions)),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::RevokeSession { session_id } => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.revoke_session(session_id).await {
                Ok(()) => match http.list_sessions().await {
                    Ok(sessions) => ctx.push(update_tx, UiUpdate::SessionsLoaded(sessions)),
                    Err(e) => send_err(ctx, update_tx, e.to_string()),
                },
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::LoadAdminData => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.list_invites().await {
                Ok(invites) => ctx.push(update_tx, UiUpdate::InvitesLoaded(invites)),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
            match http.list_pending_users().await {
                Ok(pending) => ctx.push(update_tx, UiUpdate::PendingUsersLoaded(pending)),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
            let audit_q = AuditLogQuery {
                actor_id: None,
                action: None,
                target_type: None,
                before: None,
                after: None,
                limit: Some(50),
            };
            if let Ok(page) = http.list_audit_logs(&audit_q).await {
                ctx.push(update_tx, UiUpdate::AuditLogsLoaded(page.items));
            }
            if let Ok(stats) = http.get_storage_stats().await {
                ctx.push(update_tx, UiUpdate::StorageStatsLoaded(stats));
            }
        }
        BackendCommand::LoadAuditLogs => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            let audit_q = AuditLogQuery {
                actor_id: None,
                action: None,
                target_type: None,
                before: None,
                after: None,
                limit: Some(50),
            };
            match http.list_audit_logs(&audit_q).await {
                Ok(page) => ctx.push(update_tx, UiUpdate::AuditLogsLoaded(page.items)),
                Err(e) => send_err(ctx, update_tx, e.to_string()),
            }
        }
        BackendCommand::LoadStorageStats => {
            let Some(http) = ctx.http.clone() else {
                return;
            };
            match http.get_storage_stats().await {
                Ok(stats) => ctx.push(update_tx, UiUpdate::StorageStatsLoaded(stats)),
                Err(e) => {
                    ctx.push(update_tx, UiUpdate::StorageStatsError(e.to_string()));
                    send_err(ctx, update_tx, e.to_string());
                }
            }
        }
        BackendCommand::Logout => {
            if let (Some(secrets), Some(profile_id)) = (&ctx.secrets, ctx.active_profile_id()) {
                let _ = secrets.delete_tokens(profile_id);
            }
            if let Some(http) = ctx.http.as_ref() {
                let _ = http.logout().await;
            }
            teardown_active_session(ctx, update_tx, None, true).await;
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

    if let (Some(secrets), Some(profile_id)) = (&ctx.secrets, ctx.active_profile_id()) {
        let _ = secrets.save_tokens(profile_id, &stored);
    }

    ctx.current_user_id = Some(user.id);
    ctx.push(
        update_tx,
        UiUpdate::Action(AppAction::SignedIn {
            user: user.clone(),
            session_id: tokens.session_id,
        }),
    );

    let page_query = PageQuery::default();
    let workspace_fut = http.get_workspace();
    let categories_fut = http.list_categories();
    let channels_fut = http.list_channels();
    let roles_fut = http.list_roles();
    let users_fut = http.list_users(&page_query);

    let (workspace_res, categories_res, channels_res, roles_res, users_res) = tokio::join!(
        workspace_fut,
        categories_fut,
        channels_fut,
        roles_fut,
        users_fut
    );

    match (categories_res, channels_res, users_res) {
        (Ok(categories), Ok(mut channels), Ok(users_page)) => {
            channels.sort_by_key(|c| (c.position, c.id));
            let first_channel_id = channels.first().map(|c| c.id);
            ctx.active_channel_id = first_channel_id;

            let workspace = match workspace_res {
                Ok(ws) => ws,
                Err(_) => {
                    let ws_name = http
                        .get_server_info()
                        .await
                        .map(|info| info.workspace_name)
                        .unwrap_or_else(|_| "Grid Workspace".to_string());
                    WorkspaceSettingsDto {
                        name: ws_name,
                        description: None,
                        icon_attachment_id: None,
                        registration_mode: RegistrationMode::InviteOnly,
                        max_upload_bytes: 25 * 1024 * 1024,
                        global_storage_quota_bytes: None,
                        retention_days: None,
                        dm_retention_days: None,
                        audit_retention_days: None,
                        updated_at: time::OffsetDateTime::now_utc(),
                    }
                }
            };
            let roles = roles_res.unwrap_or_default();

            ctx.push(
                update_tx,
                UiUpdate::Action(AppAction::ApplyBootstrap {
                    workspace,
                    current_user: user,
                    categories,
                    channels,
                    roles,
                    users: users_page.items,
                    read_states: Vec::new(),
                }),
            );

            if let Some(cid) = first_channel_id {
                if let Ok(page) = http.list_messages(cid, &PageQuery::default()).await {
                    ctx.push(
                        update_tx,
                        UiUpdate::Action(AppAction::SetChannelMessages {
                            channel_id: cid,
                            messages: page.items,
                            has_more_before: page.has_more,
                            replace: true,
                        }),
                    );
                }
            }
        }
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            send_err(ctx, update_tx, format!("Workspace bootstrap failed: {e}"));
        }
    }

    if let (Some(base_url), Some(policy)) = (ctx.base_url.clone(), ctx.tls_policy.clone()) {
        match spawn_ws_loop(base_url, policy, tokens.access_token, ctx.last_seq) {
            Ok((handle, rx)) => {
                if let Ok(mut guard) = ctx.ws_handle.lock() {
                    *guard = Some(handle);
                }
                ctx.ws_events_rx = Some(rx);
                ctx.push(
                    update_tx,
                    UiUpdate::Action(AppAction::SetConnectionStatus(ConnectionStatus::Connecting)),
                );
            }
            Err(e) => send_err(ctx, update_tx, format!("WebSocket connect failed: {e}")),
        }
    }

    ctx.push(
        update_tx,
        UiUpdate::Action(AppAction::Navigate(Screen::Workspace)),
    );
}

fn send_err(ctx: &ActorContext, update_tx: &mpsc::Sender<UiUpdate>, msg: impl Into<String>) {
    ctx.push(
        update_tx,
        UiUpdate::Action(AppAction::SetError(Some(msg.into()))),
    );
}
