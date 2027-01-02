use crate::net::http::AttachmentDto;
use crate::net::mdns::DiscoveredServer;
use crate::net::ws::WsEvent;
use crate::state::{ActiveModal, ConnectionStatus, RightDrawerTab, Screen, UploadItem};
use crate::store::profiles::ServerProfile;
use grid_proto::models::{
    CategoryDto, ChannelDto, ChannelMemberOverrideDto, ChannelRoleOverrideDto,
    MessageDto, PinDto, ReadStateDto, RoleDto, ServerInfoResponse, UserProfile, UserSummary,
    WorkspaceSettingsDto,
};
use grid_proto::ws::ServerFrame;
use grid_proto::{AttachmentId, ChannelId, MessageId, RoleId, SessionId, UserId};
use time::OffsetDateTime;
use uuid::Uuid;

/// Actions processed by [`crate::state::reducer::reduce`].
#[derive(Debug, Clone, PartialEq)]
pub enum AppAction {
    // --- Server Discovery, Profiles & Navigation ---
    SetProfiles {
        profiles: Vec<ServerProfile>,
        active_profile_id: Option<Uuid>,
    },
    SelectProfile(Option<Uuid>),
    SetDiscoveredServers(Vec<DiscoveredServer>),
    PromptTofu {
        base_url: String,
        fingerprint_sha256: String,
        server_name: Option<String>,
        is_mismatch: bool,
    },
    DismissTofu,
    SetServerInfo(Option<ServerInfoResponse>),
    Navigate(Screen),
    SetConnectionStatus(ConnectionStatus),
    SetError(Option<String>),
    SetRightDrawer(Option<RightDrawerTab>),
    SetActiveModal(Option<ActiveModal>),

    // --- Auth & Workspace Bootstrap / Sync ---
    SignedIn {
        user: UserProfile,
        session_id: SessionId,
    },
    UpdateCurrentUser(UserProfile),
    SignedOut,
    ApplyBootstrap {
        workspace: WorkspaceSettingsDto,
        current_user: UserProfile,
        categories: Vec<CategoryDto>,
        channels: Vec<ChannelDto>,
        roles: Vec<RoleDto>,
        users: Vec<UserSummary>,
        read_states: Vec<ReadStateDto>,
    },
    SetCategories(Vec<CategoryDto>),
    SetChannels(Vec<ChannelDto>),
    UpsertChannel(ChannelDto),
    RemoveChannel(ChannelId),
    SetRoles(Vec<RoleDto>),
    UpsertRole(RoleDto),
    RemoveRole(RoleId),
    UpdateWorkspaceSettings(WorkspaceSettingsDto),
    CacheAttachment(AttachmentDto),
    SetUsers(Vec<UserSummary>),
    SetChannelMembers {
        channel_id: ChannelId,
        member_ids: Vec<UserId>,
    },
    SetChannelOverrides {
        channel_id: ChannelId,
        role_overrides: Vec<ChannelRoleOverrideDto>,
        member_overrides: Vec<ChannelMemberOverrideDto>,
    },
    SetReadStates(Vec<ReadStateDto>),
    CompleteResync {
        current_seq: Option<i64>,
    },
    SetLastSeq(i64),

    // --- Channels, Messages & Optimistic Sending ---
    SelectChannel(ChannelId),
    SetChannelMessages {
        channel_id: ChannelId,
        messages: Vec<MessageDto>,
        has_more_before: bool,
        replace: bool,
    },
    SetLoadingOlder {
        channel_id: ChannelId,
        loading: bool,
    },
    SetChannelDraft {
        channel_id: ChannelId,
        draft: String,
    },
    SetReplyTo {
        channel_id: ChannelId,
        reply_to: Option<MessageId>,
    },
    SetEditingMessage {
        channel_id: ChannelId,
        message_id: Option<MessageId>,
    },
    QueuePendingMessage {
        channel_id: ChannelId,
        client_nonce: String,
        body: Option<String>,
        thread_root_id: Option<MessageId>,
        reply_to_id: Option<MessageId>,
        attachment_ids: Vec<AttachmentId>,
        created_at: OffsetDateTime,
    },
    MarkPendingMessageFailed {
        channel_id: ChannelId,
        client_nonce: String,
        error: String,
    },
    RemovePendingMessage {
        channel_id: ChannelId,
        client_nonce: String,
    },
    UpdateMessageLocal(MessageDto),
    RemoveMessageLocal {
        channel_id: ChannelId,
        message_id: MessageId,
    },
    RemovePinLocal {
        channel_id: ChannelId,
        message_id: MessageId,
    },
    MarkChannelReadLocal {
        channel_id: ChannelId,
        last_read_message_id: Option<MessageId>,
    },
    ExpireTyping {
        channel_id: ChannelId,
        user_id: UserId,
    },
    SetChannelPins {
        channel_id: ChannelId,
        pins: Vec<PinDto>,
    },

    // --- Thread Drawer ---
    OpenThread {
        channel_id: ChannelId,
        root_message_id: MessageId,
        root_message: Option<MessageDto>,
    },
    SetThreadReplies {
        root_message_id: MessageId,
        root: Option<MessageDto>,
        replies: Vec<MessageDto>,
        has_more: bool,
        replace: bool,
    },
    SetThreadDraft(String),
    CloseThread,

    // --- Uploads ---
    QueueUpload(UploadItem),
    UpdateUploadProgress {
        local_id: Uuid,
        session_id: Option<Uuid>,
        bytes_uploaded: u64,
        total_bytes: u64,
    },
    CompleteUpload {
        local_id: Uuid,
        attachment_id: AttachmentId,
    },
    FailUpload {
        local_id: Uuid,
        error: String,
    },
    RemoveUpload(Uuid),

    // --- WebSocket & Server Frames ---
    ServerEvent(ServerFrame),
    Ws(WsEvent),
}
