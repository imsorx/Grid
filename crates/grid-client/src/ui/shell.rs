use crate::app::{BackendCommand, ClientApp};
use crate::ui::theme::{GridTheme, badge, button};
use grid_client_core::state::{
    ActiveModal, AppAction, ChannelViewState, ConnectionStatus, RightDrawerTab, Screen,
    ThreadDrawerState, UploadItemStatus, can_in_channel,
};
use grid_proto::models::{ChannelDto, ChannelKind, MessageDto, StatusMode};
use grid_proto::permissions::Permission;
use grid_proto::ChannelId;
use rune::tok::type_;
use rune::{El, ScrollSpec, col, el, row, text, text_input};

/// Renders the main Workspace shell: mode rail, channel/DM tree, timeline, and right drawer.
pub fn view(app: &ClientApp, theme: GridTheme) -> El {
    let mut layout = row()
        .key("workspace-shell")
        .w_full()
        .h_full()
        .child(mode_rail(app, theme))
        .child(channel_tree(app, theme))
        .child(timeline_pane(app, theme));

    if app.state.thread_drawer.is_some() || app.state.right_drawer.is_some() {
        layout = layout.child(right_drawer(app, theme));
    }

    layout
}

fn mode_rail(app: &ClientApp, theme: GridTheme) -> El {
    let conn_label = match &app.state.connection {
        ConnectionStatus::Connected => "Online",
        ConnectionStatus::Connecting => "Connecting",
        ConnectionStatus::Reconnecting { .. } => "Reconnecting",
        ConnectionStatus::Disconnected => "Offline",
        ConnectionStatus::Error(_) => "Error",
    };

    let ws_name = app
        .state
        .workspace
        .as_ref()
        .map(|w| w.name.as_str())
        .unwrap_or("Grid");

    let can_admin = app.state.current_user.as_ref().is_some_and(|u| {
        u.roles.iter().any(|r| {
            r.name == "Admin"
                || r.permissions.contains(Permission::MANAGE_WORKSPACE)
                || r.permissions.contains(Permission::MANAGE_ROLES)
                || r.permissions.contains(Permission::APPROVE_MEMBERS)
        })
    });

    let is_online = matches!(app.state.connection, ConnectionStatus::Connected);
    let status_dot = el()
        .size(8.0, 8.0)
        .radius(4.0)
        .fill(if is_online {
            theme.success
        } else {
            theme.text_muted
        });

    let mut rail = col()
        .key("workspace-mode-rail")
        .w(148.0)
        .h_full()
        .padding(12.0)
        .gap(6.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .pb(6.0)
                .child(
                    el()
                        .size(28.0, 28.0)
                        .radius(8.0)
                        .center()
                        .fill(theme.accent)
                        .child(
                            text(ws_name.chars().next().unwrap_or('G').to_string())
                                .font(type_::LABEL)
                                .color(theme.text),
                        ),
                )
                .child(text(ws_name).font(type_::TITLE).color(theme.text)),
        )
        .child(
            row()
                .key("connection-status-badge")
                .w_full()
                .px(8.0)
                .py(5.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .fill(theme.surface)
                .child(status_dot)
                .child(text(conn_label).font(type_::LABEL).color(theme.text_muted)),
        )
        .child(
            el()
                .key("nav-search-btn")
                .role("button")
                .label("Search")
                .focusable(true)
                .w_full()
                .px(10.0)
                .py(7.0)
                .radius(6.0)
                .fill(theme.surface)
                .on_press(|s: &mut ClientApp| {
                    s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::Search)));
                })
                .child(text("Search").font(type_::LABEL).color(theme.text)),
        )
        .child(
            el()
                .key("nav-settings-btn")
                .role("button")
                .label("User Settings")
                .focusable(true)
                .w_full()
                .px(10.0)
                .py(7.0)
                .radius(6.0)
                .fill(theme.surface)
                .on_press(|s: &mut ClientApp| {
                    s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::UserSettings)));
                    s.emit_command(BackendCommand::LoadSessions);
                })
                .child(text("User Settings").font(type_::LABEL).color(theme.text)),
        );

    if can_admin || app.state.current_user.is_none() {
        rail = rail.child(
            el()
                .key("nav-admin-btn")
                .role("button")
                .label("Admin Panel")
                .focusable(true)
                .w_full()
                .px(10.0)
                .py(7.0)
                .radius(6.0)
                .fill(theme.surface)
                .on_press(|s: &mut ClientApp| {
                    s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::AdminPanel)));
                    s.emit_command(BackendCommand::LoadAdminData);
                })
                .child(text("Admin Panel").font(type_::LABEL).color(theme.text)),
        );
    }

    rail.child(
        el()
            .key("nav-servers-btn")
            .role("button")
            .label("Servers")
            .focusable(true)
            .w_full()
            .px(10.0)
            .py(7.0)
            .radius(6.0)
            .fill(theme.surface)
            .on_press(|s: &mut ClientApp| {
                s.dispatch(AppAction::Navigate(Screen::ServerPicker));
            })
            .child(text("Servers").font(type_::LABEL).color(theme.text)),
    )
}

