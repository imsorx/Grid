use crate::app::{BackendCommand, ClientApp, SettingsTab};
use crate::ui::theme::{
    GridTheme, avatar_circle, badge, button, glyph, icons, status_dot, window_titlebar,
};
use grid_client_core::state::{
    ActiveModal, AppAction, ChannelViewState, ConnectionStatus, PendingStatus, RightDrawerTab,
    ThreadDrawerState, UploadItemStatus, can_in_channel,
};
use grid_proto::models::{ChannelDto, ChannelKind, MessageDto, StatusMode};
use grid_proto::permissions::Permission;
use grid_proto::ChannelId;
use rune::tok::type_;
use rune::{Edge, El, ScrollSpec, TextStyle, Transition, col, el, row, text, text_input};
use rune_kit::{Markdown, MarkdownStyle};

/// Renders the main Workspace shell: integrated custom titlebar, unified sidebar,
/// message timeline + composer, and contextual right inspector.
pub fn view(app: &ClientApp, theme: GridTheme) -> El {
    let mut body = row()
        .key("workspace-body")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .child(unified_sidebar(app, theme))
        .child(el().w(1.0).h_full().fill(theme.border))
        .child(timeline_pane(app, theme));

    if app.state.thread_drawer.is_some() || app.state.right_drawer.is_some() {
        body = body.child(
            right_drawer(app, theme).transition(Transition::move_edge(Edge::Trailing)),
        );
    }

    col()
        .key("workspace-shell")
        .w_full()
        .h_full()
        .child(workspace_titlebar(app, theme))
        .child(body)
}

fn workspace_titlebar(app: &ClientApp, theme: GridTheme) -> El {
    let workspace_name = app
        .state
        .workspace
        .as_ref()
        .map(|w| w.name.as_str())
        .unwrap_or("Grid Workspace");

    let host_label = app
        .state
        .profiles
        .iter()
        .find(|p| Some(p.id) == app.state.active_profile_id)
        .map(|p| {
            p.base_url
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .to_string()
        })
        .unwrap_or_else(|| "LAN".to_string());

    let is_online = matches!(app.state.connection, ConnectionStatus::Connected);
    let display_name = app
        .state
        .current_user
        .as_ref()
        .map(|u| u.display_name.as_str())
        .unwrap_or("Guest");

    let leading = row()
        .gap(12.0)
        .center_y()
        .child(
            row()
                .gap(7.0)
                .center_y()
                .child(glyph(&icons::GRID_LOGO, 16.0, theme.accent))
                .child(
                    text("Grid")
                        .font(TextStyle::new(13.5, 600.0))
                        .color(theme.text),
                ),
        )
        .child(el().w(1.0).h(16.0).fill(theme.border))
        .child(
            row()
                .key("nav-servers-btn")
                .role("button")
                .label("Switch Server")
                .focusable(true)
                .gap(7.0)
                .center_y()
                .px(8.0)
                .py(4.0)
                .radius(6.0)
                .hover(theme.surface_hover)
                .on_press(|s: &mut ClientApp| {
                    s.dispatch(AppAction::SetActiveModal(Some(
                        ActiveModal::ServerSwitcher,
                    )));
                })
                .child(status_dot(
                    if is_online { theme.accent } else { theme.warning },
                    7.0,
                ))
                .child(
                    text(workspace_name)
                        .font(TextStyle::new(12.5, 600.0))
                        .color(theme.text),
                )
                .child(
                    text(host_label)
                        .font(TextStyle::new(11.0, 400.0))
                        .color(theme.text_muted),
                )
                .child(glyph(
                    &icons::SHIELD,
                    12.0,
                    if is_online { theme.accent } else { theme.warning },
                ))
                .child(if is_online {
                    el()
                } else {
                    badge(
                        "conn-status-badge",
                        match app.state.connection {
                            ConnectionStatus::Connecting => "Connecting...",
                            ConnectionStatus::Reconnecting => "Reconnecting...",
                            ConnectionStatus::Disconnected => "Offline",
                            ConnectionStatus::Connected => "",
                        },
                        theme.warning.alpha(0.18),
                        theme.warning,
                    )
                }),
        );

    let center_search = row()
        .key("nav-search-btn")
        .role("button")
        .label("Search messages and files")
        .focusable(true)
        .w(340.0)
        .h(28.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .fill(theme.surface)
        .hover(theme.surface_hover)
        .border(1.0, theme.border)
        .on_press(|s: &mut ClientApp| {
            s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::Search)));
        })
        .child(glyph(&icons::SEARCH, 13.0, theme.text_muted))
        .child(
            text(if cfg!(target_os = "macos") {
                "[⌘K] Search messages, files, peers..."
            } else {
                "[Ctrl+K] Search messages, files, peers..."
            })
            .font(TextStyle::new(11.5, 400.0))
            .color(theme.text_muted)
            .truncate(),
        );

    let trailing = row()
        .gap(8.0)
        .center_y()
        .child(
            el()
                .key("titlebar-profile-btn")
                .role("button")
                .label("Open User Settings")
                .focusable(true)
                .on_press(|s: &mut ClientApp| {
                    s.settings_tab = SettingsTab::Profile;
                    s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::UserSettings)));
                    s.emit_command(BackendCommand::LoadSessions);
                })
                .child(avatar_circle(
                    display_name,
                    26.0,
                    theme.surface_hover,
                    theme.text,
                )),
        );

    window_titlebar(
        "workspace-titlebar",
        theme,
        leading,
        Some(center_search),
        Some(trailing),
    )
}

