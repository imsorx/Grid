use grid_client_core::state::reducer::reduce;
use grid_client_core::state::{can_in_channel, AppAction, AppState, Screen};
use grid_proto::models::{
    AccountState, ChannelMemberOverrideDto, ChannelRoleOverrideDto, EncryptionMode, MentionDto,
    MentionKind, MessageDto, RoleDto, StatusMode, UserProfile,
};
use grid_proto::permissions::Permission;
use grid_proto::ws::ServerFrame;
use grid_proto::{ChannelId, MessageId, RoleId, SessionId, UserId};
use time::OffsetDateTime;

fn sample_role(name: &str, permissions: Permission) -> RoleDto {
    RoleDto {
        id: RoleId::new(),
        name: name.to_string(),
        color: None,
        position: 10,
        permissions,
        is_default: name == "Member",
        is_system: name == "Admin",
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

fn sample_user_profile(id: UserId, roles: Vec<RoleDto>) -> UserProfile {
    UserProfile {
        id,
        username: "alice".to_string(),
        display_name: "Alice".to_string(),
        email: None,
        avatar_attachment_id: None,
        status_mode: StatusMode::Online,
        custom_status: None,
        status_expires_at: None,
        account_state: AccountState::Active,
        totp_enabled: false,
        roles,
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

fn sample_message(
    id: MessageId,
    channel_id: ChannelId,
    author_id: UserId,
    body: &str,
) -> MessageDto {
    MessageDto {
        id,
        channel_id,
        author_id,
        thread_root_id: None,
        reply_to_id: None,
        encryption: EncryptionMode::None,
        body: Some(body.to_string()),
        ciphertext: None,
        encryption_meta: None,
        client_nonce: None,
        reactions: Vec::new(),
        mentions: Vec::new(),
        attachment_ids: Vec::new(),
        reply_count: 0,
        pinned_at: None,
        pinned_by: None,
        edited_at: None,
        deleted_at: None,
        deleted_by: None,
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

#[test]
fn optimistic_send_replaces_pending_by_client_nonce_without_duplicate() {
    let mut state = AppState::default();
    let channel_id = ChannelId::new();
    let user_id = UserId::new();
    let session_id = SessionId::new();
    let profile = sample_user_profile(
        user_id,
        vec![sample_role("Member", Permission::member_defaults())],
    );

    reduce(&mut state, AppAction::SignedIn { user: profile, session_id });
    reduce(&mut state, AppAction::SelectChannel(channel_id));
    reduce(
        &mut state,
        AppAction::QueuePendingMessage {
            channel_id,
            client_nonce: "n1".to_string(),
            body: Some("hello world".to_string()),
            thread_root_id: None,
            reply_to_id: None,
            attachment_ids: Vec::new(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        },
    );

    assert_eq!(state.channel_views[&channel_id].pending.len(), 1);
    assert!(state.channel_views[&channel_id].messages.is_empty());

    let mut confirmed = sample_message(MessageId::new(), channel_id, user_id, "hello world");
    confirmed.client_nonce = Some("n1".to_string());

    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageCreated {
            message: confirmed.clone(),
        }),
    );
    // Replaying the same confirmed frame must not create a duplicate.
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageCreated { message: confirmed }),
    );

    let view = &state.channel_views[&channel_id];
    assert!(view.pending.is_empty());
    assert_eq!(view.messages.len(), 1);
    assert_eq!(view.messages[0].body.as_deref(), Some("hello world"));
}

#[test]
fn unread_and_mention_counts_update_for_inactive_channel_and_clear_on_read() {
    let mut state = AppState::default();
    let alice_id = UserId::new();
    let bob_id = UserId::new();
    let active_ch = ChannelId::new();
    let other_ch = ChannelId::new();

    reduce(
        &mut state,
        AppAction::SignedIn {
            user: sample_user_profile(
                alice_id,
                vec![sample_role("Member", Permission::member_defaults())],
            ),
            session_id: SessionId::new(),
        },
    );
    reduce(&mut state, AppAction::Navigate(Screen::Workspace));
    reduce(&mut state, AppAction::SelectChannel(active_ch));

    // Message in active channel does not increment unread.
    let active_msg = sample_message(MessageId::new(), active_ch, bob_id, "in active");
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageCreated {
            message: active_msg,
        }),
    );
    assert_eq!(state.channel_views[&active_ch].unread_count, 0);

    // Regular message in inactive channel increments unread_count only.
    let msg1 = sample_message(MessageId::new(), other_ch, bob_id, "hello other");
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageCreated { message: msg1 }),
    );
    assert_eq!(state.channel_views[&other_ch].unread_count, 1);
    assert_eq!(state.channel_views[&other_ch].mention_count, 0);

    // Mentioning Alice in inactive channel increments both unread_count and mention_count.
    let mut msg2 = sample_message(MessageId::new(), other_ch, bob_id, "@alice ping");
    msg2.mentions.push(MentionDto {
        kind: MentionKind::User,
        target_id: Some(alice_id.as_uuid()),
    });
    let msg2_id = msg2.id;
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageCreated { message: msg2 }),
    );
    assert_eq!(state.channel_views[&other_ch].unread_count, 2);
    assert_eq!(state.channel_views[&other_ch].mention_count, 1);

    // ReadStateUpdated for Alice clears unread and mention counts.
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::ReadStateUpdated {
            channel_id: other_ch,
            thread_root_id: None,
            user_id: alice_id,
            last_read_message_id: msg2_id,
        }),
    );
    assert_eq!(state.channel_views[&other_ch].unread_count, 0);
    assert_eq!(state.channel_views[&other_ch].mention_count, 0);
    assert_eq!(
        state.channel_views[&other_ch].last_read_message_id,
        Some(msg2_id)
    );
}