fn channel_tree(app: &ClientApp, theme: GridTheme) -> El {
    let mut tree = col()
        .key("channel-tree")
        .w(232.0)
        .h_full()
        .padding(12.0)
        .gap(6.0)
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .pb(4.0)
                .child(text("Channels").font(type_::TITLE).color(theme.text))
                .child(button(
                    "nav-create-channel-btn",
                    "+",
                    theme.surface,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::CreateChannel)));
                    },
                )),
        );

    for ch in app
        .state
        .channels
        .iter()
        .filter(|c| c.category_id.is_none() && !is_dm_kind(c.kind))
    {
        tree = tree.child(channel_row(app, theme, ch));
    }

    for cat in &app.state.categories {
        let cat_id = cat.id;
        let collapsed = app.collapsed_categories.contains(&cat_id);
        let arrow = if collapsed { ">" } else { "v" };
        tree = tree.child(
            el()
                .key(format!("category-toggle-{cat_id}"))
                .role("button")
                .label(format!("{arrow} {}", cat.name))
                .focusable(true)
                .w_full()
                .px(6.0)
                .py(4.0)
                .on_press(move |s: &mut ClientApp| {
                    if !s.collapsed_categories.remove(&cat_id) {
                        s.collapsed_categories.insert(cat_id);
                    }
                })
                .child(
                    text(format!("{arrow} {}", cat.name.to_uppercase()))
                        .font(type_::LABEL)
                        .color(theme.text_muted),
                ),
        );

        if !collapsed {
            for ch in app
                .state
                .channels
                .iter()
                .filter(|c| c.category_id == Some(cat_id) && !is_dm_kind(c.kind))
            {
                tree = tree.child(channel_row(app, theme, ch));
            }
        }
    }

    let dms: Vec<&ChannelDto> = app
        .state
        .channels
        .iter()
        .filter(|c| is_dm_kind(c.kind))
        .collect();
    if !dms.is_empty() {
        tree = tree.child(
            text("Direct Messages")
                .font(type_::TITLE)
                .color(theme.text),
        );
        for dm in dms {
            tree = tree.child(channel_row(app, theme, dm));
        }
    }

    tree
}

