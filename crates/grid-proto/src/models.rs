use crate::ids::{AttachmentId, CategoryId, ChannelId, DeviceId, InviteId, MessageId, RoleId, SessionId, UserId};
use crate::pagination::Page;
use crate::permissions::Permission;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S, T>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        match value {
            None | Some(None) => serializer.serialize_none(),
            Some(Some(v)) => serializer.serialize_some(v),
        }
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

mod rfc3339_double_option {
    use serde::{Deserialize, Deserializer, Serializer};
    use time::OffsetDateTime;

    pub fn serialize<S>(
        value: &Option<Option<OffsetDateTime>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            None => serializer.serialize_none(),
            Some(inner) => time::serde::rfc3339::option::serialize(inner, serializer),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Option<OffsetDateTime>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wrapper(#[serde(with = "time::serde::rfc3339::option")] Option<OffsetDateTime>);

        Ok(Some(Wrapper::deserialize(deserializer)?.0))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionMode {
    #[default]
    None,
    E2eeV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationMode {
    InviteOnly,
    AdminApproval,
    Open,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Active,
    Pending,
    Banned,
    Deactivated,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusMode {
    #[default]
    Online,
    Idle,
    Dnd,
    Invisible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    PublicText,
    PrivateText,
    Dm,
    GroupDm,
    VoiceStub,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyLevel {
    #[default]
    All,
    Mentions,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MentionKind {
    User,
    Channel,
    Here,
    Role,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModerationActionKind {
    Kick,
    Ban,
    Unban,
    Timeout,
    Untimeout,
}

// --- Workspace & Server Info ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerCapabilities {
    pub e2ee_v1: bool,
    pub voice_calls: bool,
    pub uploads: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfoResponse {
    pub workspace_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub registration_mode: RegistrationMode,
    pub protocol_version: u32,
    pub max_upload_bytes: i64,
    pub capabilities: ServerCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSettingsDto {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_attachment_id: Option<AttachmentId>,
    pub registration_mode: RegistrationMode,
    pub max_upload_bytes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_storage_quota_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dm_retention_days: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_retention_days: Option<i32>,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateWorkspaceRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub description: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_mode: Option<RegistrationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_upload_bytes: Option<i64>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub global_storage_quota_bytes: Option<Option<i64>>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<Option<i32>>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub dm_retention_days: Option<Option<i32>>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub audit_retention_days: Option<Option<i32>>,
}

// --- Auth, Devices, Sessions, TOTP ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfoInput {
    pub name: String,
    pub platform: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in_secs: u64,
    pub session_id: SessionId,
    pub device_id: DeviceId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_code: Option<String>,
    pub device: DeviceInfoInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterResponse {
    pub account_state: AccountState,
    pub user: UserSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<AuthTokens>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    pub device: DeviceInfoInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginResponse {
    pub totp_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp_challenge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<AuthTokens>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<UserProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpVerifyRequest {
    pub challenge_token: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshRequest {
    pub refresh_token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogoutRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDto {
    pub id: SessionId,
    pub device_id: DeviceId,
    pub device_name: String,
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ip: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub last_seen_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub is_current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpSetupResponse {
    pub secret_base32: String,
    pub otpauth_uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpEnableRequest {
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpEnableResponse {
    pub recovery_codes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpDisableRequest {
    pub password: String,
    pub code: String,
}

// --- Users & Roles ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleDto {
    pub id: RoleId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub position: i32,
    pub permissions: Permission,
    pub is_default: bool,
    pub is_system: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRoleRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    pub permissions: Permission,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRoleRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub color: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Permission>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSummary {
    pub id: UserId,
    pub username: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_attachment_id: Option<AttachmentId>,
    pub status_mode: StatusMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_status: Option<String>,
    pub account_state: AccountState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserProfile {
    pub id: UserId,
    pub username: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_attachment_id: Option<AttachmentId>,
    pub status_mode: StatusMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_status: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub status_expires_at: Option<OffsetDateTime>,
    pub account_state: AccountState,
    pub totp_enabled: bool,
    pub roles: Vec<RoleDto>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateMeRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub email: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_mode: Option<StatusMode>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub custom_status: Option<Option<String>>,
    #[serde(default, with = "rfc3339_double_option", skip_serializing_if = "Option::is_none")]
    pub status_expires_at: Option<Option<OffsetDateTime>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateUserRolesRequest {
    pub role_ids: Vec<RoleId>,
}

// --- Invites ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteDto {
    pub id: InviteId,
    pub code: String,
    pub created_by: UserId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_id: Option<RoleId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<i32>,
    pub uses: i32,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateInviteRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_id: Option<RoleId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_hours: Option<u32>,
}

// --- Categories, Channels, DMs, Overrides ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryDto {
    pub id: CategoryId,
    pub name: String,
    pub position: i32,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCategoryRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCategoryRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelDto {
    pub id: ChannelId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_id: Option<CategoryId>,
    pub kind: ChannelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    pub position: i32,
    pub is_encrypted_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_quota_bytes: Option<i64>,
    pub slowmode_secs: i32,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<OffsetDateTime>,
    pub created_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateChannelRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_id: Option<CategoryId>,
    pub kind: ChannelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slowmode_secs: Option<i32>,
    #[serde(default)]
    pub member_ids: Vec<UserId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateChannelRequest {
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub category_id: Option<Option<CategoryId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub slug: Option<Option<String>>,
    #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")]
    pub topic: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slowmode_secs: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMemberDto {
    pub channel_id: ChannelId,
    pub user_id: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub joined_at: OffsetDateTime,
    pub notify_level: NotifyLevel,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub muted_until: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateChannelMemberRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_level: Option<NotifyLevel>,
    #[serde(default, with = "rfc3339_double_option", skip_serializing_if = "Option::is_none")]
    pub muted_until: Option<Option<OffsetDateTime>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetPermissionOverrideRequest {
    pub allow: Permission,
    pub deny: Permission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelRoleOverrideDto {
    pub channel_id: ChannelId,
    pub role_id: RoleId,
    pub allow: Permission,
    pub deny: Permission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMemberOverrideDto {
    pub channel_id: ChannelId,
    pub user_id: UserId,
    pub allow: Permission,
    pub deny: Permission,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateDmRequest {
    pub recipient_ids: Vec<UserId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

// --- Messages, Threads, Edits, Reactions, Pins, Read States ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionCountDto {
    pub emoji: String,
    pub count: u32,
    pub me: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionDto {
    pub kind: MentionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDto {
    pub id: MessageId,
    pub channel_id: ChannelId,
    pub author_id: UserId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root_id: Option<MessageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_id: Option<MessageId>,
    pub encryption: EncryptionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Base64-encoded ciphertext when `encryption != EncryptionMode::None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ciphertext: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_meta: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_nonce: Option<String>,
    #[serde(default)]
    pub reactions: Vec<ReactionCountDto>,
    #[serde(default)]
    pub mentions: Vec<MentionDto>,
    #[serde(default)]
    pub attachment_ids: Vec<AttachmentId>,
    #[serde(default)]
    pub reply_count: u32,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_by: Option<UserId>,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_by: Option<UserId>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateMessageRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<EncryptionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ciphertext: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_meta: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_id: Option<MessageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root_id: Option<MessageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_nonce: Option<String>,
    #[serde(default)]
    pub attachment_ids: Vec<AttachmentId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateMessageRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ciphertext: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_meta: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageEditDto {
    pub id: Uuid,
    pub message_id: MessageId,
    pub previous_body: String,
    pub edited_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub edited_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadResponse {
    pub root: MessageDto,
    pub replies: Page<MessageDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinDto {
    pub message: MessageDto,
    #[serde(with = "time::serde::rfc3339")]
    pub pinned_at: OffsetDateTime,
    pub pinned_by: UserId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadStateDto {
    pub channel_id: ChannelId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root_id: Option<MessageId>,
    pub user_id: UserId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_message_id: Option<MessageId>,
    pub mention_count: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_count: Option<i64>,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateReadStateRequest {
    pub last_read_message_id: MessageId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root_id: Option<MessageId>,
}

// --- Moderation & Audit Log ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModerationRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModerationActionDto {
    pub id: Uuid,
    pub action: ModerationActionKind,
    pub target_user_id: UserId,
    pub actor_id: UserId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option", skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLogDto {
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<UserId>,
    pub action: String,
    pub target_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub metadata: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<DeviceId>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLogQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<UserId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

// --- Search ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMessagesQuery {
    pub q: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<ChannelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_id: Option<UserId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_file: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchMessageHitDto {
    pub message: MessageDto,
    pub channel_name: String,
    pub author_username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<f32>,
}

// --- Uploads, Attachments, File Search & Storage ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStatus {
    Pending,
    Completed,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateUploadRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<ChannelId>,
    pub filename: String,
    pub expected_size: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<EncryptionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_meta: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadSessionDto {
    pub id: Uuid,
    pub uploader_id: UserId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<ChannelId>,
    pub filename: String,
    pub expected_size: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    pub encryption: EncryptionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_meta: Option<serde_json::Value>,
    pub chunk_size_bytes: i64,
    pub total_chunks: u32,
    pub received_bytes: i64,
    #[serde(default)]
    pub received_chunks: Vec<u32>,
    pub status: UploadStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_attachment_id: Option<AttachmentId>,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadChunkResponse {
    pub session_id: Uuid,
    pub chunk_index: u32,
    pub size_bytes: i64,
    pub sha256: String,
    pub received_bytes: i64,
    pub total_chunks: u32,
    pub already_uploaded: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFilesQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<ChannelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFileHitDto {
    pub id: AttachmentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<ChannelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    pub uploader_id: UserId,
    pub uploader_username: String,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_mime: Option<String>,
    pub size_bytes: i64,
    pub sha256: String,
    pub encryption: EncryptionMode,
    pub has_thumbnail: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelStorageUsageDto {
    pub channel_id: ChannelId,
    pub channel_name: String,
    pub channel_kind: ChannelKind,
    pub attachment_count: i64,
    pub used_bytes: i64,
    pub pending_upload_bytes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_quota_bytes: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStatsDto {
    pub total_used_bytes: i64,
    pub total_attachment_count: i64,
    pub pending_upload_bytes: i64,
    pub pending_upload_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_storage_quota_bytes: Option<i64>,
    #[serde(default)]
    pub channels: Vec<ChannelStorageUsageDto>,
}

// --- Phase 2 E2EE Device Keys ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceKeysRequest {
    /// Base64-encoded device identity public key.
    pub identity_pubkey: String,
    /// Base64-encoded signed prekey.
    pub signed_prekey: String,
    /// Base64-encoded signature over `signed_prekey`.
    pub signed_prekey_sig: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::ErrorCode;

    #[test]
    fn enums_serialize_as_postgres_snake_case() {
        assert_eq!(serde_json::to_string(&EncryptionMode::None).unwrap(), "\"none\"");
        assert_eq!(serde_json::to_string(&EncryptionMode::E2eeV1).unwrap(), "\"e2ee_v1\"");
        assert_eq!(serde_json::to_string(&RegistrationMode::InviteOnly).unwrap(), "\"invite_only\"");
        assert_eq!(serde_json::to_string(&RegistrationMode::AdminApproval).unwrap(), "\"admin_approval\"");
        assert_eq!(serde_json::to_string(&AccountState::Active).unwrap(), "\"active\"");
        assert_eq!(serde_json::to_string(&StatusMode::Dnd).unwrap(), "\"dnd\"");
        assert_eq!(serde_json::to_string(&ChannelKind::PublicText).unwrap(), "\"public_text\"");
        assert_eq!(serde_json::to_string(&ChannelKind::GroupDm).unwrap(), "\"group_dm\"");
        assert_eq!(serde_json::to_string(&ChannelKind::VoiceStub).unwrap(), "\"voice_stub\"");
        assert_eq!(serde_json::to_string(&ErrorCode::LastAdminProtected).unwrap(), "\"last_admin_protected\"");
    }

    #[test]
    fn double_option_timestamp_patch_semantics() {
        let omitted: UpdateChannelMemberRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.muted_until, None);

        let cleared: UpdateChannelMemberRequest =
            serde_json::from_str(r#"{"muted_until":null}"#).unwrap();
        assert_eq!(cleared.muted_until, Some(None));

        let set: UpdateChannelMemberRequest =
            serde_json::from_str(r#"{"muted_until":"2026-12-31T10:00:00Z"}"#).unwrap();
        assert!(matches!(set.muted_until, Some(Some(_))));
    }

    #[test]
    fn double_option_patch_semantics() {
        let omitted: UpdateChannelRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.category_id, None);
        assert_eq!(omitted.slug, None);
        assert_eq!(omitted.topic, None);

        let cleared: UpdateChannelRequest =
            serde_json::from_str(r#"{"category_id":null,"slug":null,"topic":null}"#).unwrap();
        assert_eq!(cleared.category_id, Some(None));
        assert_eq!(cleared.slug, Some(None));
        assert_eq!(cleared.topic, Some(None));
        assert_eq!(
            serde_json::to_string(&cleared).unwrap(),
            r#"{"category_id":null,"slug":null,"topic":null}"#
        );

        let cat_id = CategoryId::new();
        let set: UpdateChannelRequest = serde_json::from_str(&format!(
            r#"{{"category_id":"{cat_id}","slug":"lab-chat","topic":"Lab announcements"}}"#
        ))
        .unwrap();
        assert_eq!(set.category_id, Some(Some(cat_id)));
        assert_eq!(set.slug, Some(Some("lab-chat".to_string())));
        assert_eq!(set.topic, Some(Some("Lab announcements".to_string())));

        let ws: UpdateWorkspaceRequest = serde_json::from_str(
            r#"{"description":null,"global_storage_quota_bytes":null,"retention_days":30,"dm_retention_days":null,"audit_retention_days":null}"#,
        )
        .unwrap();
        assert_eq!(ws.description, Some(None));
        assert_eq!(ws.global_storage_quota_bytes, Some(None));
        assert_eq!(ws.retention_days, Some(Some(30)));
        assert_eq!(ws.dm_retention_days, Some(None));
        assert_eq!(ws.audit_retention_days, Some(None));

        let role: UpdateRoleRequest = serde_json::from_str(r##"{"color":null}"##).unwrap();
        assert_eq!(role.color, Some(None));

        let me: UpdateMeRequest =
            serde_json::from_str(r#"{"email":null,"custom_status":"In lab"}"#).unwrap();
        assert_eq!(me.email, Some(None));
        assert_eq!(me.custom_status, Some(Some("In lab".to_string())));
    }

    #[test]
    fn upload_search_storage_and_device_key_dtos_roundtrip() {
        let now = OffsetDateTime::from_unix_timestamp(1_767_196_800).unwrap();
        let channel_id = ChannelId::new();
        let user_id = UserId::new();
        let message_id = MessageId::new();
        let attachment_id = AttachmentId::new();
        let session_id = Uuid::now_v7();

        assert_eq!(
            serde_json::to_string(&UploadStatus::Pending).unwrap(),
            "\"pending\""
        );
        assert_eq!(
            serde_json::to_string(&UploadStatus::Completed).unwrap(),
            "\"completed\""
        );
        assert_eq!(
            serde_json::to_string(&UploadStatus::Expired).unwrap(),
            "\"expired\""
        );

        let create_req = CreateUploadRequest {
            channel_id: Some(channel_id),
            filename: "waveform.png".to_string(),
            expected_size: 4_194_304,
            expected_sha256: Some("ab".repeat(32)),
            encryption: Some(EncryptionMode::None),
            encryption_meta: None,
        };
        let encoded = serde_json::to_string(&create_req).unwrap();
        assert_eq!(
            serde_json::from_str::<CreateUploadRequest>(&encoded).unwrap(),
            create_req
        );

        let session = UploadSessionDto {
            id: session_id,
            uploader_id: user_id,
            channel_id: Some(channel_id),
            filename: "waveform.png".to_string(),
            expected_size: 4_194_304,
            expected_sha256: Some("ab".repeat(32)),
            encryption: EncryptionMode::None,
            encryption_meta: None,
            chunk_size_bytes: 2_097_152,
            total_chunks: 2,
            received_bytes: 2_097_152,
            received_chunks: vec![0],
            status: UploadStatus::Pending,
            completed_attachment_id: None,
            expires_at: now,
            created_at: now,
        };
        let encoded = serde_json::to_string(&session).unwrap();
        assert_eq!(
            serde_json::from_str::<UploadSessionDto>(&encoded).unwrap(),
            session
        );

        let chunk_resp = UploadChunkResponse {
            session_id,
            chunk_index: 0,
            size_bytes: 2_097_152,
            sha256: "cd".repeat(32),
            received_bytes: 2_097_152,
            total_chunks: 2,
            already_uploaded: false,
        };
        let encoded = serde_json::to_string(&chunk_resp).unwrap();
        assert_eq!(
            serde_json::from_str::<UploadChunkResponse>(&encoded).unwrap(),
            chunk_resp
        );

        let search_q = SearchFilesQuery {
            q: Some("waveform".to_string()),
            channel_id: Some(channel_id),
            mime: Some("image/png".to_string()),
            before: None,
            after: None,
            limit: Some(25),
        };
        let encoded = serde_json::to_string(&search_q).unwrap();
        assert_eq!(
            serde_json::from_str::<SearchFilesQuery>(&encoded).unwrap(),
            search_q
        );

        let hit = SearchFileHitDto {
            id: attachment_id,
            channel_id: Some(channel_id),
            channel_name: Some("general".to_string()),
            message_id: Some(message_id),
            uploader_id: user_id,
            uploader_username: "alice".to_string(),
            filename: "waveform.png".to_string(),
            detected_mime: Some("image/png".to_string()),
            size_bytes: 4_194_304,
            sha256: "ab".repeat(32),
            encryption: EncryptionMode::None,
            has_thumbnail: true,
            width: Some(1280),
            height: Some(720),
            created_at: now,
        };
        let encoded = serde_json::to_string(&hit).unwrap();
        assert_eq!(
            serde_json::from_str::<SearchFileHitDto>(&encoded).unwrap(),
            hit
        );

        let stats = StorageStatsDto {
            total_used_bytes: 4_194_304,
            total_attachment_count: 1,
            pending_upload_bytes: 2_097_152,
            pending_upload_count: 1,
            global_storage_quota_bytes: Some(1_073_741_824),
            channels: vec![ChannelStorageUsageDto {
                channel_id,
                channel_name: "general".to_string(),
                channel_kind: ChannelKind::PublicText,
                attachment_count: 1,
                used_bytes: 4_194_304,
                pending_upload_bytes: 2_097_152,
                storage_quota_bytes: Some(268_435_456),
            }],
        };
        let encoded = serde_json::to_string(&stats).unwrap();
        assert_eq!(
            serde_json::from_str::<StorageStatsDto>(&encoded).unwrap(),
            stats
        );

        let device_keys = DeviceKeysRequest {
            identity_pubkey: "aWRlbnRpdHk=".to_string(),
            signed_prekey: "cHJla2V5".to_string(),
            signed_prekey_sig: "c2ln".to_string(),
        };
        let encoded = serde_json::to_string(&device_keys).unwrap();
        assert_eq!(
            serde_json::from_str::<DeviceKeysRequest>(&encoded).unwrap(),
            device_keys
        );
    }
}
