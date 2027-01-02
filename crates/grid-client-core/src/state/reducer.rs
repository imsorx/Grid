use crate::net::ws::WsEvent;
use crate::state::{
    AppAction, AppState, ChannelViewState, ConnectionStatus, PendingMessage, PendingStatus,
    RightDrawerTab, Screen, ThreadDrawerState, TofuPrompt, UploadItemStatus,
};
use grid_proto::models::{
    ChannelDto, MentionKind, MessageDto, ReactionCountDto, ReadStateDto, RoleDto, UserSummary,
};
use grid_proto::permissions::{resolve_permissions, Permission, PermissionOverride};
use grid_proto::ws::ServerFrame;
use grid_proto::{ChannelId, MessageId, UserId};
use std::collections::HashSet;
use time::OffsetDateTime;

/// Computes the current user's effective permissions in `channel_id` using
/// [`grid_proto::permissions::resolve_permissions`].
///
/// Returns [`Permission::empty()`] if no user is signed in.
pub fn effective_channel_permissions(state: &AppState, channel_id: ChannelId) -> Permission {
    let Some(user) = state.current_user.as_ref() else {
        return Permission::empty();
    };

    let is_admin = user.roles.iter().any(|r| r.name == "Admin");
    let base_roles: Vec<Permission> = user.roles.iter().map(|r| r.permissions).collect();
    let user_role_ids: HashSet<_> = user.roles.iter().map(|r| r.id).collect();

    let role_overrides: Vec<PermissionOverride> = state
        .channel_role_overrides
        .get(&channel_id)
        .map(|overrides| {
            overrides
                .iter()
                .filter(|ov| user_role_ids.contains(&ov.role_id))
                .map(|ov| PermissionOverride {
                    allow: ov.allow,
                    deny: ov.deny,
                })
                .collect()
        })
        .unwrap_or_default();

    let member_override = state
        .channel_member_overrides
        .get(&channel_id)
        .and_then(|overrides| overrides.iter().find(|ov| ov.user_id == user.id))
        .map(|ov| PermissionOverride {
            allow: ov.allow,
            deny: ov.deny,
        });

    resolve_permissions(is_admin, &base_roles, &role_overrides, member_override)
}

/// Returns `true` if the signed-in user holds `perm` in `channel_id`.
pub fn can_in_channel(state: &AppState, channel_id: ChannelId, perm: Permission) -> bool {
    effective_channel_permissions(state, channel_id).contains(perm)
}