fn unified_sidebar(app: &ClientApp, theme: GridTheme) -> El {
    let display_name = app
        .state
        .current_user
        .as_ref()
        .map(|u| u.display_name.as_str())
        .unwrap_or("Guest");

    let is_online = matches!(app.state.connection, ConnectionStatus::Connected);

    let can_admin = app.state.current_user.as_ref().is_some_and(|u| {
        u.roles.iter().any(|r| {
            r.name == "Admin"
                || r.permissions.contains(Permission::MANAGE_WORKSPACE)
                || r.permissions.contains(Permission::MANAGE_ROLES)
                || r.permissions.contains(Permission::APPROVE_MEMBERS)
        })
    });
    let can_manage_channels = app.state.current_user.as_ref().is_none_or(|u| {
        u.roles.iter().any(|r| {
            r.name == "Admin" || r.permissions.contains(Permission::MANAGE_CHANNELS)
        })
    });

    let mut channels_header_actions = row().gap(4.0).center_y();
    if can_manage_channels {
        channels_header_actions = channels_header_actions
            .child(
                el()
                    .key("nav-create-category-btn")
                    .role("button")
                    .label("Create Section")
                    .focusable(true)
                    .size(22.0, 22.0)
                    .center()
                    .radius(5.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .on_press(|s: &mut ClientApp| {
                        s.dispatch(AppAction::SetActiveModal(Some(
                            ActiveModal::CreateCategory,
                        )));
                    })
                    .child(glyph(&icons::FOLDER_PLUS, 13.0, theme.text_muted)),
            )
            .child(
                el()
                    .key("nav-create-channel-btn")
                    .role("button")
                    .label("Create Channel")
                    .focusable(true)
                    .size(22.0, 22.0)
                    .center()
                    .radius(5.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .on_press(|s: &mut ClientApp| {
                        s.create_channel_private = false;
                        s.create_channel_category_id =
                            s.state.categories.first().map(|c| c.id);
                        s.dispatch(AppAction::SetActiveModal(Some(
                            ActiveModal::CreateChannel,
                        )));
                    })
                    .child(glyph(&icons::PLUS, 13.0, theme.text_muted)),
            );
    }

    let mut channels_list = col()
        .key("channel-tree")
        .w_full()
        .grow(1.0)
        .padding(12.0)
        .gap(4.0)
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
                .child(
                    text("CHANNELS")
                        .font(TextStyle::new(11.0, 600.0))
                        .color(theme.text_muted),
                )
                .child(channels_header_actions),
        );

    for cat in &app.state.categories {
        let cat_id = cat.id;
        let collapsed = app.collapsed_categories.contains(&cat_id);
        let chevron = if collapsed {
            &icons::CHEVRON_RIGHT
        } else {
            &icons::CHEVRON_DOWN
        };
        channels_list = channels_list.child(
            row()
                .key(format!("category-toggle-{cat_id}"))
                .role("button")
                .label(cat.name.clone())
                .focusable(true)
                .w_full()
                .px(6.0)
                .pt(8.0)
                .pb(2.0)
                .gap(4.0)
                .center_y()
                .on_press(move |s: &mut ClientApp| {
                    if !s.collapsed_categories.remove(&cat_id) {
                        s.collapsed_categories.insert(cat_id);
                    }
                })
                .child(glyph(chevron, 11.0, theme.text_muted))
                .child(
                    text(cat.name.to_uppercase())
                        .font(TextStyle::new(10.5, 600.0))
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
                channels_list = channels_list.child(channel_row(app, theme, ch));
            }
        }
    }

    let uncategorized: Vec<&ChannelDto> = app
        .state
        .channels
        .iter()
        .filter(|c| c.category_id.is_none() && !is_dm_kind(c.kind))
        .collect();
    if !uncategorized.is_empty() {
        channels_list = channels_list.child(
            el().px(6.0).pt(8.0).pb(2.0).child(
                text("OTHER CHANNELS")
                    .font(TextStyle::new(10.5, 600.0))
                    .color(theme.text_muted),
            ),
        );
        for ch in uncategorized {
            channels_list = channels_list.child(channel_row(app, theme, ch));
        }
    }

    let dms: Vec<&ChannelDto> = app
        .state
        .channels
        .iter()
        .filter(|c| is_dm_kind(c.kind))
        .collect();
    channels_list = channels_list.child(
        row()
            .w_full()
            .justify_between()
            .center_y()
            .pt(12.0)
            .pb(2.0)
            .child(
                text("DIRECT MESSAGES")
                    .font(TextStyle::new(11.0, 600.0))
                    .color(theme.text_muted),
            )
            .child(
                el()
                    .key("nav-create-dm-btn")
                    .role("button")
                    .label("New Direct Message")
                    .focusable(true)
                    .size(22.0, 22.0)
                    .center()
                    .radius(5.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .on_press(|s: &mut ClientApp| {
                        s.dm_filter.clear();
                        s.dm_selected_users.clear();
                        s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::NewDm)));
                    })
                    .child(glyph(&icons::PLUS, 13.0, theme.text_muted)),
            ),
    );
    if dms.is_empty() {
        channels_list = channels_list.child(
            el().px(6.0).py(4.0).child(
                text("No DMs yet — click + to start")
                    .font(TextStyle::new(11.0, 400.0))
                    .color(theme.text_muted),
            ),
        );
    } else {
        for dm in dms {
            channels_list = channels_list.child(channel_row(app, theme, dm));
        }
    }

    let mut footer_actions = row().gap(4.0).center_y();
    if can_admin || app.state.current_user.is_none() {
        footer_actions = footer_actions.child(
            el()
                .key("nav-admin-btn")
                .role("button")
                .label("Admin Panel")
                .focusable(true)
                .size(26.0, 26.0)
                .center()
                .radius(6.0)
                .fill(theme.surface)
                .hover(theme.surface_hover)
                .on_press(|s: &mut ClientApp| {
                    s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::AdminPanel)));
                    s.emit_command(BackendCommand::LoadAdminData);
                })
                .child(glyph(&icons::SHIELD, 13.0, theme.accent)),
        );
    }
    footer_actions = footer_actions
        .child(
            el()
                .key("nav-settings-btn")
                .role("button")
                .label("User Settings")
                .focusable(true)
                .size(26.0, 26.0)
                .center()
                .radius(6.0)
                .fill(theme.surface)
                .hover(theme.surface_hover)
                .on_press(|s: &mut ClientApp| {
                    s.settings_tab = SettingsTab::Appearance;
                    s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::UserSettings)));
                    s.emit_command(BackendCommand::LoadSessions);
                })
                .child(glyph(&icons::GEAR, 13.0, theme.text_muted)),
        )
        .child(
            el()
                .key("nav-logout-btn")
                .role("button")
                .label("Sign Out")
                .focusable(true)
                .size(26.0, 26.0)
                .center()
                .radius(6.0)
                .fill(theme.surface)
                .hover(theme.surface_hover)
                .on_press(|s: &mut ClientApp| s.emit_command(BackendCommand::Logout))
                .child(glyph(&icons::LOGOUT, 13.0, theme.danger)),
        );

    let user_footer = row()
        .key("sidebar-profile-card")
        .w_full()
        .px(12.0)
        .py(10.0)
        .justify_between()
        .center_y()
        .child(
            row()
                .role("button")
                .label("Open Profile")
                .focusable(true)
                .gap(9.0)
                .center_y()
                .on_press(|s: &mut ClientApp| {
                    s.settings_tab = SettingsTab::Profile;
                    s.dispatch(AppAction::SetActiveModal(Some(ActiveModal::UserSettings)));
                    s.emit_command(BackendCommand::LoadSessions);
                })
                .child(avatar_circle(
                    display_name,
                    30.0,
                    theme.surface_hover,
                    theme.text,
                ))
                .child(
                    col()
                        .gap(1.0)
                        .child(
                            text(display_name)
                                .font(TextStyle::new(12.5, 600.0))
                                .color(theme.text)
                                .truncate(),
                        )
                        .child(
                            row()
                                .gap(5.0)
                                .center_y()
                                .child(status_dot(
                                    if is_online {
                                        theme.accent
                                    } else {
                                        theme.text_muted
                                    },
                                    6.0,
                                ))
                                .child(
                                    text(if is_online { "Active" } else { "Connecting" })
                                        .font(TextStyle::new(10.5, 400.0))
                                        .color(theme.text_muted),
                                ),
                        ),
                ),
        )
        .child(footer_actions);

    col()
        .key("workspace-sidebar")
        .w(248.0)
        .h_full()
        .fill(theme.sidebar)
        .child(channels_list)
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(user_footer)
}

fn channel_display_name(app: &ClientApp, ch: &ChannelDto) -> String {
    if !is_dm_kind(ch.kind) {
        return ch.name.clone();
    }
    let my_name = app
        .state
        .current_user
        .as_ref()
        .map(|u| u.username.as_str())
        .unwrap_or("");
    let parts: Vec<&str> = ch
        .name
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() >= 2 && !my_name.is_empty() {
        let others: Vec<String> = parts
            .iter()
            .copied()
            .filter(|p| *p != my_name)
            .map(|uname| {
                app.state
                    .users
                    .values()
                    .find(|u| u.username == uname)
                    .map(|u| u.display_name.clone())
                    .unwrap_or_else(|| uname.to_string())
            })
            .collect();
        if !others.is_empty() {
            return others.join(", ");
        }
    }
    ch.name.clone()
}