fn channel_row(app: &ClientApp, theme: GridTheme, ch: &ChannelDto) -> El {
    let ch_id = ch.id;
    let is_active = app.state.active_channel_id == Some(ch_id);
    let prefix = match ch.kind {
        ChannelKind::PublicText => "#",
        ChannelKind::PrivateText => "lock:",
        ChannelKind::Dm | ChannelKind::GroupDm => "@",
        ChannelKind::VoiceStub => "vol:",
    };
    let view_state = app.state.channel_views.get(&ch_id);
    let unread = view_state.map_or(0, |v| v.unread_count);
    let mentions = view_state.map_or(0, |v| v.mention_count);

    let mut r = row()
        .key(format!("channel-item-{ch_id}"))
        .role("button")
        .label(format!("{prefix} {}", ch.name))
        .focusable(true)
        .w_full()
        .px(10.0)
        .py(6.0)
        .justify_between()
        .center_y()
        .radius(6.0)
        .fill(if is_active {
            theme.surface_hover
        } else {
            theme.sidebar
        })
        .on_press(move |s: &mut ClientApp| {
            s.dispatch(AppAction::SelectChannel(ch_id));
            s.emit_command(BackendCommand::LoadChannelMessages { channel_id: ch_id });
        })
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(text(prefix).font(type_::BODY).color(theme.text_muted))
                .child(text(ch.name.clone()).font(type_::BODY).color(if is_active {
                    theme.text
                } else {
                    theme.text_muted
                })),
        );

    if mentions > 0 {
        r = r.child(badge(
            format!("channel-mention-{ch_id}"),
            format!("@{mentions}"),
            theme.danger,
            theme.text,
        ));
    } else if unread > 0 {
        r = r.child(badge(
            format!("channel-unread-{ch_id}"),
            format!("{unread}"),
            theme.accent,
            theme.text,
        ));
    }

    r
}

fn timeline_pane(app: &ClientApp, theme: GridTheme) -> El {
    let active_channel = app
        .state
        .active_channel_id
        .and_then(|id| app.state.channels.iter().find(|c| c.id == id));

    let header_title = active_channel
        .map(|c| format!("# {}", c.name))
        .unwrap_or_else(|| "Select a channel".to_string());
    let header_topic = active_channel
        .and_then(|c| c.topic.as_deref())
        .unwrap_or("");

    let header = row()
        .key("timeline-header")
        .w_full()
        .px(16.0)
        .py(11.0)
        .justify_between()
        .center_y()
        .fill(theme.bg)
        .border(1.0, theme.border)
        .child(
            row()
                .gap(10.0)
                .center_y()
                .child(text(header_title).font(type_::TITLE).color(theme.text))
                .child(text(header_topic).font(type_::BODY).color(theme.text_muted)),
        )
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(button(
                    "drawer-tab-threads",
                    "Threads",
                    theme.surface,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.dispatch(AppAction::SetRightDrawer(Some(RightDrawerTab::Threads)));
                    },
                ))
                .child(button(
                    "drawer-tab-pins",
                    "Pins",
                    theme.surface,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.dispatch(AppAction::SetRightDrawer(Some(RightDrawerTab::Pins)));
                    },
                ))
                .child(button(
                    "drawer-tab-members",
                    "Members",
                    theme.surface,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.dispatch(AppAction::SetRightDrawer(Some(RightDrawerTab::Members)));
                    },
                )),
        );

    let mut messages_col = col()
        .key("timeline-messages")
        .w_full()
        .grow(1.0)
        .padding(16.0)
        .gap(10.0)
        .scroll(ScrollSpec::stick_bottom())
        .shrink()
        .min_h(0.0);

    if let Some(ch) = active_channel {
        if let Some(cv) = app.state.channel_views.get(&ch.id) {
            if cv.messages.is_empty() && cv.pending.is_empty() {
                messages_col = messages_col.child(
                    col()
                        .key("channel-welcome-empty")
                        .pt(24.0)
                        .gap(6.0)
                        .child(
                            text(format!("Welcome to #{}", ch.name))
                                .font(type_::TITLE)
                                .color(theme.text),
                        )
                        .child(
                            text(format!("This is the start of the #{} channel.", ch.name))
                                .font(type_::BODY)
                                .color(theme.text_muted),
                        ),
                );
            }
            for msg in &cv.messages {
                messages_col = messages_col.child(message_item(app, theme, ch.id, cv, msg));
            }
            for pending in &cv.pending {
                messages_col = messages_col.child(
                    el()
                        .key(format!("pending-msg-{}", pending.client_nonce))
                        .padding(8.0)
                        .radius(6.0)
                        .fill(theme.surface)
                        .child(
                            text(format!(
                                "[Sending] {}",
                                pending.body.as_deref().unwrap_or("")
                            ))
                            .font(type_::BODY)
                            .color(theme.text),
                        ),
                );
            }
        }
    }

    let mut pane = col()
        .key("timeline-pane")
        .grow(1.0)
        .h_full()
        .child(header)
        .child(messages_col);

    if let Some(ch) = active_channel {
        let channel_uploads: Vec<_> = app
            .state
            .uploads
            .iter()
            .filter(|u| u.channel_id == ch.id)
            .collect();
        if !channel_uploads.is_empty() {
            let mut bar = row()
                .key("upload-bar")
                .padding(8.0)
                .gap(8.0)
                .fill(theme.surface);
            for up in channel_uploads {
                let status_str = match &up.status {
                    UploadItemStatus::Queued => "Queued".to_string(),
                    UploadItemStatus::Uploading => {
                        format!("{}/{} B", up.bytes_uploaded, up.total_bytes)
                    }
                    UploadItemStatus::Completed { .. } => "Ready".to_string(),
                    UploadItemStatus::Failed { error } => format!("Failed: {error}"),
                };
                bar = bar.child(badge(
                    format!("upload-item-{}", up.local_id),
                    format!("{} ({status_str})", up.filename),
                    theme.bg,
                    theme.text,
                ));
            }
            pane = pane.child(bar);
        }

        pane = pane.child(composer_bar(app, theme, ch.id));
    }

    pane
}