/// Pure deterministic state reducer applying `action` to `state`.
pub fn reduce(state: &mut AppState, action: AppAction) {
    match action {
        AppAction::SetProfiles {
            profiles,
            active_profile_id,
        } => {
            state.profiles = profiles;
            state.active_profile_id = active_profile_id;
        }
        AppAction::SelectProfile(profile_id) => {
            state.active_profile_id = profile_id;
        }
        AppAction::SetDiscoveredServers(servers) => {
            state.discovered_servers = servers;
        }
        AppAction::PromptTofu {
            base_url,
            fingerprint_sha256,
            server_name,
            is_mismatch,
        } => {
            state.pending_tofu = Some(TofuPrompt {
                base_url,
                fingerprint_sha256,
                server_name,
                is_mismatch,
            });
        }
        AppAction::DismissTofu => {
            state.pending_tofu = None;
        }
        AppAction::SetServerInfo(info) => {
            state.server_info = info;
        }
        AppAction::Navigate(screen) => {
            state.screen = screen;
        }
        AppAction::SetConnectionStatus(status) => {
            state.connection = status;
        }
        AppAction::SetError(err) => {
            state.last_error = err;
        }
        AppAction::SetRightDrawer(tab) => {
            state.right_drawer = tab;
        }
        AppAction::SetActiveModal(modal) => {
            state.active_modal = modal;
        }
        AppAction::SignedIn { user, session_id } => {
            let summary = summary_from_profile(&user);
            state.users.insert(user.id, summary);
            state.connected_user_id = Some(user.id);
            state.current_user = Some(user);
            state.current_session_id = Some(session_id);
            state.last_error = None;
        }
        AppAction::UpdateCurrentUser(user) => {
            let summary = summary_from_profile(&user);
            state.users.insert(user.id, summary);
            state.current_user = Some(user);
        }
        AppAction::SignedOut => {
            reset_session_state(state);
            state.screen = Screen::Auth;
        }
        AppAction::ApplyBootstrap {
            workspace,
            current_user,
            categories,
            mut channels,
            mut roles,
            users,
            read_states,
        } => {
            state.workspace = Some(workspace);
            state.connected_user_id = Some(current_user.id);
            state.users.clear();
            state.users.insert(current_user.id, summary_from_profile(&current_user));
            for u in users {
                state.users.insert(u.id, u);
            }
            state.current_user = Some(current_user);

            let mut sorted_categories = categories;
            sorted_categories.sort_by_key(|c| (c.position, c.id));
            state.categories = sorted_categories;

            sort_channels(&mut channels);
            for ch in &channels {
                state.channel_views.entry(ch.id).or_default();
            }
            state.channels = channels;

            sort_roles(&mut roles);
            state.roles = roles;

            apply_read_states(state, read_states);

            if state
                .active_channel_id
                .is_none_or(|id| !state.channels.iter().any(|c| c.id == id))
            {
                state.active_channel_id = state.channels.first().map(|c| c.id);
            }
            state.needs_resync = false;
        }
        AppAction::SetCategories(mut categories) => {
            categories.sort_by_key(|c| (c.position, c.id));
            state.categories = categories;
        }
        AppAction::SetChannels(mut channels) => {
            sort_channels(&mut channels);
            for ch in &channels {
                state.channel_views.entry(ch.id).or_default();
            }
            state.channels = channels;
            if state
                .active_channel_id
                .is_none_or(|id| !state.channels.iter().any(|c| c.id == id))
            {
                state.active_channel_id = state.channels.first().map(|c| c.id);
            }
        }
        AppAction::UpsertChannel(channel) => {
            state.channel_views.entry(channel.id).or_default();
            if let Some(existing) = state.channels.iter_mut().find(|c| c.id == channel.id) {
                *existing = channel;
            } else {
                state.channels.push(channel);
            }
            sort_channels(&mut state.channels);
        }
        AppAction::RemoveChannel(channel_id) => {
            state.channels.retain(|c| c.id != channel_id);
            state.channel_views.remove(&channel_id);
            if state.active_channel_id == Some(channel_id) {
                state.active_channel_id = state.channels.first().map(|c| c.id);
            }
        }
        AppAction::SetRoles(mut roles) => {
            sort_roles(&mut roles);
            state.roles = roles;
        }
        AppAction::UpsertRole(role) => {
            if let Some(existing) = state.roles.iter_mut().find(|r| r.id == role.id) {
                *existing = role;
            } else {
                state.roles.push(role);
            }
            sort_roles(&mut state.roles);
        }
        AppAction::RemoveRole(role_id) => {
            state.roles.retain(|r| r.id != role_id);
        }
        AppAction::UpdateWorkspaceSettings(settings) => {
            state.workspace = Some(settings);
        }
        AppAction::CacheAttachment(att) => {
            state.attachments.insert(att.id, att);
        }
        AppAction::SetUsers(users) => {
            for u in users {
                state.users.insert(u.id, u);
            }
        }
        AppAction::SetChannelMembers {
            channel_id,
            member_ids,
        } => {
            state.channel_members.insert(channel_id, member_ids);
        }
        AppAction::SetChannelOverrides {
            channel_id,
            role_overrides,
            member_overrides,
        } => {
            state
                .channel_role_overrides
                .insert(channel_id, role_overrides);
            state
                .channel_member_overrides
                .insert(channel_id, member_overrides);
        }
        AppAction::SetReadStates(read_states) => {
            apply_read_states(state, read_states);
        }
        AppAction::CompleteResync { current_seq } => {
            state.needs_resync = false;
            if let Some(seq) = current_seq {
                update_last_seq(state, seq);
            }
        }
        AppAction::SetLastSeq(seq) => {
            update_last_seq(state, seq);
        }
        AppAction::SelectChannel(channel_id) => {
            state.active_channel_id = Some(channel_id);
            state.channel_views.entry(channel_id).or_default();
            if state
                .thread_drawer
                .as_ref()
                .is_some_and(|d| d.channel_id != channel_id)
            {
                state.thread_drawer = None;
            }
        }
        AppAction::SetChannelMessages {
            channel_id,
            messages,
            has_more_before,
            replace,
        } => {
            let view = state.channel_views.entry(channel_id).or_default();
            if replace {
                view.messages.clear();
            }
            for msg in messages {
                if msg.thread_root_id.is_none() {
                    upsert_message_sorted(&mut view.messages, msg);
                }
            }
            view.has_more_before = has_more_before;
            view.loading_older = false;
        }
        AppAction::SetLoadingOlder {
            channel_id,
            loading,
        } => {
            state.channel_views.entry(channel_id).or_default().loading_older = loading;
        }
        AppAction::SetChannelDraft { channel_id, draft } => {
            state.channel_views.entry(channel_id).or_default().draft = draft;
        }
        AppAction::SetReplyTo {
            channel_id,
            reply_to,
        } => {
            state.channel_views.entry(channel_id).or_default().reply_to = reply_to;
        }
        AppAction::SetEditingMessage {
            channel_id,
            message_id,
        } => {
            state
                .channel_views
                .entry(channel_id)
                .or_default()
                .editing_message_id = message_id;
        }
        AppAction::QueuePendingMessage {
            channel_id,
            client_nonce,
            body,
            thread_root_id,
            reply_to_id,
            attachment_ids,
            created_at,
        } => {
            let author_id = state.current_user_id();
            let view = state.channel_views.entry(channel_id).or_default();
            let pending = PendingMessage {
                client_nonce,
                channel_id,
                author_id,
                body,
                thread_root_id,
                reply_to_id,
                attachment_ids,
                created_at,
                status: PendingStatus::Sending,
            };
            if let Some(existing) = view
                .pending
                .iter_mut()
                .find(|p| p.client_nonce == pending.client_nonce)
            {
                *existing = pending;
            } else {
                view.pending.push(pending);
            }
        }
        AppAction::MarkPendingMessageFailed {
            channel_id,
            client_nonce,
            error,
        } => {
            if let Some(view) = state.channel_views.get_mut(&channel_id) {
                if let Some(pending) = view
                    .pending
                    .iter_mut()
                    .find(|p| p.client_nonce == client_nonce)
                {
                    pending.status = PendingStatus::Failed(error);
                }
            }
        }
        AppAction::RemovePendingMessage {
            channel_id,
            client_nonce,
        } => {
            if let Some(view) = state.channel_views.get_mut(&channel_id) {
                view.pending.retain(|p| p.client_nonce != client_nonce);
            }
        }
        AppAction::UpdateMessageLocal(message) => {
            if let Some(view) = state.channel_views.get_mut(&message.channel_id) {
                if let Some(existing) = view.messages.iter_mut().find(|m| m.id == message.id) {
                    *existing = message;
                }
            }
        }
        AppAction::RemoveMessageLocal {
            channel_id,
            message_id,
        } => {
            if let Some(view) = state.channel_views.get_mut(&channel_id) {
                view.messages.retain(|m| m.id != message_id);
            }
            if let Some(pins) = state.pins.get_mut(&channel_id) {
                pins.retain(|p| p.message.id != message_id);
            }
        }
        AppAction::RemovePinLocal {
            channel_id,
            message_id,
        } => {
            if let Some(pins) = state.pins.get_mut(&channel_id) {
                pins.retain(|p| p.message.id != message_id);
            }
            if let Some(view) = state.channel_views.get_mut(&channel_id) {
                if let Some(msg) = view.messages.iter_mut().find(|m| m.id == message_id) {
                    msg.pinned_at = None;
                    msg.pinned_by = None;
                }
            }
        }
        AppAction::MarkChannelReadLocal {
            channel_id,
            last_read_message_id,
        } => {
            if let Some(view) = state.channel_views.get_mut(&channel_id) {
                view.unread_count = 0;
                view.mention_count = 0;
                if last_read_message_id.is_some() {
                    view.last_read_message_id = last_read_message_id;
                }
            }
        }
        AppAction::ExpireTyping {
            channel_id,
            user_id,
        } => {
            if let Some(view) = state.channel_views.get_mut(&channel_id) {
                view.typing_users.retain(|id| *id != user_id);
            }
        }
        AppAction::SetChannelPins { channel_id, pins } => {
            state.pins.insert(channel_id, pins);
        }
        AppAction::OpenThread {
            channel_id,
            root_message_id,
            root_message,
        } => {
            let resolved_root = root_message.or_else(|| {
                state
                    .channel_views
                    .get(&channel_id)
                    .and_then(|v| v.messages.iter().find(|m| m.id == root_message_id).cloned())
            });
            state.thread_drawer = Some(ThreadDrawerState {
                channel_id,
                root_message_id,
                root_message: resolved_root,
                replies: Vec::new(),
                loading: false,
                has_more: false,
                draft: String::new(),
            });
            state.right_drawer = Some(RightDrawerTab::Threads);
        }
        AppAction::SetThreadReplies {
            root_message_id,
            root,
            replies,
            has_more,
            replace,
        } => {
            if let Some(ref mut drawer) = state.thread_drawer {
                if drawer.root_message_id == root_message_id {
                    if let Some(root_msg) = root {
                        drawer.root_message = Some(root_msg);
                    }
                    if replace {
                        drawer.replies.clear();
                    }
                    for reply in replies {
                        upsert_message_sorted(&mut drawer.replies, reply);
                    }
                    drawer.has_more = has_more;
                    drawer.loading = false;
                }
            }
        }
        AppAction::SetThreadDraft(draft) => {
            if let Some(ref mut drawer) = state.thread_drawer {
                drawer.draft = draft;
            }
        }
        AppAction::CloseThread => {
            state.thread_drawer = None;
            if state.right_drawer == Some(RightDrawerTab::Threads) {
                state.right_drawer = None;
            }
        }
        AppAction::QueueUpload(item) => {
            state.uploads.push(item);
        }
        AppAction::UpdateUploadProgress {
            local_id,
            session_id,
            bytes_uploaded,
            total_bytes,
        } => {
            if let Some(item) = state.uploads.iter_mut().find(|u| u.local_id == local_id) {
                if session_id.is_some() {
                    item.session_id = session_id;
                }
                item.bytes_uploaded = bytes_uploaded;
                item.total_bytes = total_bytes;
                item.status = UploadItemStatus::Uploading;
            }
        }
        AppAction::CompleteUpload {
            local_id,
            attachment_id,
        } => {
            if let Some(item) = state.uploads.iter_mut().find(|u| u.local_id == local_id) {
                item.bytes_uploaded = item.total_bytes;
                item.status = UploadItemStatus::Completed { attachment_id };
            }
        }
        AppAction::FailUpload { local_id, error } => {
            if let Some(item) = state.uploads.iter_mut().find(|u| u.local_id == local_id) {
                item.status = UploadItemStatus::Failed { error };
            }
        }
        AppAction::RemoveUpload(local_id) => {
            state.uploads.retain(|u| u.local_id != local_id);
        }
        AppAction::ServerEvent(frame) => {
            reduce_server_frame(state, frame);
        }
        AppAction::Ws(event) => match event {
            WsEvent::Connected {
                user_id,
                session_id,
                current_seq,
            } => reduce_server_frame(
                state,
                ServerFrame::Ready {
                    user_id,
                    session_id,
                    current_seq,
                },
            ),
            WsEvent::Frame(frame) => reduce_server_frame(state, frame),
            WsEvent::ResyncRequired {
                oldest_available_seq,
                current_seq,
            } => reduce_server_frame(
                state,
                ServerFrame::ResyncRequired {
                    oldest_available_seq,
                    current_seq,
                },
            ),
            WsEvent::Disconnected { reason } => {
                state.connection = ConnectionStatus::Reconnecting {
                    reason: Some(reason),
                };
                clear_all_typing(state);
            }
            WsEvent::FatalError(err) => {
                let msg = err.to_string();
                state.connection = ConnectionStatus::Error(msg.clone());
                state.last_error = Some(msg);
                clear_all_typing(state);
            }
        },
    }
}