fn channel_row(app: &ClientApp, theme: GridTheme, ch: &ChannelDto) -> El {
    let ch_id = ch.id;
    let is_active = app.state.active_channel_id == Some(ch_id);
    let kind_icon = match ch.kind {
        ChannelKind::PublicText => &icons::HASH,
        ChannelKind::PrivateText => &icons::LOCK,
        ChannelKind::Dm | ChannelKind::GroupDm => &icons::AT,
        ChannelKind::VoiceStub => &icons::VOLUME,
    };
    let display_name = channel_display_name(app, ch);
    let view_state = app.state.channel_views.get(&ch_id);
    let unread = view_state.map_or(0, |v| v.unread_count);
    let mentions = view_state.map_or(0, |v| v.mention_count);

    let mut r = row()
        .key(format!("channel-item-{ch_id}"))
        .role("button")
        .label(display_name.clone())
        .focusable(true)
        .w_full()
        .h(32.0)
        .pr(8.0)
        .justify_between()
        .center_y()
        .radius(6.0)
        .fill(if is_active {
            theme.surface
        } else {
            theme.sidebar
        })
        .hover(theme.surface_hover)
        .transition(Transition::none())
        .on_press(move |s: &mut ClientApp| {
            s.switch_channel(ch_id);
        })
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(el().w(3.0).h(16.0).radius(2.0).fill(if is_active {
                    theme.accent
                } else {
                    theme.sidebar
                }))
                .child(glyph(
                    kind_icon,
                    13.0,
                    if is_active {
                        theme.accent
                    } else {
                        theme.text_muted
                    },
                ))
                .child(
                    text(display_name)
                        .font(TextStyle::new(13.0, if is_active { 600.0 } else { 400.0 }))
                        .color(if is_active {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .truncate(),
                ),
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
            theme.accent_dim,
            theme.accent,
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
        .map(|c| {
            let name = channel_display_name(app, c);
            if is_dm_kind(c.kind) {
                format!("@{name}")
            } else {
                format!("#{name}")
            }
        })
        .unwrap_or_else(|| "Select a channel".to_string());
    let header_topic = active_channel
        .and_then(|c| c.topic.as_deref())
        .unwrap_or("");
    let member_count = app.state.users.len();

    let header_icon_btn = |key: &'static str,
                           label: &'static str,
                           ic: &'static rune::Icon,
                           active: bool,
                           on_press: fn(&mut ClientApp)| {
        el()
            .key(key)
            .role("button")
            .label(label)
            .focusable(true)
            .size(30.0, 28.0)
            .center()
            .radius(6.0)
            .fill(if active { theme.surface } else { theme.bg })
            .border(1.0, if active { theme.border } else { theme.bg })
            .on_press(on_press)
            .child(glyph(
                ic,
                14.0,
                if active { theme.text } else { theme.text_muted },
            ))
    };

    let mut title_col = col().gap(2.0).child(
        text(header_title)
            .font(TextStyle::new(15.0, 600.0))
            .color(theme.text),
    );
    if !header_topic.is_empty() {
        title_col = title_col.child(
            text(header_topic)
                .font(TextStyle::new(11.5, 400.0))
                .color(theme.text_muted),
        );
    }

    let can_manage_active_channel = active_channel.is_some_and(|ch| {
        !is_dm_kind(ch.kind)
            && app.state.current_user.as_ref().is_none_or(|u| {
                u.roles.iter().any(|r| {
                    r.name == "Admin" || r.permissions.contains(Permission::MANAGE_CHANNELS)
                })
            })
    });

    let mut header_actions = row()
        .gap(6.0)
        .center_y()
        .child(header_icon_btn(
            "drawer-tab-threads",
            "Threads",
            &icons::THREAD,
            app.state.right_drawer == Some(RightDrawerTab::Threads)
                && app.state.thread_drawer.is_none(),
            |s: &mut ClientApp| {
                s.dispatch(AppAction::CloseThread);
                let next = if s.state.right_drawer == Some(RightDrawerTab::Threads) {
                    None
                } else {
                    Some(RightDrawerTab::Threads)
                };
                s.dispatch(AppAction::SetRightDrawer(next));
            },
        ))
        .child(header_icon_btn(
            "drawer-tab-pins",
            "Pinned Items",
            &icons::PIN,
            app.state.right_drawer == Some(RightDrawerTab::Pins)
                && app.state.thread_drawer.is_none(),
            |s: &mut ClientApp| {
                s.dispatch(AppAction::CloseThread);
                let next = if s.state.right_drawer == Some(RightDrawerTab::Pins) {
                    None
                } else {
                    Some(RightDrawerTab::Pins)
                };
                if next == Some(RightDrawerTab::Pins) {
                    if let Some(cid) = s.state.active_channel_id {
                        s.emit_command(BackendCommand::LoadPins { channel_id: cid });
                    }
                }
                s.dispatch(AppAction::SetRightDrawer(next));
            },
        ))
        .child({
            let active = app.state.right_drawer == Some(RightDrawerTab::Members)
                && app.state.thread_drawer.is_none();
            row()
                .key("drawer-tab-members")
                .role("button")
                .label("Members")
                .focusable(true)
                .h(28.0)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(6.0)
                .fill(if active { theme.surface } else { theme.bg })
                .hover(theme.surface_hover)
                .border(1.0, if active { theme.border } else { theme.bg })
                .on_press(|s: &mut ClientApp| {
                    s.dispatch(AppAction::CloseThread);
                    let next = if s.state.right_drawer == Some(RightDrawerTab::Members) {
                        None
                    } else {
                        Some(RightDrawerTab::Members)
                    };
                    s.dispatch(AppAction::SetRightDrawer(next));
                })
                .child(glyph(
                    &icons::USERS,
                    14.0,
                    if active { theme.text } else { theme.text_muted },
                ))
                .child(
                    text(format!("{member_count}"))
                        .font(TextStyle::new(11.5, 600.0))
                        .color(if active { theme.text } else { theme.text_muted }),
                )
        });

    if can_manage_active_channel {
        if let Some(ch) = active_channel {
            let ch_id = ch.id;
            let ch_name = ch.name.clone();
            let ch_topic = ch.topic.clone().unwrap_or_default();
            let ch_slowmode = ch.slowmode_secs;
            header_actions = header_actions.child(
                el()
                    .key("channel-settings-btn")
                    .role("button")
                    .label("Channel Settings")
                    .focusable(true)
                    .size(28.0, 28.0)
                    .center()
                    .radius(6.0)
                    .fill(theme.bg)
                    .hover(theme.surface_hover)
                    .on_press(move |s: &mut ClientApp| {
                        s.channel_settings_for = Some(ch_id);
                        s.channel_settings_name = rune::TextEdit::new(ch_name.clone());
                        s.channel_settings_topic = rune::TextEdit::new(ch_topic.clone());
                        s.channel_settings_slowmode =
                            rune::TextEdit::new(format!("{ch_slowmode}"));
                        s.dispatch(AppAction::SetActiveModal(Some(
                            ActiveModal::ChannelSettings(ch_id),
                        )));
                    })
                    .child(glyph(&icons::GEAR, 14.0, theme.text_muted)),
            );
        }
    }

    let header = row()
        .key("timeline-header")
        .w_full()
        .px(18.0)
        .py(10.0)
        .justify_between()
        .center_y()
        .fill(theme.bg)
        .child(title_col)
        .child(header_actions);

    let mut messages_col = col()
        .key("timeline-messages")
        .w_full()
        .grow(1.0)
        .px(20.0)
        .py(14.0)
        .gap(14.0)
        .scroll(ScrollSpec::stick_bottom())
        .shrink()
        .min_h(0.0);

    if let Some(ch) = active_channel {
        if let Some(cv) = app.state.channel_views.get(&ch.id) {
            if cv.has_more_before {
                let first_id = cv.messages.first().map(|m| m.id);
                let loading_older = cv.loading_older;
                let cid = ch.id;
                messages_col = messages_col.child(
                    row().w_full().center().child(
                        button(
                            "timeline-load-older",
                            if loading_older {
                                "Loading older messages..."
                            } else {
                                "Load older messages"
                            },
                            theme.surface,
                            theme.text_muted,
                            move |s: &mut ClientApp| {
                                if !loading_older {
                                    if let Some(before) = first_id {
                                        s.emit_command(BackendCommand::LoadOlderMessages {
                                            channel_id: cid,
                                            before,
                                        });
                                    }
                                }
                            },
                        ),
                    ),
                );
            }
            if cv.messages.is_empty() && cv.pending.is_empty() {
                let dname = channel_display_name(app, ch);
                let (welcome_title, welcome_sub) = if is_dm_kind(ch.kind) {
                    (
                        format!("Conversation with @{dname}"),
                        format!("This is the beginning of your direct message history with @{dname}."),
                    )
                } else {
                    (
                        format!("Welcome to #{dname}"),
                        format!("This is the start of the #{dname} channel."),
                    )
                };
                messages_col = messages_col.child(
                    col()
                        .key("channel-welcome-empty")
                        .pt(28.0)
                        .gap(6.0)
                        .child(
                            text(welcome_title)
                                .font(TextStyle::new(18.0, 600.0))
                                .color(theme.text),
                        )
                        .child(
                            text(welcome_sub)
                                .font(type_::BODY)
                                .color(theme.text_muted),
                        ),
                );
            }
            let local_offset =
                time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
            let today_local = time::OffsetDateTime::now_utc()
                .to_offset(local_offset)
                .date();
            let mut prev_date: Option<time::Date> = None;
            for (idx, msg) in cv.messages.iter().enumerate() {
                let msg_date = msg.created_at.to_offset(local_offset).date();
                if prev_date != Some(msg_date) {
                    prev_date = Some(msg_date);
                    let date_label = if msg_date == today_local {
                        "Today".to_string()
                    } else if msg_date.next_day() == Some(today_local) {
                        "Yesterday".to_string()
                    } else {
                        format!(
                            "{:04}-{:02}-{:02}",
                            msg_date.year(),
                            u8::from(msg_date.month()),
                            msg_date.day()
                        )
                    };
                    messages_col = messages_col.child(
                        row()
                            .w_full()
                            .center_y()
                            .gap(10.0)
                            .py(4.0)
                            .child(el().grow(1.0).h(1.0).fill(theme.border))
                            .child(
                                text(date_label)
                                    .font(TextStyle::new(10.5, 600.0))
                                    .color(theme.text_muted),
                            )
                            .child(el().grow(1.0).h(1.0).fill(theme.border)),
                    );
                }
                let grouped = idx > 0 && {
                    let prev = &cv.messages[idx - 1];
                    prev.author_id == msg.author_id
                        && msg.reply_to_id.is_none()
                        && prev.created_at.to_offset(local_offset).date() == msg_date
                        && (msg.created_at - prev.created_at).whole_seconds().abs() < 300
                };
                messages_col = messages_col.child(message_item(app, theme, ch.id, cv, msg, grouped));
            }
            for pending in &cv.pending {
                let cid = pending.channel_id;
                let nonce = pending.client_nonce.clone();
                let body_text = pending.body.clone().unwrap_or_default();
                let reply_to_id = pending.reply_to_id;
                let thread_root_id = pending.thread_root_id;
                let attachment_ids = pending.attachment_ids.clone();

                let mut pending_row = row()
                    .key(format!("pending-msg-{}", pending.client_nonce))
                    .w_full()
                    .padding(10.0)
                    .gap(8.0)
                    .justify_between()
                    .center_y()
                    .radius(8.0)
                    .fill(theme.surface)
                    .border(
                        1.0,
                        match &pending.status {
                            PendingStatus::Sending => theme.border,
                            PendingStatus::Failed(_) => theme.danger,
                        },
                    );
                match &pending.status {
                    PendingStatus::Sending => {
                        pending_row = pending_row.child(
                            text(format!("[Sending] {body_text}"))
                                .font(type_::BODY)
                                .color(theme.text_muted),
                        );
                    }
                    PendingStatus::Failed(err) => {
                        let nonce_retry = nonce.clone();
                        let body_retry = body_text.clone();
                        let atts_retry = attachment_ids.clone();
                        pending_row = pending_row
                            .child(
                                col()
                                    .grow(1.0)
                                    .gap(2.0)
                                    .child(
                                        text(body_text)
                                            .font(type_::BODY)
                                            .color(theme.text),
                                    )
                                    .child(
                                        text(format!("Failed to send: {err}"))
                                            .font(TextStyle::new(11.0, 500.0))
                                            .color(theme.danger),
                                    ),
                            )
                            .child(
                                row()
                                    .gap(6.0)
                                    .child(button(
                                        format!("pending-retry-{nonce}"),
                                        "Retry",
                                        theme.accent,
                                        theme.accent_text,
                                        move |s: &mut ClientApp| {
                                            s.dispatch(AppAction::RemovePendingMessage {
                                                channel_id: cid,
                                                client_nonce: nonce_retry.clone(),
                                            });
                                            let new_nonce = uuid::Uuid::now_v7().to_string();
                                            s.dispatch(AppAction::QueuePendingMessage {
                                                channel_id: cid,
                                                client_nonce: new_nonce.clone(),
                                                body: Some(body_retry.clone()),
                                                thread_root_id,
                                                reply_to_id,
                                                attachment_ids: atts_retry.clone(),
                                                created_at: time::OffsetDateTime::now_utc(),
                                            });
                                            s.emit_command(BackendCommand::SendMessage {
                                                channel_id: cid,
                                                client_nonce: new_nonce,
                                                body: body_retry.clone(),
                                                reply_to_id,
                                                thread_root_id,
                                                attachment_ids: atts_retry.clone(),
                                            });
                                        },
                                    ))
                                    .child(button(
                                        format!("pending-discard-{nonce}"),
                                        "Discard",
                                        theme.rail,
                                        theme.text_muted,
                                        move |s: &mut ClientApp| {
                                            s.dispatch(AppAction::RemovePendingMessage {
                                                channel_id: cid,
                                                client_nonce: nonce.clone(),
                                            });
                                        },
                                    )),
                            );
                    }
                }
                messages_col = messages_col.child(pending_row);
            }
        }
    }

    let mut pane = col()
        .key("timeline-pane")
        .grow(1.0)
        .h_full()
        .child(header)
        .child(el().w_full().h(1.0).fill(theme.border))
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
                .px(16.0)
                .py(8.0)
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

        pane = pane.child(composer_bar(app, theme, ch));
    }

    pane
}

fn format_timestamp(ts: time::OffsetDateTime) -> String {
    let local_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let local = ts.to_offset(local_offset);
    format!("{:02}:{:02}", local.hour(), local.minute())
}

fn message_item(
    app: &ClientApp,
    theme: GridTheme,
    channel_id: ChannelId,
    cv: &ChannelViewState,
    msg: &MessageDto,
    grouped: bool,
) -> El {
    let author_name = app
        .state
        .users
        .get(&msg.author_id)
        .map(|u| u.display_name.as_str())
        .unwrap_or("Unknown");

    let mut content = col().grow(1.0).gap(4.0);

    if let Some(reply_id) = msg.reply_to_id {
        let snippet = cv
            .messages
            .iter()
            .find(|m| m.id == reply_id)
            .and_then(|m| m.body.as_deref())
            .unwrap_or("Original message");
        content = content.child(
            row()
                .px(8.0)
                .py(4.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(el().w(3.0).h(14.0).radius(2.0).fill(theme.accent))
                .child(
                    text(format!("Replying to: {snippet}"))
                        .font(TextStyle::new(11.5, 400.0))
                        .color(theme.text_muted)
                        .truncate(),
                ),
        );
    }

    let msg_id = msg.id;
    let msg_clone = msg.clone();
    let is_author = app.state.current_user_id() == Some(msg.author_id);
    let can_manage_msgs = app.state.current_user.as_ref().is_none_or(|u| {
        u.roles.iter().any(|r| {
            r.name == "Admin" || r.permissions.contains(Permission::MANAGE_MESSAGES)
        })
    });
    let is_pinned = msg.pinned_at.is_some();
    let is_editing = cv.editing_message_id == Some(msg_id);
    let raw_body_for_edit = msg.body.clone().unwrap_or_default();

    let mut msg_actions = row()
        .gap(4.0)
        .center_y()
        .group_opacity(0.0, 1.0)
        .child(
            el()
                .key(format!("react-btn-{msg_id}"))
                .role("button")
                .label("Add Reaction")
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(5.0)
                .hover(theme.surface_hover)
                .on_press(move |s: &mut ClientApp| {
                    s.reaction_picker_msg_id = if s.reaction_picker_msg_id == Some(msg_id) {
                        None
                    } else {
                        Some(msg_id)
                    };
                })
                .child(glyph(&icons::SMILE, 13.0, theme.text_muted)),
        )
        .child(
            el()
                .key(format!("reply-btn-{msg_id}"))
                .role("button")
                .label("Reply")
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(5.0)
                .hover(theme.surface_hover)
                .on_press(move |s: &mut ClientApp| {
                    s.dispatch(AppAction::SetReplyTo {
                        channel_id,
                        reply_to: Some(msg_id),
                    });
                })
                .child(glyph(&icons::REPLY, 13.0, theme.text_muted)),
        )
        .child(
            el()
                .key(format!("thread-open-{msg_id}"))
                .role("button")
                .label("Open Thread")
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(5.0)
                .hover(theme.surface_hover)
                .on_press(move |s: &mut ClientApp| {
                    s.dispatch(AppAction::OpenThread {
                        channel_id,
                        root_message_id: msg_id,
                        root_message: Some(msg_clone.clone()),
                    });
                    s.emit_command(BackendCommand::OpenThread {
                        root_message_id: msg_id,
                    });
                })
                .child(glyph(&icons::THREAD, 13.0, theme.text_muted)),
        );

    if can_manage_msgs {
        msg_actions = msg_actions.child(
            el()
                .key(format!("pin-btn-{msg_id}"))
                .role("button")
                .label(if is_pinned { "Unpin" } else { "Pin" })
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(5.0)
                .hover(theme.surface_hover)
                .on_press(move |s: &mut ClientApp| {
                    if is_pinned {
                        s.emit_command(BackendCommand::UnpinMessage {
                            channel_id,
                            message_id: msg_id,
                        });
                    } else {
                        s.emit_command(BackendCommand::PinMessage {
                            channel_id,
                            message_id: msg_id,
                        });
                    }
                })
                .child(glyph(
                    &icons::PIN,
                    13.0,
                    if is_pinned { theme.accent } else { theme.text_muted },
                )),
        );
    }
    if is_author && msg.body.is_some() {
        msg_actions = msg_actions.child(
            el()
                .key(format!("edit-btn-{msg_id}"))
                .role("button")
                .label("Edit Message")
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(5.0)
                .hover(theme.surface_hover)
                .on_press(move |s: &mut ClientApp| {
                    s.editing_message_edit = rune::TextEdit::new(raw_body_for_edit.clone());
                    s.dispatch(AppAction::SetEditingMessage {
                        channel_id,
                        message_id: Some(msg_id),
                    });
                })
                .child(glyph(&icons::EDIT, 13.0, theme.text_muted)),
        );
    }
    if is_author || can_manage_msgs {
        msg_actions = msg_actions.child(
            el()
                .key(format!("delete-btn-{msg_id}"))
                .role("button")
                .label("Delete Message")
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(5.0)
                .hover(theme.surface_hover)
                .on_press(move |s: &mut ClientApp| {
                    s.emit_command(BackendCommand::DeleteMessage {
                        channel_id,
                        message_id: msg_id,
                    });
                })
                .child(glyph(&icons::TRASH, 13.0, theme.danger)),
        );
    }

    let body_el = if is_editing {
        Some(
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(
                    text_input(&app.editing_message_edit, type_::BODY)
                        .key(format!("msg-edit-input-{msg_id}"))
                        .grow(1.0)
                        .px(10.0)
                        .py(6.0)
                        .radius(7.0)
                        .fill(theme.surface)
                        .border(1.0, theme.accent)
                        .color(theme.text)
                        .on_edit(|s: &mut ClientApp| &mut s.editing_message_edit)
                        .on_submit(move |s: &mut ClientApp, _| {
                            let new_body = s.editing_message_edit.text.trim().to_string();
                            if !new_body.is_empty() {
                                s.emit_command(BackendCommand::EditMessage {
                                    channel_id,
                                    message_id: msg_id,
                                    body: new_body,
                                });
                            }
                            s.dispatch(AppAction::SetEditingMessage {
                                channel_id,
                                message_id: None,
                            });
                        }),
                )
                .child(button(
                    format!("msg-edit-save-{msg_id}"),
                    "Save",
                    theme.accent,
                    theme.accent_text,
                    move |s: &mut ClientApp| {
                        let new_body = s.editing_message_edit.text.trim().to_string();
                        if !new_body.is_empty() {
                            s.emit_command(BackendCommand::EditMessage {
                                channel_id,
                                message_id: msg_id,
                                body: new_body,
                            });
                        }
                        s.dispatch(AppAction::SetEditingMessage {
                            channel_id,
                            message_id: None,
                        });
                    },
                ))
                .child(button(
                    format!("msg-edit-cancel-{msg_id}"),
                    "Cancel",
                    theme.surface,
                    theme.text_muted,
                    move |s: &mut ClientApp| {
                        s.dispatch(AppAction::SetEditingMessage {
                            channel_id,
                            message_id: None,
                        });
                    },
                )),
        )
    } else if let Some(body) = &msg.body {
        Some(render_markdown_body(theme, body))
    } else if msg.ciphertext.is_some() {
        Some(
            text("[Encrypted message]")
                .font(type_::BODY)
                .color(theme.accent),
        )
    } else {
        None
    };

    if grouped {
        let mut grouped_row = row().w_full().justify_between().gap(8.0);
        if let Some(b) = body_el {
            grouped_row = grouped_row.child(el().grow(1.0).shrink().child(b));
        } else {
            grouped_row = grouped_row.child(el().grow(1.0));
        }
        content = content.child(grouped_row.child(msg_actions));
    } else {
        content = content.child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    row()
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(author_name)
                                .font(TextStyle::new(13.0, 600.0))
                                .color(theme.text),
                        )
                        .child(
                            text(format_timestamp(msg.created_at))
                                .font(TextStyle::new(11.0, 400.0))
                                .color(theme.text_muted),
                        ),
                )
                .child(msg_actions),
        );
        if let Some(b) = body_el {
            content = content.child(b);
        }
    }

    if app.reaction_picker_msg_id == Some(msg_id) {
        let mut picker = row()
            .key(format!("reaction-picker-{msg_id}"))
            .gap(4.0)
            .px(8.0)
            .py(4.0)
            .radius(8.0)
            .fill(theme.surface)
            .border(1.0, theme.border);
        for emoji in ["👍", "❤️", "😂", "🎉", "🚀", "👀"] {
            let emoji_owned = emoji.to_string();
            let already = msg
                .reactions
                .iter()
                .any(|r| r.emoji == emoji && r.me);
            picker = picker.child(
                el()
                    .key(format!("reaction-pick-{msg_id}-{emoji}"))
                    .role("button")
                    .focusable(true)
                    .px(6.0)
                    .py(2.0)
                    .radius(5.0)
                    .hover(theme.surface_hover)
                    .on_press(move |s: &mut ClientApp| {
                        s.reaction_picker_msg_id = None;
                        s.emit_command(BackendCommand::ToggleReaction {
                            message_id: msg_id,
                            emoji: emoji_owned.clone(),
                            remove: already,
                        });
                    })
                    .child(text(emoji).font(type_::BODY)),
            );
        }
        content = content.child(picker);
    }

    if !msg.attachment_ids.is_empty() {
        let mut attachments_row = row().gap(8.0);
        for att_id in &msg.attachment_ids {
            let aid = *att_id;
            let (att_label, default_name) = if let Some(att) = app.state.attachments.get(&aid) {
                let kb = (att.size_bytes / 1024).max(1);
                (format!("{} ({kb} KB)", att.filename), att.filename.clone())
            } else {
                ("Download attachment".to_string(), format!("attachment-{aid}"))
            };
            attachments_row = attachments_row.child(
                row()
                    .key(format!("attachment-preview-{att_id}"))
                    .role("button")
                    .label("Download attachment")
                    .focusable(true)
                    .px(10.0)
                    .py(7.0)
                    .gap(8.0)
                    .center_y()
                    .radius(8.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .border(1.0, theme.border)
                    .on_press(move |_: &mut ClientApp, tx: &mut rune::Tx| {
                        let opts = rune::FileDialogOptions {
                            title: "Save Attachment".into(),
                            default_name: Some(default_name.clone()),
                            ..Default::default()
                        };
                        tx.save_file(opts, move |s: &mut ClientApp, res, _| {
                            if let Ok(Some(path)) = res {
                                s.emit_command(BackendCommand::DownloadAttachment {
                                    attachment_id: aid,
                                    save_path: path,
                                });
                            }
                        });
                    })
                    .child(glyph(&icons::PAPERCLIP, 13.0, theme.accent))
                    .child(
                        text(att_label)
                            .font(TextStyle::new(12.0, 500.0))
                            .color(theme.text),
                    ),
            );
        }
        content = content.child(attachments_row);
    }

    if !msg.reactions.is_empty() || msg.reply_count > 0 {
        let mut meta_row = row().pt(2.0).gap(6.0).center_y();
        for reaction in &msg.reactions {
            let emoji = reaction.emoji.clone();
            let reacted = reaction.me;
            meta_row = meta_row.child(
                el()
                    .key(format!("reaction-{msg_id}-{}", reaction.emoji))
                    .role("button")
                    .focusable(true)
                    .px(8.0)
                    .py(3.0)
                    .radius(6.0)
                    .fill(if reacted {
                        theme.accent_dim
                    } else {
                        theme.surface
                    })
                    .hover(theme.surface_hover)
                    .border(
                        1.0,
                        if reacted { theme.accent } else { theme.border },
                    )
                    .on_press(move |s: &mut ClientApp| {
                        s.emit_command(BackendCommand::ToggleReaction {
                            message_id: msg_id,
                            emoji: emoji.clone(),
                            remove: reacted,
                        });
                    })
                    .child(
                        text(format!("{} {}", reaction.emoji, reaction.count))
                            .font(TextStyle::new(11.5, 500.0))
                            .color(if reacted { theme.accent } else { theme.text }),
                    ),
            );
        }

        if msg.reply_count > 0 {
            let msg_clone2 = msg.clone();
            meta_row = meta_row.child(
                row()
                    .key(format!("thread-count-{msg_id}"))
                    .role("button")
                    .focusable(true)
                    .px(8.0)
                    .py(3.0)
                    .gap(5.0)
                    .center_y()
                    .radius(6.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .border(1.0, theme.border)
                    .on_press(move |s: &mut ClientApp| {
                        s.dispatch(AppAction::OpenThread {
                            channel_id,
                            root_message_id: msg_id,
                            root_message: Some(msg_clone2.clone()),
                        });
                        s.emit_command(BackendCommand::OpenThread {
                            root_message_id: msg_id,
                        });
                    })
                    .child(glyph(&icons::THREAD, 11.0, theme.accent))
                    .child(
                        text(format!("{} replies", msg.reply_count))
                            .font(TextStyle::new(11.5, 500.0))
                            .color(theme.text),
                    ),
            );
        }
        content = content.child(meta_row);
    }

    let mut msg_row = row()
        .key(format!("msg-{}", msg.id))
        .w_full()
        .gap(12.0)
        .hover_group()
        .transition(Transition::none());

    if grouped {
        msg_row = msg_row.pl(44.0);
    } else {
        msg_row = msg_row.child(avatar_circle(
            author_name,
            32.0,
            theme.surface_hover,
            theme.text,
        ));
    }

    msg_row.child(content)
}

fn render_markdown_body(theme: GridTheme, body: &str) -> El {
    let kit = theme.kit();
    let style = MarkdownStyle::from_kit(&kit);
    Markdown::new(body).style(style).build(&kit)
}

fn composer_bar(app: &ClientApp, theme: GridTheme, ch: &ChannelDto) -> El {
    let channel_id = ch.id;
    let can_send = app.state.current_user.is_none()
        || can_in_channel(&app.state, channel_id, Permission::SEND_MESSAGES);
    let cv = app.state.channel_views.get(&channel_id);
    let replying_to = cv.and_then(|v| v.reply_to);

    let mut bar = col()
        .key("composer-bar")
        .w_full()
        .px(18.0)
        .pb(14.0)
        .pt(6.0)
        .gap(6.0)
        .fill(theme.bg);

    if let Some(reply_id) = replying_to {
        let reply_label = cv
            .and_then(|v| v.messages.iter().find(|m| m.id == reply_id))
            .map(|m| {
                let author = app
                    .state
                    .users
                    .get(&m.author_id)
                    .map(|u| u.display_name.as_str())
                    .unwrap_or("Unknown");
                let raw = m.body.as_deref().unwrap_or("[Attachment]");
                let single_line = raw.replace('\n', " ");
                let snippet: String = single_line.chars().take(60).collect();
                if single_line.chars().count() > 60 {
                    format!("Replying to {author}: {snippet}...")
                } else {
                    format!("Replying to {author}: {snippet}")
                }
            })
            .unwrap_or_else(|| "Replying to message".to_string());

        bar = bar.child(
            row()
                .key("composer-reply-banner")
                .px(10.0)
                .py(5.0)
                .justify_between()
                .center_y()
                .radius(6.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .transition(Transition::none())
                .child(
                    text(reply_label)
                        .font(TextStyle::new(11.5, 500.0))
                        .color(theme.accent)
                        .truncate(),
                )
                .child(button(
                    "composer-cancel-reply",
                    "Cancel",
                    theme.rail,
                    theme.text_muted,
                    move |s: &mut ClientApp| {
                        s.dispatch(AppAction::SetReplyTo {
                            channel_id,
                            reply_to: None,
                        });
                    },
                )),
        );
    }

    if !app.staged_attachments.is_empty() {
        let mut staged_row = row().key("composer-staged-attachments").gap(6.0).center_y();
        for att in &app.staged_attachments {
            let aid = att.id;
            let kb = (att.size_bytes / 1024).max(1);
            staged_row = staged_row.child(
                row()
                    .key(format!("staged-att-{aid}"))
                    .px(8.0)
                    .py(4.0)
                    .gap(6.0)
                    .center_y()
                    .radius(6.0)
                    .fill(theme.surface)
                    .border(1.0, theme.accent)
                    .child(glyph(&icons::PAPERCLIP, 12.0, theme.accent))
                    .child(
                        text(format!("{} ({kb} KB)", att.filename))
                            .font(TextStyle::new(11.5, 500.0))
                            .color(theme.text),
                    )
                    .child(
                        el()
                            .key(format!("staged-att-remove-{aid}"))
                            .role("button")
                            .focusable(true)
                            .on_press(move |s: &mut ClientApp| {
                                s.staged_attachments.retain(|a| a.id != aid);
                            })
                            .child(glyph(&icons::CLOSE, 11.0, theme.text_muted)),
                    ),
            );
        }
        bar = bar.child(staged_row);
    }

    if !can_send {
        return bar.child(
            row()
                .w_full()
                .px(12.0)
                .py(10.0)
                .center_y()
                .radius(10.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(
                    text("Read-only channel — you do not have permission to send messages here.")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                ),
        );
    }

    let dname = channel_display_name(app, ch);
    let placeholder_str = if is_dm_kind(ch.kind) {
        format!("Message @{dname}...")
    } else {
        format!("Message #{dname}...")
    };

    bar.child(
        row()
            .w_full()
            .px(12.0)
            .py(7.0)
            .gap(10.0)
            .center_y()
            .radius(10.0)
            .fill(theme.surface)
            .border(1.0, theme.border)
            .child(
                el()
                    .key("composer-attach-btn")
                    .role("button")
                    .label("Attach file")
                    .focusable(true)
                    .size(26.0, 26.0)
                    .center()
                    .radius(6.0)
                    .hover(theme.surface_hover)
                    .on_press(move |_: &mut ClientApp, tx: &mut rune::Tx| {
                        let opts = rune::FileDialogOptions {
                            title: "Attach File".into(),
                            ..Default::default()
                        };
                        tx.open_file(opts, move |s: &mut ClientApp, res, _| {
                            if let Ok(Some(path)) = res {
                                s.emit_command(BackendCommand::UploadFile { channel_id, path });
                            }
                        });
                    })
                    .child(glyph(&icons::PAPERCLIP, 16.0, theme.text_muted)),
            )
            .child(
                text_input(&app.composer_edit, type_::BODY)
                    .key("composer-input")
                    .label("Message composer")
                    .placeholder(placeholder_str, theme.text_muted)
                    .color(theme.text)
                    .grow(1.0)
                    .py(5.0)
                    .fill(theme.surface)
                    .on_edit(|s: &mut ClientApp| &mut s.composer_edit)
                    .on_submit(move |s: &mut ClientApp, _| {
                        if can_send {
                            s.send_channel_draft(channel_id);
                        }
                    }),
            )
            .child(
                el()
                    .key("composer-send-btn")
                    .role("button")
                    .label(if can_send { "Send" } else { "Read only" })
                    .focusable(true)
                    .size(30.0, 30.0)
                    .center()
                    .radius(7.0)
                    .fill(if can_send {
                        theme.accent
                    } else {
                        theme.surface_hover
                    })
                    .on_press(move |s: &mut ClientApp| {
                        if can_send {
                            s.send_channel_draft(channel_id);
                        }
                    })
                    .child(glyph(
                        &icons::SEND,
                        14.0,
                        if can_send {
                            theme.accent_text
                        } else {
                            theme.text_muted
                        },
                    )),
            ),
    )
}

fn inspector_header(title: &str, theme: GridTheme) -> El {
    col()
        .w_full()
        .gap(10.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text(title)
                        .font(TextStyle::new(13.5, 600.0))
                        .color(theme.text),
                )
                .child(
                    el()
                        .key("drawer-close-btn")
                        .role("button")
                        .label("Close inspector")
                        .focusable(true)
                        .size(24.0, 24.0)
                        .center()
                        .radius(5.0)
                        .on_press(|s: &mut ClientApp| {
                            s.dispatch(AppAction::SetRightDrawer(None));
                            s.dispatch(AppAction::CloseThread);
                        })
                        .child(glyph(&icons::CLOSE, 13.0, theme.text_muted)),
                ),
        )
        .child(el().w_full().h(1.0).fill(theme.border))
}

fn right_drawer(app: &ClientApp, theme: GridTheme) -> El {
    let drawer_body = if let Some(td) = &app.state.thread_drawer {
        thread_drawer_view(app, theme, td)
    } else {
        match app.state.right_drawer {
            Some(RightDrawerTab::Pins) => pins_drawer_view(app, theme),
            Some(RightDrawerTab::Members) => members_drawer_view(app, theme),
            Some(RightDrawerTab::Threads) | None => {
                let mut threads_col = col()
                    .key("thread-drawer")
                    .w(284.0)
                    .h_full()
                    .padding(14.0)
                    .gap(10.0)
                    .fill(theme.sidebar)
                    .scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                    .shrink()
                    .min_h(0.0)
                    .child(inspector_header("Channel Threads", theme));

                let active_threads: Vec<&MessageDto> = app
                    .state
                    .active_channel_id
                    .and_then(|cid| app.state.channel_views.get(&cid))
                    .map(|cv| {
                        cv.messages
                            .iter()
                            .filter(|m| m.reply_count > 0)
                            .collect()
                    })
                    .unwrap_or_default();

                if active_threads.is_empty() {
                    threads_col = threads_col.child(
                        text("No active threads in this channel. Hover any message and click Thread to start one.")
                            .font(type_::BODY)
                            .color(theme.text_muted),
                    );
                } else {
                    for m in active_threads {
                        let cid = m.channel_id;
                        let mid = m.id;
                        let m_clone = m.clone();
                        let author = app
                            .state
                            .users
                            .get(&m.author_id)
                            .map(|u| u.display_name.as_str())
                            .unwrap_or("Unknown");
                        threads_col = threads_col.child(
                            col()
                                .key(format!("thread-list-item-{mid}"))
                                .role("button")
                                .focusable(true)
                                .w_full()
                                .padding(10.0)
                                .gap(4.0)
                                .radius(8.0)
                                .fill(theme.surface)
                                .hover(theme.surface_hover)
                                .border(1.0, theme.border)
                                .on_press(move |s: &mut ClientApp| {
                                    s.dispatch(AppAction::OpenThread {
                                        channel_id: cid,
                                        root_message_id: mid,
                                        root_message: Some(m_clone.clone()),
                                    });
                                    s.emit_command(BackendCommand::OpenThread {
                                        root_message_id: mid,
                                    });
                                })
                                .child(
                                    row()
                                        .w_full()
                                        .justify_between()
                                        .child(
                                            text(author)
                                                .font(TextStyle::new(12.0, 600.0))
                                                .color(theme.text),
                                        )
                                        .child(
                                            text(format!("{} replies", m.reply_count))
                                                .font(TextStyle::new(11.0, 500.0))
                                                .color(theme.accent),
                                        ),
                                )
                                .child(
                                    text(m.body.as_deref().unwrap_or("[Attachment]"))
                                        .font(type_::BODY)
                                        .color(theme.text_muted)
                                        .truncate(),
                                ),
                        );
                    }
                }
                threads_col
            }
        }
    };

    row()
        .key("right-drawer-wrap")
        .w(285.0)
        .h_full()
        .child(el().w(1.0).h_full().fill(theme.border))
        .child(drawer_body.transition(Transition::none()))
}

fn thread_drawer_view(app: &ClientApp, theme: GridTheme, td: &ThreadDrawerState) -> El {
    let mut messages_col = col()
        .gap(8.0)
        .grow(1.0)
        .scroll(ScrollSpec {
            stick_bottom: true,
        })
        .shrink()
        .min_h(0.0);

    let author_for = |uid| {
        app.state
            .users
            .get(&uid)
            .map(|u| u.display_name.as_str())
            .unwrap_or("Unknown")
    };

    if let Some(root) = &td.root_message {
        messages_col = messages_col.child(
            col()
                .padding(10.0)
                .gap(4.0)
                .radius(8.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(author_for(root.author_id))
                                .font(TextStyle::new(12.0, 600.0))
                                .color(theme.text),
                        )
                        .child(
                            text(format_timestamp(root.created_at))
                                .font(TextStyle::new(10.5, 400.0))
                                .color(theme.text_muted),
                        ),
                )
                .child(
                    render_markdown_body(
                        theme,
                        root.body.as_deref().unwrap_or("[Encrypted]"),
                    ),
                ),
        );
    }

    for reply in &td.replies {
        messages_col = messages_col.child(
            col()
                .key(format!("thread-reply-{}", reply.id))
                .padding(9.0)
                .gap(3.0)
                .radius(8.0)
                .fill(theme.bg)
                .border(1.0, theme.border)
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(author_for(reply.author_id))
                                .font(TextStyle::new(11.5, 600.0))
                                .color(theme.text),
                        )
                        .child(
                            text(format_timestamp(reply.created_at))
                                .font(TextStyle::new(10.0, 400.0))
                                .color(theme.text_muted),
                        ),
                )
                .child(
                    render_markdown_body(
                        theme,
                        reply.body.as_deref().unwrap_or("[Encrypted]"),
                    ),
                ),
        );
    }

    let thread_channel_id = td.channel_id;
    let root_id = td.root_message_id;
    let can_send_thread = app.state.current_user.is_none()
        || can_in_channel(&app.state, thread_channel_id, Permission::SEND_MESSAGES);

    let mut drawer_col = col()
        .key("thread-drawer")
        .w(284.0)
        .h_full()
        .padding(14.0)
        .gap(10.0)
        .fill(theme.sidebar)
        .child(inspector_header("Thread", theme))
        .child(messages_col);

    if can_send_thread {
        drawer_col = drawer_col.child(
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(
                    text_input(&app.thread_reply_edit, type_::BODY)
                        .key("thread-reply-input")
                        .grow(1.0)
                        .px(10.0)
                        .py(7.0)
                        .radius(7.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .placeholder("Reply in thread...", theme.text_muted)
                        .color(theme.text)
                        .on_edit(|s: &mut ClientApp| &mut s.thread_reply_edit)
                        .on_submit(move |s: &mut ClientApp, _| {
                            let body = s.thread_reply_edit.text.trim().to_string();
                            if !body.is_empty() {
                                s.thread_reply_edit.clear();
                                let nonce = uuid::Uuid::now_v7().to_string();
                                s.dispatch(AppAction::QueuePendingMessage {
                                    channel_id: thread_channel_id,
                                    client_nonce: nonce.clone(),
                                    body: Some(body.clone()),
                                    thread_root_id: Some(root_id),
                                    reply_to_id: None,
                                    attachment_ids: Vec::new(),
                                    created_at: time::OffsetDateTime::now_utc(),
                                });
                                s.emit_command(BackendCommand::SendMessage {
                                    channel_id: thread_channel_id,
                                    client_nonce: nonce,
                                    body,
                                    reply_to_id: None,
                                    thread_root_id: Some(root_id),
                                    attachment_ids: Vec::new(),
                                });
                            }
                        }),
                )
                .child(
                    el()
                        .key("thread-reply-send-btn")
                        .role("button")
                        .label("Send thread reply")
                        .focusable(true)
                        .size(30.0, 30.0)
                        .center()
                        .radius(7.0)
                        .fill(theme.accent)
                        .hover(theme.accent.alpha(0.86))
                        .on_press(move |s: &mut ClientApp| {
                            let body = s.thread_reply_edit.text.trim().to_string();
                            if !body.is_empty() {
                                s.thread_reply_edit.clear();
                                let nonce = uuid::Uuid::now_v7().to_string();
                                s.dispatch(AppAction::QueuePendingMessage {
                                    channel_id: thread_channel_id,
                                    client_nonce: nonce.clone(),
                                    body: Some(body.clone()),
                                    thread_root_id: Some(root_id),
                                    reply_to_id: None,
                                    attachment_ids: Vec::new(),
                                    created_at: time::OffsetDateTime::now_utc(),
                                });
                                s.emit_command(BackendCommand::SendMessage {
                                    channel_id: thread_channel_id,
                                    client_nonce: nonce,
                                    body,
                                    reply_to_id: None,
                                    thread_root_id: Some(root_id),
                                    attachment_ids: Vec::new(),
                                });
                            }
                        })
                        .child(glyph(&icons::SEND, 13.0, theme.accent_text)),
                ),
        );
    }

    drawer_col
}

