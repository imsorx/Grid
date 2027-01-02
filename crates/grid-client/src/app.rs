use grid_client_core::state::{AppAction, AppState, Screen, reduce};
use grid_client_core::store::profiles::UiPrefs;
use grid_proto::models::{
    AuditLogDto, ChannelKind, InviteDto, SearchFileHitDto, SearchMessageHitDto, SessionDto,
    StatusMode, StorageStatsDto, UserSummary,
};
use grid_proto::{AttachmentId, CategoryId, ChannelId, InviteId, MessageId, SessionId, UserId};
use rune::{TextEdit, Waker};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, mpsc};
use time::OffsetDateTime;
use tokio::sync::mpsc as tokio_mpsc;
use uuid::Uuid;

/// Active sub-view on the authentication screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthMode {
    #[default]
    Login,
    Register,
    Totp,
}

/// Active tab in the User Settings modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Profile,
    Sessions,
    Security,
    Appearance,
}

/// Active filter scope in the Command & Search Palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchScope {
    #[default]
    All,
    Messages,
    Files,
}

/// Active tab in the Admin Panel modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AdminTab {
    #[default]
    Workspace,
    Roles,
    Invites,
    Approvals,
    Moderation,
    AuditLog,
    Storage,
}

/// Commands dispatched from the Rune UI thread to the Tokio background actor.
#[derive(Clone)]
pub enum BackendCommand {
    SetWaker(Waker),
    SavePrefs(UiPrefs),
    SelectProfile {
        profile_id: Uuid,
    },
    ConnectServer {
        base_url: String,
        name: Option<String>,
        pinned_fingerprint: Option<String>,
    },
    ConfirmTofu {
        base_url: String,
        fingerprint_sha256: String,
        server_name: Option<String>,
    },
    Login {
        username: String,
        password: String,
    },
    Register {
        username: String,
        display_name: String,
        password: String,
        invite_code: Option<String>,
    },
    VerifyTotp {
        challenge_token: String,
        code: String,
    },
    LoadChannelMessages {
        channel_id: ChannelId,
    },
    LoadPins {
        channel_id: ChannelId,
    },
    UploadFile {
        channel_id: ChannelId,
        path: std::path::PathBuf,
    },
    SendMessage {
        channel_id: ChannelId,
        client_nonce: String,
        body: String,
        reply_to_id: Option<MessageId>,
        thread_root_id: Option<MessageId>,
        attachment_ids: Vec<AttachmentId>,
    },
    OpenThread {
        root_message_id: MessageId,
    },
    ToggleReaction {
        message_id: MessageId,
        emoji: String,
        remove: bool,
    },
    Search {
        query: String,
    },
    CreateChannel {
        name: String,
        kind: ChannelKind,
        category_id: Option<CategoryId>,
    },
    CreateCategory {
        name: String,
    },
    StartDm {
        user_id: UserId,
    },
    CreateInvite,
    RevokeInvite {
        invite_id: InviteId,
    },
    ApprovePendingUser {
        user_id: UserId,
    },
    RejectPendingUser {
        user_id: UserId,
    },
    UpdateWorkspaceSettings {
        name: String,
    },
    UpdateProfile {
        display_name: Option<String>,
        status_mode: Option<StatusMode>,
        custom_status: Option<Option<String>>,
    },
    TotpSetup,
    TotpEnable {
        code: String,
    },
    TotpDisable {
        code: String,
        password: String,
    },
    LoadSessions,
    RevokeSession {
        session_id: SessionId,
    },
    LoadAdminData,
    LoadAuditLogs,
    LoadStorageStats,
    Logout,
}

/// Updates pushed from the Tokio background actor into the Rune UI state.
#[derive(Debug, Clone)]
pub enum UiUpdate {
    Action(AppAction),
    Info(String),
    AuthRequiresTotp {
        challenge_token: String,
    },
    SearchResults {
        messages: Vec<SearchMessageHitDto>,
        files: Vec<SearchFileHitDto>,
    },
    SessionsLoaded(Vec<SessionDto>),
    InvitesLoaded(Vec<InviteDto>),
    PendingUsersLoaded(Vec<UserSummary>),
    AuditLogsLoaded(Vec<AuditLogDto>),
    StorageStatsLoaded(StorageStatsDto),
    TotpSetupReady {
        secret_base32: String,
    },
    UiPrefsLoaded(UiPrefs),
}

