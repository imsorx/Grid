//! Shared protocol types, IDs, permissions, errors, and validation for Grid v3.

pub mod errors;
pub mod ids;
pub mod models;
pub mod pagination;
pub mod permissions;
pub mod validation;
pub mod ws;

pub use errors::{ApiError, ErrorCode};
pub use ids::{
    AttachmentId, CategoryId, ChannelId, DeviceId, InviteId, MessageId, RoleId, RoomId, SessionId,
    UserId,
};
pub use models::*;
pub use pagination::{Page, PageQuery};
pub use permissions::{resolve_permissions, Permission, PermissionOverride};
pub use validation::{
    validate_channel_slug, validate_message_body, validate_password, validate_username,
    ValidationError, MAX_MESSAGE_BODY_CHARS, MAX_PASSWORD_BYTES, MIN_PASSWORD_CHARS,
};
pub use ws::{ClientFrame, ServerEnvelope, ServerFrame, WS_PROTOCOL_VERSION};
