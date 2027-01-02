//! Deterministic application state, actions, reducer, and permission helpers.

pub mod actions;
pub mod reducer;

pub use actions::AppAction;
pub use reducer::{can_in_channel, effective_channel_permissions, reduce};

use crate::net::http::AttachmentDto;
use crate::net::mdns::DiscoveredServer;
use crate::store::profiles::ServerProfile;
use grid_proto::models::{
    CategoryDto, ChannelDto, ChannelMemberOverrideDto, ChannelRoleOverrideDto,
    MessageDto, PinDto, RoleDto, ServerInfoResponse, UserProfile, UserSummary,
    WorkspaceSettingsDto,
};
use grid_proto::{AttachmentId, ChannelId, MessageId, SessionId, UserId};
use std::collections::HashMap;
use time::OffsetDateTime;
use uuid::Uuid;

/// Top-level navigation screen of the desktop client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Screen {
    #[default]
    ServerPicker,
    Auth,
    Workspace,
}

/// Live WebSocket/sync connection status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Reconnecting {
        reason: Option<String>,
    },
    Error(String),
}

/// Pending Trust-On-First-Use (TOFU) TLS certificate confirmation prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TofuPrompt {
    pub base_url: String,
    pub fingerprint_sha256: String,
    pub server_name: Option<String>,
    pub is_mismatch: bool,
}

/// Active tab in the workspace right-hand drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RightDrawerTab {
    Threads,
    Pins,
    Members,
}

/// Active modal overlay in the desktop client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActiveModal {
    Search,
    UserSettings,
    AdminPanel,
    CreateChannel,
    CreateCategory,
    NewDm,
    ServerSwitcher,
    ChannelSettings(ChannelId),
}

/// Delivery state of an optimistic outbound message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PendingStatus {
    #[default]
    Sending,
    Failed(String),
}

/// Optimistic outbound message awaiting server confirmation via `client_nonce`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMessage {
    pub client_nonce: String,
    pub channel_id: ChannelId,
    pub author_id: Option<UserId>,
    pub body: Option<String>,
    pub thread_root_id: Option<MessageId>,
    pub reply_to_id: Option<MessageId>,
    pub attachment_ids: Vec<AttachmentId>,
    pub created_at: OffsetDateTime,
    pub status: PendingStatus,
}

/// Per-channel timeline, unread/mention counters, composer draft, and typing state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChannelViewState {
    pub messages: Vec<MessageDto>,
    pub pending: Vec<PendingMessage>,
    pub unread_count: u64,
    pub mention_count: u32,
    pub last_read_message_id: Option<MessageId>,
    pub typing_users: Vec<UserId>,
    pub has_more_before: bool,
    pub loading_older: bool,
    pub draft: String,
    pub reply_to: Option<MessageId>,
    pub editing_message_id: Option<MessageId>,
}

/// Open thread drawer state for a root message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadDrawerState {
    pub channel_id: ChannelId,
    pub root_message_id: MessageId,
    pub root_message: Option<MessageDto>,
    pub replies: Vec<MessageDto>,
    pub loading: bool,
    pub has_more: bool,
    pub draft: String,
}

/// Status of a chunked file upload item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadItemStatus {
    Queued,
    Uploading,
    Completed { attachment_id: AttachmentId },
    Failed { error: String },
}

/// Tracked file upload entry shown in the composer upload bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadItem {
    pub local_id: Uuid,
    pub session_id: Option<Uuid>,
    pub channel_id: ChannelId,
    pub filename: String,
    pub total_bytes: u64,
    pub bytes_uploaded: u64,
    pub status: UploadItemStatus,
}

/// Single source of truth for the Grid desktop client state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AppState {
    pub screen: Screen,
    pub connection: ConnectionStatus,
    pub last_seq: Option<i64>,
    pub needs_resync: bool,
    pub last_error: Option<String>,

    pub profiles: Vec<ServerProfile>,
    pub active_profile_id: Option<Uuid>,
    pub discovered_servers: Vec<DiscoveredServer>,
    pub pending_tofu: Option<TofuPrompt>,
    pub server_info: Option<ServerInfoResponse>,

    pub current_user: Option<UserProfile>,
    pub connected_user_id: Option<UserId>,
    pub current_session_id: Option<SessionId>,
    pub workspace: Option<WorkspaceSettingsDto>,
    pub categories: Vec<CategoryDto>,
    pub channels: Vec<ChannelDto>,
    pub roles: Vec<RoleDto>,
    pub users: HashMap<UserId, UserSummary>,
    pub attachments: HashMap<AttachmentId, AttachmentDto>,
    pub channel_members: HashMap<ChannelId, Vec<UserId>>,
    pub channel_role_overrides: HashMap<ChannelId, Vec<ChannelRoleOverrideDto>>,
    pub channel_member_overrides: HashMap<ChannelId, Vec<ChannelMemberOverrideDto>>,

    pub active_channel_id: Option<ChannelId>,
    pub channel_views: HashMap<ChannelId, ChannelViewState>,
    pub thread_drawer: Option<ThreadDrawerState>,
    pub right_drawer: Option<RightDrawerTab>,
    pub active_modal: Option<ActiveModal>,
    pub uploads: Vec<UploadItem>,
    pub pins: HashMap<ChannelId, Vec<PinDto>>,
}

impl AppState {
    /// Returns the authenticated user's ID from profile or WebSocket handshake.
    pub fn current_user_id(&self) -> Option<UserId> {
        self.current_user
            .as_ref()
            .map(|u| u.id)
            .or(self.connected_user_id)
    }
}