/// Root UI state held by Rune's `AppSpec` and `Runtime`.
pub struct ClientApp {
    pub state: AppState,
    pub ui_prefs: UiPrefs,
    pub info_banner: Option<String>,

    pub manual_server_url: TextEdit,
    pub auth_mode: AuthMode,
    pub auth_username: TextEdit,
    pub auth_display_name: TextEdit,
    pub auth_password: TextEdit,
    pub auth_invite_code: TextEdit,
    pub auth_totp_code: TextEdit,
    pub auth_totp_challenge: Option<String>,

    pub collapsed_categories: HashSet<CategoryId>,
    pub composer_edit: TextEdit,
    pub thread_reply_edit: TextEdit,
    pub search_query: TextEdit,
    pub search_scope: SearchScope,
    pub search_message_hits: Vec<SearchMessageHitDto>,
    pub search_file_hits: Vec<SearchFileHitDto>,
    pub dm_filter: TextEdit,
    pub create_channel_name: TextEdit,
    pub create_channel_category_id: Option<CategoryId>,
    pub create_category_name: TextEdit,
    pub workspace_name_edit: TextEdit,
    pub profile_display_name: TextEdit,
    pub profile_custom_status: TextEdit,
    pub totp_setup_secret: Option<String>,
    pub totp_code_input: TextEdit,
    pub totp_disable_password: TextEdit,

    pub sessions: Vec<SessionDto>,
    pub invites: Vec<InviteDto>,
    pub pending_users: Vec<UserSummary>,
    pub audit_logs: Vec<AuditLogDto>,
    pub storage_stats: Option<StorageStatsDto>,
    pub settings_tab: SettingsTab,
    pub admin_tab: AdminTab,

    pub pending_commands: Vec<BackendCommand>,
    pub command_tx: Option<tokio_mpsc::UnboundedSender<BackendCommand>>,
    pub update_rx: Option<Arc<Mutex<mpsc::Receiver<UiUpdate>>>>,
}

impl Default for ClientApp {
    fn default() -> Self {
        Self {
            state: AppState::default(),
            ui_prefs: UiPrefs::default(),
            info_banner: None,
            manual_server_url: TextEdit::new(""),
            auth_mode: AuthMode::Login,
            auth_username: TextEdit::new(""),
            auth_display_name: TextEdit::new(""),
            auth_password: TextEdit::new(""),
            auth_invite_code: TextEdit::new(""),
            auth_totp_code: TextEdit::new(""),
            auth_totp_challenge: None,
            collapsed_categories: HashSet::new(),
            composer_edit: TextEdit::new(""),
            thread_reply_edit: TextEdit::new(""),
            search_query: TextEdit::new(""),
            search_scope: SearchScope::All,
            search_message_hits: Vec::new(),
            search_file_hits: Vec::new(),
            dm_filter: TextEdit::new(""),
            create_channel_name: TextEdit::new(""),
            create_channel_category_id: None,
            create_category_name: TextEdit::new(""),
            workspace_name_edit: TextEdit::new(""),
            profile_display_name: TextEdit::new(""),
            profile_custom_status: TextEdit::new(""),
            totp_setup_secret: None,
            totp_code_input: TextEdit::new(""),
            totp_disable_password: TextEdit::new(""),
            sessions: Vec::new(),
            invites: Vec::new(),
            pending_users: Vec::new(),
            audit_logs: Vec::new(),
            storage_stats: None,
            settings_tab: SettingsTab::Profile,
            admin_tab: AdminTab::Workspace,
            pending_commands: Vec::new(),
            command_tx: None,
            update_rx: None,
        }
    }
}

impl ClientApp {
    /// Creates a [`ClientApp`] wired to the Tokio background actor channels.
    pub fn with_channels(
        command_tx: tokio_mpsc::UnboundedSender<BackendCommand>,
        update_rx: mpsc::Receiver<UiUpdate>,
    ) -> Self {
        Self {
            command_tx: Some(command_tx),
            update_rx: Some(Arc::new(Mutex::new(update_rx))),
            ..Self::default()
        }
    }