fn pins_drawer_view(app: &ClientApp, theme: GridTheme) -> El {
    let mut col_el = col()
        .key("pins-drawer")
        .w(284.0)
        .h_full()
        .padding(14.0)
        .gap(10.0)
        .fill(theme.sidebar)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(inspector_header("Pinned Items", theme));

    let active_cid = app.state.active_channel_id;
    let pins = active_cid
        .and_then(|id| app.state.pins.get(&id))
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    let can_manage_pins = app.state.current_user.as_ref().is_none_or(|u| {
        u.roles.iter().any(|r| {
            r.name == "Admin" || r.permissions.contains(Permission::MANAGE_MESSAGES)
        })
    });

    if pins.is_empty() {
        col_el = col_el.child(
            text("No pinned messages in this channel.")
                .font(type_::BODY)
                .color(theme.text_muted),
        );
    } else {
        for pin in pins {
            let mid = pin.message.id;
            let cid = pin.message.channel_id;
            let author = app
                .state
                .users
                .get(&pin.message.author_id)
                .map(|u| u.display_name.as_str())
                .unwrap_or("Unknown");
            let mut header_row = row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(author)
                                .font(TextStyle::new(11.5, 600.0))
                                .color(theme.text),
                        )
                        .child(
                            text(format_timestamp(pin.message.created_at))
                                .font(TextStyle::new(10.5, 400.0))
                                .color(theme.text_muted),
                        ),
                );
            if can_manage_pins {
                header_row = header_row.child(
                    el()
                        .key(format!("unpin-{mid}"))
                        .role("button")
                        .label("Unpin")
                        .focusable(true)
                        .size(20.0, 20.0)
                        .center()
                        .radius(4.0)
                        .hover(theme.surface_hover)
                        .on_press(move |s: &mut ClientApp| {
                            s.emit_command(BackendCommand::UnpinMessage {
                                channel_id: cid,
                                message_id: mid,
                            });
                        })
                        .child(glyph(&icons::CLOSE, 11.0, theme.text_muted)),
                );
            }
            col_el = col_el.child(
                col()
                    .key(format!("pin-{}", pin.message.id))
                    .padding(10.0)
                    .gap(5.0)
                    .radius(8.0)
                    .fill(theme.surface)
                    .border(1.0, theme.border)
                    .child(header_row)
                    .child(render_markdown_body(
                        theme,
                        pin.message.body.as_deref().unwrap_or("[Encrypted]"),
                    )),
            );
        }
    }

    col_el
}