fn message_item(
    app: &ClientApp,
    theme: GridTheme,
    channel_id: ChannelId,
    cv: &ChannelViewState,
    msg: &MessageDto,
) -> El {
    let author_name = app
        .state
        .users
        .get(&msg.author_id)
        .map(|u| u.display_name.as_str())
        .unwrap_or("Unknown");

    let mut card = col()
        .key(format!("msg-{}", msg.id))
        .padding(10.0)
        .radius(6.0)
        .fill(theme.surface)
        .gap(6.0);

    if let Some(reply_id) = msg.reply_to_id {
        let snippet = cv
            .messages
            .iter()
            .find(|m| m.id == reply_id)
            .and_then(|m| m.body.as_deref())
            .unwrap_or("Original message");
        card = card.child(
            text(format!("Replying to: {snippet}"))
                .font(type_::BODY)
                .color(theme.accent),
        );
    }

    card = card.child(
        text(format!("{author_name} ({})", msg.created_at))
            .font(type_::BODY)
            .color(theme.text),
    );

    if let Some(body) = &msg.body {
        card = card.child(render_markdown_body(theme, msg.id.to_string(), body));
    } else if msg.ciphertext.is_some() {
        card = card.child(
            text("[Encrypted message]")
                .font(type_::BODY)
                .color(theme.accent),
        );
    }

    if !msg.attachment_ids.is_empty() {
        let mut attachments_row = row().gap(6.0);
        for att_id in &msg.attachment_ids {
            attachments_row = attachments_row.child(badge(
                format!("attachment-preview-{att_id}"),
                format!("[Attachment {att_id}]"),
                theme.bg,
                theme.text,
            ));
        }
        card = card.child(attachments_row);
    }

    let mut actions_row = row().gap(6.0);
    for reaction in &msg.reactions {
        let emoji = reaction.emoji.clone();
        let msg_id = msg.id;
        let reacted = reaction.me;
        actions_row = actions_row.child(button(
            format!("reaction-{msg_id}-{}", reaction.emoji),
            format!("{} {}", reaction.emoji, reaction.count),
            if reacted { theme.accent } else { theme.bg },
            theme.text,
            move |s: &mut ClientApp| {
                s.emit_command(BackendCommand::ToggleReaction {
                    message_id: msg_id,
                    emoji: emoji.clone(),
                    remove: reacted,
                });
            },
        ));
    }

    let msg_id = msg.id;
    let msg_clone = msg.clone();
    let thread_label = if msg.reply_count > 0 {
        format!("{} replies", msg.reply_count)
    } else {
        "Thread".to_string()
    };

    actions_row = actions_row
        .child(button(
            format!("thread-open-{msg_id}"),
            thread_label,
            theme.bg,
            theme.text,
            move |s: &mut ClientApp| {
                s.dispatch(AppAction::OpenThread {
                    channel_id,
                    root_message_id: msg_id,
                    root_message: Some(msg_clone.clone()),
                });
                s.emit_command(BackendCommand::OpenThread {
                    root_message_id: msg_id,
                });
            },
        ))
        .child(button(
            format!("reply-btn-{msg_id}"),
            "Reply",
            theme.bg,
            theme.text,
            move |s: &mut ClientApp| {
                s.dispatch(AppAction::SetReplyTo {
                    channel_id,
                    reply_to: Some(msg_id),
                });
            },
        ));

    card.child(actions_row)
}