    /// Registers the Rune UI [`Waker`] with the background actor.
    pub fn set_waker(&mut self, waker: Waker) {
        self.emit_command(BackendCommand::SetWaker(waker));
    }

    /// Applies a deterministic [`AppAction`] to [`AppState`].
    pub fn dispatch(&mut self, action: AppAction) {
        reduce(&mut self.state, action);
    }

    /// Switches to `next_id`, preserving the current channel's draft and restoring `next_id`'s draft.
    pub fn switch_channel(&mut self, next_id: ChannelId) {
        if let Some(prev_id) = self.state.active_channel_id {
            if prev_id != next_id {
                let draft = self.composer_edit.text.clone();
                self.dispatch(AppAction::SetChannelDraft {
                    channel_id: prev_id,
                    draft,
                });
            }
        }
        let next_draft = self
            .state
            .channel_views
            .get(&next_id)
            .map(|cv| cv.draft.clone())
            .unwrap_or_default();
        self.composer_edit = TextEdit::new(next_draft);
        self.dispatch(AppAction::SelectChannel(next_id));
        self.emit_command(BackendCommand::LoadChannelMessages {
            channel_id: next_id,
        });
    }

    /// Emits a [`BackendCommand`] to the background actor (and records it for inspection).
    pub fn emit_command(&mut self, cmd: BackendCommand) {
        if let Some(tx) = &self.command_tx {
            let _ = tx.send(cmd.clone());
        }
        self.pending_commands.push(cmd);
    }

    /// Drains any pending [`UiUpdate`] events from the background actor.
    /// Returns `true` if at least one update was applied.
    pub fn poll_updates(&mut self) -> bool {
        let Some(rx_arc) = self.update_rx.clone() else {
            return false;
        };
        let Ok(rx) = rx_arc.lock() else {
            return false;
        };
        let mut changed = false;
        while let Ok(update) = rx.try_recv() {
            changed = true;
            match update {
                UiUpdate::Action(action) => {
                    if let AppAction::ApplyBootstrap {
                        workspace,
                        current_user,
                        ..
                    } = &action
                    {
                        if self.workspace_name_edit.text.is_empty() {
                            self.workspace_name_edit = TextEdit::new(&workspace.name);
                        }
                        if self.profile_display_name.text.is_empty() {
                            self.profile_display_name = TextEdit::new(&current_user.display_name);
                        }
                        if self.profile_custom_status.text.is_empty() {
                            if let Some(cs) = &current_user.custom_status {
                                self.profile_custom_status = TextEdit::new(cs);
                            }
                        }
                    } else if let AppAction::UpdateCurrentUser(user) = &action {
                        self.profile_display_name = TextEdit::new(&user.display_name);
                        self.profile_custom_status =
                            TextEdit::new(user.custom_status.as_deref().unwrap_or(""));
                    }
                    self.dispatch(action);
                }
                UiUpdate::Info(msg) => {
                    self.info_banner = Some(msg);
                }
                UiUpdate::AuthRequiresTotp { challenge_token } => {
                    self.auth_totp_challenge = Some(challenge_token);
                    self.auth_mode = AuthMode::Totp;
                }
                UiUpdate::SearchResults { messages, files } => {
                    self.search_message_hits = messages;
                    self.search_file_hits = files;
                }
                UiUpdate::SessionsLoaded(sessions) => {
                    self.sessions = sessions;
                }
                UiUpdate::InvitesLoaded(invites) => {
                    self.invites = invites;
                }
                UiUpdate::PendingUsersLoaded(users) => {
                    self.pending_users = users;
                }
                UiUpdate::AuditLogsLoaded(logs) => {
                    self.audit_logs = logs;
                }
                UiUpdate::StorageStatsLoaded(stats) => {
                    self.storage_stats = Some(stats);
                }
                UiUpdate::TotpSetupReady { secret_base32 } => {
                    self.totp_setup_secret = Some(secret_base32);
                }
                UiUpdate::UiPrefsLoaded(prefs) => {
                    self.ui_prefs = prefs;
                }
            }
        }
        changed
    }

