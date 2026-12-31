use crate::errors::ApiError;
use crate::ids::{ChannelId, DeviceId, MessageId, RoomId, SessionId, UserId};
use crate::models::{ChannelDto, MessageDto, RoleDto, StatusMode, UserSummary, WorkspaceSettingsDto};
use serde::{Deserialize, Serialize};

pub const WS_PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientFrame {
    Hello {
        version: u32,
        access_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_seq: Option<i64>,
    },
    Ping {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ts: Option<i64>,
    },
    Typing {
        channel_id: ChannelId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_root_id: Option<MessageId>,
    },
    SetPresence {
        status_mode: StatusMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custom_status: Option<String>,
    },
    SubscribeChannels {
        channel_ids: Vec<ChannelId>,
    },
    CallSignal {
        room_id: RoomId,
        channel_id: ChannelId,
        signal_type: String,
        payload: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    Ready {
        user_id: UserId,
        session_id: SessionId,
        current_seq: i64,
    },
    Pong {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ts: Option<i64>,
    },
    MessageCreated {
        message: MessageDto,
    },
    MessageUpdated {
        message: MessageDto,
    },
    MessageDeleted {
        channel_id: ChannelId,
        message_id: MessageId,
        deleted_by: UserId,
    },
    MessagePinned {
        channel_id: ChannelId,
        message_id: MessageId,
        pinned: bool,
        actor_id: UserId,
    },
    ReactionAdded {
        channel_id: ChannelId,
        message_id: MessageId,
        user_id: UserId,
        emoji: String,
    },
    ReactionRemoved {
        channel_id: ChannelId,
        message_id: MessageId,
        user_id: UserId,
        emoji: String,
    },
    ReadStateUpdated {
        channel_id: ChannelId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_root_id: Option<MessageId>,
        user_id: UserId,
        last_read_message_id: MessageId,
    },
    TypingStarted {
        channel_id: ChannelId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_root_id: Option<MessageId>,
        user_id: UserId,
    },
    PresenceUpdated {
        user_id: UserId,
        status_mode: StatusMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custom_status: Option<String>,
    },
    ChannelCreated {
        channel: ChannelDto,
    },
    ChannelUpdated {
        channel: ChannelDto,
    },
    ChannelDeleted {
        channel_id: ChannelId,
    },
    MemberJoined {
        channel_id: ChannelId,
        user_id: UserId,
    },
    MemberLeft {
        channel_id: ChannelId,
        user_id: UserId,
    },
    MemberUpdated {
        user: UserSummary,
    },
    RoleUpdated {
        role: RoleDto,
    },
    WorkspaceUpdated {
        settings: WorkspaceSettingsDto,
    },
    SessionRevoked {
        session_id: SessionId,
        reason: String,
    },
    ResyncRequired {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        oldest_available_seq: Option<i64>,
        current_seq: i64,
    },
    CallSignal {
        room_id: RoomId,
        channel_id: ChannelId,
        from_user_id: UserId,
        from_device_id: DeviceId,
        signal_type: String,
        payload: serde_json::Value,
    },
    Error {
        error: ApiError,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerEnvelope {
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    pub event: ServerFrame,
}

impl ServerEnvelope {
    pub fn new(seq: Option<i64>, event: ServerFrame) -> Self {
        Self {
            v: WS_PROTOCOL_VERSION,
            seq,
            event,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::EncryptionMode;
    use time::OffsetDateTime;

    #[test]
    fn client_and_server_frame_serde_roundtrip() {
        let hello = ClientFrame::Hello {
            version: WS_PROTOCOL_VERSION,
            access_token: "tok_abc".to_string(),
            last_seq: Some(42),
        };
        let hello_json = serde_json::to_string(&hello).unwrap();
        assert!(hello_json.contains("\"type\":\"hello\""));
        let decoded_hello: ClientFrame = serde_json::from_str(&hello_json).unwrap();
        assert_eq!(decoded_hello, hello);

        let now = OffsetDateTime::UNIX_EPOCH;
        let msg = MessageDto {
            id: MessageId::from_uuid(uuid::Uuid::nil()),
            channel_id: ChannelId::from_uuid(uuid::Uuid::nil()),
            author_id: UserId::from_uuid(uuid::Uuid::nil()),
            thread_root_id: None,
            reply_to_id: None,
            encryption: EncryptionMode::None,
            body: Some("hello".to_string()),
            ciphertext: None,
            encryption_meta: None,
            client_nonce: Some("n1".to_string()),
            reactions: vec![],
            mentions: vec![],
            attachment_ids: vec![],
            reply_count: 0,
            pinned_at: None,
            pinned_by: None,
            edited_at: None,
            deleted_at: None,
            deleted_by: None,
            created_at: now,
        };

        let frames = vec![
            ServerFrame::MessageCreated { message: msg },
            ServerFrame::ResyncRequired {
                oldest_available_seq: Some(10),
                current_seq: 99,
            },
            ServerFrame::CallSignal {
                room_id: RoomId::from_uuid(uuid::Uuid::nil()),
                channel_id: ChannelId::from_uuid(uuid::Uuid::nil()),
                from_user_id: UserId::from_uuid(uuid::Uuid::nil()),
                from_device_id: DeviceId::from_uuid(uuid::Uuid::nil()),
                signal_type: "offer".to_string(),
                payload: serde_json::json!({ "sdp": "v=0" }),
            },
            ServerFrame::SessionRevoked {
                session_id: SessionId::from_uuid(uuid::Uuid::nil()),
                reason: "token_reuse".to_string(),
            },
        ];

        for frame in frames {
            let env = ServerEnvelope::new(Some(100), frame.clone());
            let raw = serde_json::to_string(&env).unwrap();
            let back: ServerEnvelope = serde_json::from_str(&raw).unwrap();
            assert_eq!(back, env);
        }
    }
}