fn render_markdown_body(theme: GridTheme, key_prefix: String, body: &str) -> El {
    let mut container = col().key(format!("md-{key_prefix}")).gap(4.0);
    let mut in_code = false;
    let mut code_buf = String::new();
    let mut block_idx = 0usize;

    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            if in_code {
                container = container.child(
                    el()
                        .key(format!("md-code-{key_prefix}-{block_idx}"))
                        .padding(8.0)
                        .radius(4.0)
                        .fill(theme.bg)
                        .child(text(code_buf.clone()).font(type_::BODY).color(theme.text)),
                );
                code_buf.clear();
                block_idx += 1;
                in_code = false;
            } else {
                in_code = true;
            }
            continue;
        }
        if in_code {
            if !code_buf.is_empty() {
                code_buf.push('\n');
            }
            code_buf.push_str(line);
        } else {
            container = container.child(text(line).font(type_::BODY).color(theme.text));
        }
    }

    if in_code && !code_buf.is_empty() {
        container = container.child(
            el()
                .key(format!("md-code-{key_prefix}-{block_idx}"))
                .padding(8.0)
                .radius(4.0)
                .fill(theme.bg)
                .child(text(code_buf).font(type_::BODY).color(theme.text)),
        );
    }

    container
}

fn composer_bar(app: &ClientApp, theme: GridTheme, channel_id: ChannelId) -> El {
    let can_send = app.state.current_user.is_none()
        || can_in_channel(&app.state, channel_id, Permission::SEND_MESSAGES);
    let cv = app.state.channel_views.get(&channel_id);
    let replying_to = cv.and_then(|v| v.reply_to);

    let mut bar = col()
        .key("composer-bar")
        .w_full()
        .px(16.0)
        .pb(14.0)
        .pt(4.0)
        .gap(6.0)
        .fill(theme.bg);

    if let Some(reply_id) = replying_to {
        bar = bar.child(
            row()
                .gap(8.0)
                .child(
                    text(format!("Replying to {reply_id}"))
                        .font(type_::BODY)
                        .color(theme.accent),
                )
                .child(button(
                    "composer-cancel-reply",
                    "Cancel",
                    theme.bg,
                    theme.text,
                    move |s: &mut ClientApp| {
                        s.dispatch(AppAction::SetReplyTo {
                            channel_id,
                            reply_to: None,
                        });
                    },
                )),
        );
    }

    let send_label = if can_send { "Send" } else { "Read Only" };
    bar.child(
        row()
            .w_full()
            .padding(6.0)
            .gap(8.0)
            .center_y()
            .radius(10.0)
            .fill(theme.surface)
            .border(1.0, theme.border)
            .child(
                text_input(&app.composer_edit, type_::BODY)
                    .key("composer-input")
                    .label("Message composer")
                    .placeholder("Write a message...", theme.text_muted)
                    .color(theme.text)
                    .grow(1.0)
                    .padding(8.0)
                    .radius(6.0)
                    .fill(theme.surface)
                    .on_edit(|s: &mut ClientApp| &mut s.composer_edit)
                    .on_submit(move |s: &mut ClientApp, _| {
                        if can_send {
                            s.send_channel_draft(channel_id);
                        }
                    }),
            )
            .child(button(
                "composer-send-btn",
                send_label,
                theme.accent,
                theme.text,
                move |s: &mut ClientApp| {
                    if can_send {
                        s.send_channel_draft(channel_id);
                    }
                },
            )),
    )
}