fn reduce_server_frame(state: &mut AppState, frame: ServerFrame) {
    match frame {
        ServerFrame::Ready {
            user_id,
            session_id,
            current_seq,
        } => {
            state.connection = ConnectionStatus::Connected;
            state.connected_user_id = Some(user_id);
            state.current_session_id = Some(session_id);
            update_last_seq(state, current_seq);
        }
        ServerFrame::Pong { .. } => {}
        ServerFrame::MessageCreated { message } => {
            handle_message_created(state, message);
        }
        ServerFrame::MessageUpdated { message } => {
            let channel_id = message.channel_id;
            let message_id = message.id;
            mutate_message_in_channel_and_thread(state, channel_id, message_id, |slot| {
                *slot = message.clone();
            });
        }
        ServerFrame::MessageDeleted {
            channel_id,
            message_id,
            deleted_by,
        } => {
            mutate_message_in_channel_and_thread(state, channel_id, message_id, |msg| {
                apply_soft_delete(msg, deleted_by);
            });
            if let Some(pins) = state.pins.get_mut(&channel_id) {
                pins.retain(|p| p.message.id != message_id);
            }
        }
        ServerFrame::MessagePinned {
            channel_id,
            message_id,
            pinned,
            actor_id,
        } => {
            mutate_message_in_channel_and_thread(state, channel_id, message_id, |msg| {
                if pinned {
                    msg.pinned_at = Some(msg.pinned_at.unwrap_or_else(OffsetDateTime::now_utc));
                    msg.pinned_by = Some(actor_id);
                } else {
                    msg.pinned_at = None;
                    msg.pinned_by = None;
                }
            });
            if !pinned {
                if let Some(pins) = state.pins.get_mut(&channel_id) {
                    pins.retain(|p| p.message.id != message_id);
                }
            }
        }
        ServerFrame::ReactionAdded {
            channel_id,
            message_id,
            user_id,
            emoji,
        } => {
            let is_me = state.current_user_id() == Some(user_id);
            mutate_message_in_channel_and_thread(state, channel_id, message_id, |msg| {
                apply_reaction_added(msg, &emoji, is_me);
            });
        }
        ServerFrame::ReactionRemoved {
            channel_id,
            message_id,
            user_id,
            emoji,
        } => {
            let is_me = state.current_user_id() == Some(user_id);
            mutate_message_in_channel_and_thread(state, channel_id, message_id, |msg| {
                apply_reaction_removed(msg, &emoji, is_me);
            });
        }
        ServerFrame::ReadStateUpdated {
            channel_id,
            thread_root_id,
            user_id,
            last_read_message_id,
        } => {
            if state.current_user_id() == Some(user_id) && thread_root_id.is_none() {
                let view = state.channel_views.entry(channel_id).or_default();
                view.last_read_message_id = Some(last_read_message_id);
                view.unread_count = 0;
                view.mention_count = 0;
            }
        }
        ServerFrame::TypingStarted {
            channel_id,
            thread_root_id: _,
            user_id,
        } => {
            if state.current_user_id() != Some(user_id) {
                let view = state.channel_views.entry(channel_id).or_default();
                if !view.typing_users.contains(&user_id) {
                    view.typing_users.push(user_id);
                }
            }
        }
        ServerFrame::PresenceUpdated {
            user_id,
            status_mode,
            custom_status,
        } => {
            if let Some(user) = state.users.get_mut(&user_id) {
                user.status_mode = status_mode;
                user.custom_status = custom_status.clone();
            }
            if let Some(ref mut me) = state.current_user {
                if me.id == user_id {
                    me.status_mode = status_mode;
                    me.custom_status = custom_status;
                }
            }
        }
        ServerFrame::ChannelCreated { channel } | ServerFrame::ChannelUpdated { channel } => {
            state.channel_views.entry(channel.id).or_default();
            if let Some(existing) = state.channels.iter_mut().find(|c| c.id == channel.id) {
                *existing = channel;
            } else {
                state.channels.push(channel);
            }
            sort_channels(&mut state.channels);
        }
        ServerFrame::ChannelDeleted { channel_id } => {
            state.channels.retain(|c| c.id != channel_id);
            state.channel_views.remove(&channel_id);
            state.channel_members.remove(&channel_id);
            state.channel_role_overrides.remove(&channel_id);
            state.channel_member_overrides.remove(&channel_id);
            state.pins.remove(&channel_id);
            if state.active_channel_id == Some(channel_id) {
                state.active_channel_id = state.channels.first().map(|c| c.id);
            }
            if state
                .thread_drawer
                .as_ref()
                .is_some_and(|d| d.channel_id == channel_id)
            {
                state.thread_drawer = None;
            }
        }
        ServerFrame::MemberJoined {
            channel_id,
            user_id,
        } => {
            let members = state.channel_members.entry(channel_id).or_default();
            if !members.contains(&user_id) {
                members.push(user_id);
            }
        }
        ServerFrame::MemberLeft {
            channel_id,
            user_id,
        } => {
            if let Some(members) = state.channel_members.get_mut(&channel_id) {
                members.retain(|id| *id != user_id);
            }
        }
        ServerFrame::MemberUpdated { user } => {
            if let Some(ref mut me) = state.current_user {
                if me.id == user.id {
                    me.username = user.username.clone();
                    me.display_name = user.display_name.clone();
                    me.avatar_attachment_id = user.avatar_attachment_id;
                    me.status_mode = user.status_mode;
                    me.custom_status = user.custom_status.clone();
                    me.account_state = user.account_state;
                }
            }
            state.users.insert(user.id, user);
        }
        ServerFrame::RoleUpdated { role } => {
            if let Some(ref mut me) = state.current_user {
                if let Some(my_role) = me.roles.iter_mut().find(|r| r.id == role.id) {
                    *my_role = role.clone();
                }
            }
            if let Some(existing) = state.roles.iter_mut().find(|r| r.id == role.id) {
                *existing = role;
            } else {
                state.roles.push(role);
            }
            sort_roles(&mut state.roles);
        }
        ServerFrame::WorkspaceUpdated { settings } => {
            state.workspace = Some(settings);
        }
        ServerFrame::SessionRevoked { session_id, reason } => {
            if state.current_session_id.is_none_or(|id| id == session_id) {
                reset_session_state(state);
                state.screen = Screen::Auth;
                state.last_error = Some(format!("Session revoked: {reason}"));
            }
        }
        ServerFrame::ResyncRequired {
            oldest_available_seq: _,
            current_seq,
        } => {
            state.needs_resync = true;
            update_last_seq(state, current_seq);
            clear_all_typing(state);
        }
        ServerFrame::CallSignal { .. } => {}
        ServerFrame::Error { error } => {
            state.last_error = Some(error.message);
        }
    }
}