    /// Initiates connection to a discovered LAN server by index.
    pub fn connect_discovered_server(&mut self, idx: usize) {
        let Some(srv) = self.state.discovered_servers.get(idx).cloned() else {
            return;
        };
        let base_url = format!("https://{}:{}", srv.host, srv.port);
        let pinned = self
            .state
            .profiles
            .iter()
            .find(|p| p.base_url == base_url)
            .and_then(|p| p.pinned_fingerprint_sha256.clone());

        if self.command_tx.is_none() && pinned.is_none() {
            self.dispatch(AppAction::PromptTofu {
                base_url,
                fingerprint_sha256: srv
                    .tls_fingerprint
                    .unwrap_or_else(|| "00".repeat(32)),
                server_name: Some(srv.name),
            });
            return;
        }

        self.info_banner = None;
        self.emit_command(BackendCommand::ConnectServer {
            base_url,
            name: Some(srv.name),
            pinned_fingerprint: pinned,
        });
    }

    /// Initiates connection to the manually entered `host:port` or URL.
    pub fn connect_manual_server(&mut self) {
        let raw = self.manual_server_url.text.trim();
        let base_url = if raw.is_empty() {
            "https://127.0.0.1:8443".to_string()
        } else if raw.starts_with("https://") || raw.starts_with("http://") {
            raw.to_string()
        } else {
            format!("https://{raw}")
        };

        if self.command_tx.is_none() {
            self.dispatch(AppAction::PromptTofu {
                base_url,
                fingerprint_sha256: "11".repeat(32),
                server_name: None,
            });
            return;
        }

        self.info_banner = None;
        self.emit_command(BackendCommand::ConnectServer {
            base_url,
            name: None,
            pinned_fingerprint: None,
        });
    }

    /// Accepts the pending TOFU certificate fingerprint prompt.
    pub fn accept_tofu_prompt(&mut self) {
        let Some(tofu) = self.state.pending_tofu.clone() else {
            return;
        };
        self.dispatch(AppAction::DismissTofu);
        if self.command_tx.is_none() {
            self.dispatch(AppAction::Navigate(Screen::Auth));
        }
        self.emit_command(BackendCommand::ConfirmTofu {
            base_url: tofu.base_url,
            fingerprint_sha256: tofu.fingerprint_sha256,
            server_name: tofu.server_name,
        });
    }