#[test]
fn thread_reply_routes_to_thread_drawer_and_increments_root_reply_count() {
    let mut state = AppState::default();
    let alice_id = UserId::new();
    let bob_id = UserId::new();
    let ch_id = ChannelId::new();

    reduce(
        &mut state,
        AppAction::SignedIn {
            user: sample_user_profile(
                alice_id,
                vec![sample_role("Member", Permission::member_defaults())],
            ),
            session_id: SessionId::new(),
        },
    );
    reduce(&mut state, AppAction::SelectChannel(ch_id));

    let root = sample_message(MessageId::new(), ch_id, alice_id, "thread root");
    let root_id = root.id;
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageCreated { message: root }),
    );
    reduce(
        &mut state,
        AppAction::OpenThread {
            channel_id: ch_id,
            root_message_id: root_id,
            root_message: None,
        },
    );

    let mut reply = sample_message(MessageId::new(), ch_id, bob_id, "first reply");
    reply.thread_root_id = Some(root_id);
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageCreated {
            message: reply.clone(),
        }),
    );

    let view = &state.channel_views[&ch_id];
    assert_eq!(view.messages.len(), 1);
    assert_eq!(view.messages[0].reply_count, 1);

    let drawer = state.thread_drawer.as_ref().expect("thread drawer open");
    assert_eq!(drawer.root_message_id, root_id);
    assert_eq!(drawer.replies, vec![reply]);
    assert_eq!(
        drawer.root_message.as_ref().map(|m| m.reply_count),
        Some(1)
    );
}