fn handle_message_created(state: &mut AppState, message: MessageDto) {
    let channel_id = message.channel_id;
    let current_user_id = state.current_user_id();
    let is_active_channel = state.active_channel_id == Some(channel_id);
    let current_user_roles: Vec<_> = state
        .current_user
        .as_ref()
        .map(|u| u.roles.iter().map(|r| r.id.as_uuid()).collect())
        .unwrap_or_default();

    let view = state.channel_views.entry(channel_id).or_default();

    if let Some(ref nonce) = message.client_nonce {
        view.pending.retain(|p| p.client_nonce != *nonce);
    }
    view.typing_users.retain(|id| *id != message.author_id);

    if let Some(root_id) = message.thread_root_id {
        let already_in_drawer = state
            .thread_drawer
            .as_ref()
            .is_some_and(|d| {
                d.root_message_id == root_id && d.replies.iter().any(|r| r.id == message.id)
            });

        if !already_in_drawer {
            if let Some(root_msg) = view.messages.iter_mut().find(|m| m.id == root_id) {
                root_msg.reply_count = root_msg.reply_count.saturating_add(1);
            }
        }

        if let Some(ref mut drawer) = state.thread_drawer {
            if drawer.root_message_id == root_id {
                let inserted = upsert_message_sorted(&mut drawer.replies, message);
                if inserted {
                    if let Some(ref mut root_msg) = drawer.root_message {
                        root_msg.reply_count = root_msg.reply_count.saturating_add(1);
                    }
                }
            }
        }
        return;
    }

    let mentions_me = is_message_mentioning_user(&message, current_user_id, &current_user_roles);
    let is_own_message = current_user_id == Some(message.author_id);
    let inserted = upsert_message_sorted(&mut view.messages, message);

    if inserted && !is_active_channel && !is_own_message {
        view.unread_count = view.unread_count.saturating_add(1);
        if mentions_me {
            view.mention_count = view.mention_count.saturating_add(1);
        }
    }
}