fn members_drawer_view(app: &ClientApp, theme: GridTheme) -> El {
    let count = app.state.users.len();
    let mut col_el = col()
        .key("members-drawer")
        .w(284.0)
        .h_full()
        .padding(14.0)
        .gap(10.0)
        .fill(theme.sidebar)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(inspector_header(&format!("Members ({count})"), theme));

    let current_uid = app.state.current_user_id();
    let mut sorted_users: Vec<_> = app.state.users.values().collect();
    sorted_users.sort_by_key(|u| {
        let rank = match u.status_mode {
            StatusMode::Online => 0,
            StatusMode::Idle => 1,
            StatusMode::Dnd => 2,
            StatusMode::Invisible => 3,
        };
        (rank, u.display_name.to_lowercase())
    });

    for user in sorted_users {
        let uid = user.id;
        let (dot_color, status_label) = match user.status_mode {
            StatusMode::Online => (theme.accent, "Online"),
            StatusMode::Idle => (theme.warning, "Away"),
            StatusMode::Dnd => (theme.danger, "DND"),
            StatusMode::Invisible => (theme.text_muted, "Offline"),
        };
        let sub_text = user
            .custom_status
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(status_label);
        let mut member_row = row()
            .key(format!("member-{}", user.id))
            .w_full()
            .px(8.0)
            .py(7.0)
            .gap(9.0)
            .center_y()
            .radius(8.0)
            .child(avatar_circle(
                &user.display_name,
                28.0,
                theme.surface_hover,
                theme.text,
            ))
            .child(
                col()
                    .grow(1.0)
                    .gap(1.0)
                    .child(
                        text(user.display_name.clone())
                            .font(TextStyle::new(12.5, 600.0))
                            .color(theme.text),
                    )
                    .child(
                        row()
                            .gap(5.0)
                            .center_y()
                            .child(status_dot(dot_color, 6.0))
                            .child(
                                text(sub_text)
                                    .font(TextStyle::new(11.0, 400.0))
                                    .color(theme.text_muted)
                                    .truncate(),
                            ),
                    ),
            );
        if Some(uid) != current_uid {
            member_row = member_row.child(
                el()
                    .key(format!("member-dm-{uid}"))
                    .role("button")
                    .label("Send Direct Message")
                    .focusable(true)
                    .size(26.0, 26.0)
                    .center()
                    .radius(6.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .border(1.0, theme.border)
                    .on_press(move |s: &mut ClientApp| {
                        s.emit_command(BackendCommand::StartDm {
                            user_ids: vec![uid],
                        });
                    })
                    .child(glyph(&icons::THREAD, 12.0, theme.text_muted)),
            );
        }
        col_el = col_el.child(member_row);
    }

    col_el.child(el().grow(1.0)).child(
        row()
            .w_full()
            .padding(10.0)
            .gap(8.0)
            .center_y()
            .radius(8.0)
            .fill(theme.surface)
            .border(1.0, theme.border)
            .child(glyph(&icons::SHIELD, 16.0, theme.accent))
            .child(
                col()
                    .gap(1.0)
                    .child(
                        text("TLS 1.3 Encryption")
                            .font(TextStyle::new(12.0, 600.0))
                            .color(theme.text),
                    )
                    .child(
                        text("LAN-Only • SHA-256 Verified")
                            .font(TextStyle::new(10.5, 400.0))
                            .color(theme.text_muted),
                    ),
            ),
    )
}

fn is_dm_kind(kind: ChannelKind) -> bool {
    matches!(kind, ChannelKind::Dm | ChannelKind::GroupDm)
}