#[test]
fn soft_delete_and_reactions_update_in_place() {
    let mut state = AppState::default();
    let alice_id = UserId::new();
    let bob_id = UserId::new();
    let ch_id = ChannelId::new();

    reduce(
        &mut state,
        AppAction::SignedIn {
            user: sample_user_profile(
                alice_id,
                vec![sample_role("Member", Permission::member_defaults())],
            ),
            session_id: SessionId::new(),
        },
    );
    reduce(&mut state, AppAction::SelectChannel(ch_id));

    let msg = sample_message(MessageId::new(), ch_id, alice_id, "original body");
    let msg_id = msg.id;
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageCreated { message: msg }),
    );
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::TypingStarted {
            channel_id: ch_id,
            thread_root_id: None,
            user_id: bob_id,
        }),
    );
    assert_eq!(state.channel_views[&ch_id].typing_users, vec![bob_id]);

    // Reactions add and remove update counts and `me` flag in place.
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::ReactionAdded {
            channel_id: ch_id,
            message_id: msg_id,
            user_id: alice_id,
            emoji: "🔥".to_string(),
        }),
    );
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::ReactionAdded {
            channel_id: ch_id,
            message_id: msg_id,
            user_id: bob_id,
            emoji: "🔥".to_string(),
        }),
    );
    let reactions = &state.channel_views[&ch_id].messages[0].reactions;
    assert_eq!(reactions.len(), 1);
    assert_eq!(reactions[0].count, 2);
    assert!(reactions[0].me);

    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::ReactionRemoved {
            channel_id: ch_id,
            message_id: msg_id,
            user_id: alice_id,
            emoji: "🔥".to_string(),
        }),
    );
    let reactions = &state.channel_views[&ch_id].messages[0].reactions;
    assert_eq!(reactions[0].count, 1);
    assert!(!reactions[0].me);

    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::ReactionRemoved {
            channel_id: ch_id,
            message_id: msg_id,
            user_id: bob_id,
            emoji: "🔥".to_string(),
        }),
    );
    assert!(state.channel_views[&ch_id].messages[0]
        .reactions
        .is_empty());

    // Soft delete sets deleted_at and clears body in place.
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::MessageDeleted {
            channel_id: ch_id,
            message_id: msg_id,
            deleted_by: bob_id,
        }),
    );
    let deleted_msg = &state.channel_views[&ch_id].messages[0];
    assert!(deleted_msg.deleted_at.is_some());
    assert_eq!(deleted_msg.deleted_by, Some(bob_id));
    assert!(deleted_msg.body.is_none());

    // ResyncRequired marks needs_resync and clears typing indicators.
    reduce(
        &mut state,
        AppAction::ServerEvent(ServerFrame::ResyncRequired {
            oldest_available_seq: Some(5),
            current_seq: 42,
        }),
    );
    assert!(state.needs_resync);
    assert_eq!(state.last_seq, Some(42));
    assert!(state.channel_views[&ch_id].typing_users.is_empty());
}

#[test]
fn can_in_channel_resolves_roles_and_overrides() {
    let mut state = AppState::default();
    let alice_id = UserId::new();
    let ch_id = ChannelId::new();
    let member_role = sample_role("Member", Permission::member_defaults());
    let member_role_id = member_role.id;

    assert!(!can_in_channel(&state, ch_id, Permission::VIEW_CHANNEL));

    reduce(
        &mut state,
        AppAction::SignedIn {
            user: sample_user_profile(alice_id, vec![member_role]),
            session_id: SessionId::new(),
        },
    );
    assert!(can_in_channel(&state, ch_id, Permission::SEND_MESSAGES));
    assert!(!can_in_channel(&state, ch_id, Permission::MANAGE_MESSAGES));

    // Role override denies SEND_MESSAGES, member override re-allows it.
    reduce(
        &mut state,
        AppAction::SetChannelOverrides {
            channel_id: ch_id,
            role_overrides: vec![ChannelRoleOverrideDto {
                channel_id: ch_id,
                role_id: member_role_id,
                allow: Permission::empty(),
                deny: Permission::SEND_MESSAGES,
            }],
            member_overrides: Vec::new(),
        },
    );
    assert!(!can_in_channel(&state, ch_id, Permission::SEND_MESSAGES));

    reduce(
        &mut state,
        AppAction::SetChannelOverrides {
            channel_id: ch_id,
            role_overrides: vec![ChannelRoleOverrideDto {
                channel_id: ch_id,
                role_id: member_role_id,
                allow: Permission::SEND_MESSAGES,
                deny: Permission::empty(),
            }],
            member_overrides: vec![ChannelMemberOverrideDto {
                channel_id: ch_id,
                user_id: alice_id,
                allow: Permission::MANAGE_MESSAGES,
                deny: Permission::SEND_MESSAGES,
            }],
        },
    );
    assert!(!can_in_channel(&state, ch_id, Permission::SEND_MESSAGES));
    assert!(can_in_channel(&state, ch_id, Permission::MANAGE_MESSAGES));
}