fn is_message_mentioning_user(
    message: &MessageDto,
    current_user_id: Option<UserId>,
    role_uuids: &[uuid::Uuid],
) -> bool {
    let Some(me) = current_user_id else {
        return false;
    };
    message.mentions.iter().any(|mention| match mention.kind {
        MentionKind::Here | MentionKind::Channel => true,
        MentionKind::User => mention.target_id == Some(me.as_uuid()),
        MentionKind::Role => mention
            .target_id
            .is_some_and(|role_id| role_uuids.contains(&role_id)),
    })
}

/// Inserts or replaces `message` in chronological `(created_at, id)` order.
/// Returns `true` if a new message was inserted, `false` if an existing ID was updated.
fn upsert_message_sorted(list: &mut Vec<MessageDto>, message: MessageDto) -> bool {
    if let Some(existing) = list.iter_mut().find(|m| m.id == message.id) {
        *existing = message;
        return false;
    }
    let key = (message.created_at, message.id);
    if list
        .last()
        .is_none_or(|last| key >= (last.created_at, last.id))
    {
        list.push(message);
    } else {
        let idx = list.partition_point(|m| (m.created_at, m.id) <= key);
        list.insert(idx, message);
    }
    true
}

fn mutate_message_in_channel_and_thread<F>(
    state: &mut AppState,
    channel_id: ChannelId,
    message_id: MessageId,
    mut f: F,
) where
    F: FnMut(&mut MessageDto),
{
    if let Some(view) = state.channel_views.get_mut(&channel_id) {
        if let Some(msg) = view.messages.iter_mut().find(|m| m.id == message_id) {
            f(msg);
        }
    }
    if let Some(ref mut drawer) = state.thread_drawer {
        if drawer.channel_id == channel_id {
            if let Some(ref mut root) = drawer.root_message {
                if root.id == message_id {
                    f(root);
                }
            }
            if let Some(reply) = drawer.replies.iter_mut().find(|r| r.id == message_id) {
                f(reply);
            }
        }
    }
}