    /// Queues an optimistic message from the composer and dispatches `SendMessage`.
    pub fn send_channel_draft(&mut self, channel_id: ChannelId) {
        let draft = if !self.composer_edit.text.trim().is_empty() {
            self.composer_edit.text.clone()
        } else if let Some(cv) = self.state.channel_views.get(&channel_id) {
            if cv.draft.trim().is_empty() {
                return;
            }
            cv.draft.clone()
        } else {
            return;
        };

        let reply_to_id = self
            .state
            .channel_views
            .get(&channel_id)
            .and_then(|cv| cv.reply_to);

        let client_nonce = Uuid::now_v7().to_string();
        self.dispatch(AppAction::QueuePendingMessage {
            channel_id,
            client_nonce: client_nonce.clone(),
            body: Some(draft.clone()),
            thread_root_id: None,
            reply_to_id,
            attachment_ids: Vec::new(),
            created_at: OffsetDateTime::now_utc(),
        });
        self.composer_edit.clear();
        self.dispatch(AppAction::SetChannelDraft {
            channel_id,
            draft: String::new(),
        });
        self.dispatch(AppAction::SetReplyTo {
            channel_id,
            reply_to: None,
        });
        self.emit_command(BackendCommand::SendMessage {
            channel_id,
            client_nonce,
            body: draft,
            reply_to_id,
            thread_root_id: None,
            attachment_ids: Vec::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::view;
    use grid_client_core::net::mdns::DiscoveredServer;
    use grid_client_core::state::ActiveModal;
    use grid_proto::models::{ChannelDto, ChannelKind, EncryptionMode, MessageDto};
    use rune::{Env, Runtime};

    fn click_key(rt: &mut Runtime<ClientApp>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("expected UI key '{key}' to be present"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn server_picker_renders_discovered_servers_and_opens_tofu_prompt() {
        let mut app = ClientApp::default();
        app.dispatch(AppAction::SetDiscoveredServers(vec![DiscoveredServer {
            fullname: "grid-lan._grid._tcp.local.".to_string(),
            name: "LAN Grid".to_string(),
            host: "192.168.1.50".to_string(),
            port: 8443,
            addresses: vec![],
            tls_fingerprint: Some("ab".repeat(32)),
            protocol_version: "1".to_string(),
        }]));

        let mut rt = Runtime::new(
            app,
            view,
            (1280.0, 820.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);

        assert!(rt.find("discovered-server-0").is_some());
        click_key(&mut rt, "server-connect-0");

        assert!(rt.find("tofu-confirm-dialog").is_some());
        assert!(rt.find("tofu-accept-btn").is_some());
    }

    #[test]
    fn workspace_shell_switches_channels_and_toggles_thread_drawer() {
        let mut app = ClientApp::default();
        let owner_id = UserId::new();
        let general_id = ChannelId::new();
        let dev_id = ChannelId::new();
        let msg_id = MessageId::new();
        let now = OffsetDateTime::now_utc();

        app.dispatch(AppAction::Navigate(Screen::Workspace));
        app.dispatch(AppAction::SetChannels(vec![
            ChannelDto {
                id: general_id,
                category_id: None,
                kind: ChannelKind::PublicText,
                slug: Some("general".to_string()),
                name: "general".to_string(),
                topic: Some("General chat".to_string()),
                position: 0,
                is_encrypted_default: false,
                storage_quota_bytes: None,
                slowmode_secs: 0,
                archived_at: None,
                created_by: owner_id,
                created_at: now,
            },
            ChannelDto {
                id: dev_id,
                category_id: None,
                kind: ChannelKind::PublicText,
                slug: Some("dev".to_string()),
                name: "dev".to_string(),
                topic: Some("Development".to_string()),
                position: 1,
                is_encrypted_default: false,
                storage_quota_bytes: None,
                slowmode_secs: 0,
                archived_at: None,
                created_by: owner_id,
                created_at: now,
            },
        ]));
        app.dispatch(AppAction::SetChannelMessages {
            channel_id: dev_id,
            messages: vec![MessageDto {
                id: msg_id,
                channel_id: dev_id,
                author_id: owner_id,
                thread_root_id: None,
                reply_to_id: None,
                encryption: EncryptionMode::None,
                body: Some("Thread starter".to_string()),
                ciphertext: None,
                encryption_meta: None,
                client_nonce: None,
                reactions: vec![],
                mentions: vec![],
                attachment_ids: vec![],
                reply_count: 2,
                pinned_at: None,
                pinned_by: None,
                edited_at: None,
                deleted_at: None,
                deleted_by: None,
                created_at: now,
            }],
            has_more_before: false,
            replace: true,
        });

        let mut rt = Runtime::new(
            app,
            view,
            (1280.0, 820.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);

        assert_eq!(rt.state.state.active_channel_id, Some(general_id));
        click_key(&mut rt, &format!("channel-item-{dev_id}"));
        assert_eq!(rt.state.state.active_channel_id, Some(dev_id));

        click_key(&mut rt, &format!("thread-open-{msg_id}"));
        assert!(rt.state.state.thread_drawer.is_some());
        assert!(rt.find("thread-drawer").is_some());
    }

    #[test]
    fn modals_open_search_settings_and_admin_views() {
        let mut app = ClientApp::default();
        app.dispatch(AppAction::Navigate(Screen::Workspace));

        let mut rt = Runtime::new(
            app,
            view,
            (1280.0, 820.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);

        click_key(&mut rt, "nav-search-btn");
        assert_eq!(rt.state.state.active_modal, Some(ActiveModal::Search));
        assert!(rt.find("modal-overlay").is_some());
        assert!(rt.find("modal-search").is_some());

        click_key(&mut rt, "modal-close-btn");
        assert_eq!(rt.state.state.active_modal, None);

        click_key(&mut rt, "nav-settings-btn");
        assert_eq!(rt.state.state.active_modal, Some(ActiveModal::UserSettings));
        assert!(rt.find("modal-user-settings").is_some());

        click_key(&mut rt, "modal-close-btn");
        click_key(&mut rt, "nav-admin-btn");
        assert_eq!(rt.state.state.active_modal, Some(ActiveModal::AdminPanel));
        assert!(rt.find("modal-admin-panel").is_some());
    }
}