fn right_drawer(app: &ClientApp, theme: GridTheme) -> El {
    if let Some(td) = &app.state.thread_drawer {
        return thread_drawer_view(theme, td);
    }

    match app.state.right_drawer {
        Some(RightDrawerTab::Pins) => pins_drawer_view(app, theme),
        Some(RightDrawerTab::Members) => members_drawer_view(app, theme),
        Some(RightDrawerTab::Threads) | None => col()
            .key("thread-drawer")
            .size(300.0, 820.0)
            .padding(12.0)
            .gap(8.0)
            .fill(theme.surface)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .shrink()
            .min_h(0.0)
            .child(text("Threads").font(type_::TITLE).color(theme.text))
            .child(
                text("Select a message's Thread button to view replies.")
                    .font(type_::BODY)
                    .color(theme.text),
            ),
    }
}

fn thread_drawer_view(theme: GridTheme, td: &ThreadDrawerState) -> El {
    let mut col_el = col()
        .key("thread-drawer")
        .size(300.0, 820.0)
        .padding(12.0)
        .gap(8.0)
        .fill(theme.surface)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(
            row()
                .gap(8.0)
                .child(text("Thread").font(type_::TITLE).color(theme.text))
                .child(button(
                    "thread-drawer-close",
                    "Close",
                    theme.bg,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.dispatch(AppAction::CloseThread);
                    },
                )),
        );

    if let Some(root) = &td.root_message {
        col_el = col_el.child(
            el()
                .key("thread-root-message")
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .child(
                    text(root.body.as_deref().unwrap_or("[Encrypted]"))
                        .font(type_::BODY)
                        .color(theme.text),
                ),
        );
    }

    for reply in &td.replies {
        col_el = col_el.child(
            el()
                .key(format!("thread-reply-{}", reply.id))
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .child(
                    text(reply.body.as_deref().unwrap_or("[Encrypted]"))
                        .font(type_::BODY)
                        .color(theme.text),
                ),
        );
    }

    col_el
}

fn pins_drawer_view(app: &ClientApp, theme: GridTheme) -> El {
    let mut col_el = col()
        .key("pins-drawer")
        .size(300.0, 820.0)
        .padding(12.0)
        .gap(8.0)
        .fill(theme.surface)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(text("Pinned Messages").font(type_::TITLE).color(theme.text));

    let pins = app
        .state
        .active_channel_id
        .and_then(|id| app.state.pins.get(&id))
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    if pins.is_empty() {
        col_el = col_el.child(
            text("No pinned messages in this channel.")
                .font(type_::BODY)
                .color(theme.text),
        );
    } else {
        for pin in pins {
            col_el = col_el.child(
                el()
                    .key(format!("pin-{}", pin.message.id))
                    .padding(8.0)
                    .radius(6.0)
                    .fill(theme.bg)
                    .child(
                        text(pin.message.body.as_deref().unwrap_or("[Encrypted]"))
                            .font(type_::BODY)
                            .color(theme.text),
                    ),
            );
        }
    }

    col_el
}

fn members_drawer_view(app: &ClientApp, theme: GridTheme) -> El {
    let mut col_el = col()
        .key("members-drawer")
        .size(300.0, 820.0)
        .padding(12.0)
        .gap(8.0)
        .fill(theme.surface)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(text("Members").font(type_::TITLE).color(theme.text));

    for user in app.state.users.values() {
        let status = match user.status_mode {
            StatusMode::Online => "Online",
            StatusMode::Idle => "Idle",
            StatusMode::Dnd => "DND",
            StatusMode::Invisible => "Offline",
        };
        let custom = user
            .custom_status
            .as_deref()
            .map(|c| format!(" — {c}"))
            .unwrap_or_default();
        col_el = col_el.child(
            el()
                .key(format!("member-{}", user.id))
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .child(
                    text(format!("{} [{status}]{custom}", user.display_name))
                        .font(type_::BODY)
                        .color(theme.text),
                ),
        );
    }

    col_el
}

fn is_dm_kind(kind: ChannelKind) -> bool {
    matches!(kind, ChannelKind::Dm | ChannelKind::GroupDm)
}