fn apply_soft_delete(msg: &mut MessageDto, deleted_by: UserId) {
    msg.body = None;
    msg.ciphertext = None;
    msg.encryption_meta = None;
    msg.deleted_at = Some(msg.deleted_at.unwrap_or_else(OffsetDateTime::now_utc));
    msg.deleted_by = Some(deleted_by);
    msg.pinned_at = None;
    msg.pinned_by = None;
    msg.reactions.clear();
    msg.mentions.clear();
}

fn apply_reaction_added(msg: &mut MessageDto, emoji: &str, is_me: bool) {
    if let Some(entry) = msg.reactions.iter_mut().find(|r| r.emoji == emoji) {
        entry.count = entry.count.saturating_add(1);
        if is_me {
            entry.me = true;
        }
    } else {
        msg.reactions.push(ReactionCountDto {
            emoji: emoji.to_string(),
            count: 1,
            me: is_me,
        });
    }
}

fn apply_reaction_removed(msg: &mut MessageDto, emoji: &str, is_me: bool) {
    if let Some(idx) = msg.reactions.iter().position(|r| r.emoji == emoji) {
        let entry = &mut msg.reactions[idx];
        entry.count = entry.count.saturating_sub(1);
        if is_me {
            entry.me = false;
        }
        if entry.count == 0 {
            msg.reactions.remove(idx);
        }
    }
}

fn apply_read_states(state: &mut AppState, read_states: Vec<ReadStateDto>) {
    for rs in read_states {
        if rs.thread_root_id.is_some() {
            continue;
        }
        let view: &mut ChannelViewState = state.channel_views.entry(rs.channel_id).or_default();
        view.last_read_message_id = rs.last_read_message_id;
        view.mention_count = rs.mention_count.max(0) as u32;
        if let Some(unread) = rs.unread_count {
            view.unread_count = unread.max(0) as u64;
        }
    }
}

fn clear_all_typing(state: &mut AppState) {
    for view in state.channel_views.values_mut() {
        view.typing_users.clear();
    }
}

fn update_last_seq(state: &mut AppState, seq: i64) {
    state.last_seq = Some(state.last_seq.map_or(seq, |prev| prev.max(seq)));
}

fn reset_session_state(state: &mut AppState) {
    state.connection = ConnectionStatus::Disconnected;
    state.last_seq = None;
    state.needs_resync = false;
    state.current_user = None;
    state.connected_user_id = None;
    state.current_session_id = None;
    state.workspace = None;
    state.categories.clear();
    state.channels.clear();
    state.roles.clear();
    state.users.clear();
    state.channel_members.clear();
    state.channel_role_overrides.clear();
    state.channel_member_overrides.clear();
    state.active_channel_id = None;
    state.channel_views.clear();
    state.thread_drawer = None;
    state.right_drawer = None;
    state.active_modal = None;
    state.uploads.clear();
    state.pins.clear();
}

fn summary_from_profile(user: &grid_proto::models::UserProfile) -> UserSummary {
    UserSummary {
        id: user.id,
        username: user.username.clone(),
        display_name: user.display_name.clone(),
        avatar_attachment_id: user.avatar_attachment_id,
        status_mode: user.status_mode,
        custom_status: user.custom_status.clone(),
        account_state: user.account_state,
    }
}

fn sort_channels(channels: &mut [ChannelDto]) {
    channels.sort_by_key(|c| (c.position, c.id));
}

fn sort_roles(roles: &mut [RoleDto]) {
    roles.sort_by(|a, b| b.position.cmp(&a.position).then_with(|| a.id.cmp(&b.id)));
}
