use crate::app::{AdminTab, BackendCommand, ClientApp, SearchScope, SettingsTab};
use crate::ui::theme::{
    GridTheme, avatar_circle, button, glyph, icons, outline_button, outline_button_tx, status_dot,
};
use grid_client_core::state::{ActiveModal, AppAction, Screen};
use grid_client_core::store::profiles::ThemeMode;
use grid_proto::models::{ChannelKind, RegistrationMode, StatusMode};
use grid_proto::permissions::Permission;
use rune::tok::type_;
use rune::{El, Key, ScrollSpec, TextStyle, Transition, col, el, row, text, text_input};

/// Renders the active modal overlay (Command/Search Palette, User Settings, Admin Panel, or Channel modals).
pub fn view(app: &ClientApp, theme: GridTheme, modal: ActiveModal) -> El {
    match modal {
        ActiveModal::Search => search_modal(app, theme),
        ActiveModal::UserSettings => user_settings_modal(app, theme),
        ActiveModal::AdminPanel => admin_panel_modal(app, theme),
        ActiveModal::CreateChannel => create_channel_modal(app, theme),
        ActiveModal::CreateCategory => create_category_modal(app, theme),
        ActiveModal::NewDm => new_dm_modal(app, theme),
        ActiveModal::ServerSwitcher => server_switcher_modal(app, theme),
        ActiveModal::ChannelSettings(ch_id) => channel_settings_modal(app, theme, ch_id),
    }
}

fn close_icon_btn(theme: GridTheme) -> El {
    el()
        .key("modal-close-btn")
        .role("button")
        .label("Close")
        .focusable(true)
        .px(8.0)
        .py(4.0)
        .radius(6.0)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .on_press(|s: &mut ClientApp| s.dispatch(AppAction::SetActiveModal(None)))
        .child(
            text("Esc")
                .font(TextStyle::new(11.0, 500.0))
                .color(theme.text_muted),
        )
}

fn search_modal(app: &ClientApp, theme: GridTheme) -> El {
    let mut results = col()
        .gap(6.0)
        .grow(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0);

    let q = app.search_query.text.trim().to_lowercase();
    let matching_channels: Vec<_> = app
        .state
        .channels
        .iter()
        .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q))
        .take(5)
        .collect();

    if !matching_channels.is_empty() && app.search_scope == SearchScope::All {
        results = results.child(
            text("CHANNELS")
                .font(TextStyle::new(10.5, 600.0))
                .color(theme.text_muted),
        );
        for ch in &matching_channels {
            let ch_id = ch.id;
            results = results.child(
                row()
                    .key(format!("search-ch-{}", ch.id))
                    .role("button")
                    .focusable(true)
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .justify_between()
                    .center_y()
                    .radius(7.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .on_press(move |s: &mut ClientApp| {
                        s.switch_channel(ch_id);
                        s.dispatch(AppAction::SetActiveModal(None));
                    })
                    .child(
                        text(format!("#{}", ch.name))
                            .font(TextStyle::new(13.0, 600.0))
                            .color(theme.text),
                    )
                    .child(
                        text("Jump")
                            .font(TextStyle::new(11.0, 500.0))
                            .color(theme.text_muted),
                    ),
            );
        }
    }

    if !app.search_message_hits.is_empty()
        && matches!(app.search_scope, SearchScope::All | SearchScope::Messages)
    {
        results = results.child(
            el().pt(6.0).child(
                text("MESSAGES")
                    .font(TextStyle::new(10.5, 600.0))
                    .color(theme.text_muted),
            ),
        );
        for hit in &app.search_message_hits {
            let hit_ch_id = hit.message.channel_id;
            results = results.child(
                row()
                    .key(format!("search-msg-hit-{}", hit.message.id))
                    .role("button")
                    .focusable(true)
                    .w_full()
                    .padding(10.0)
                    .justify_between()
                    .center_y()
                    .radius(7.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .border(1.0, theme.border)
                    .on_press(move |s: &mut ClientApp| {
                        s.switch_channel(hit_ch_id);
                        s.dispatch(AppAction::SetActiveModal(None));
                    })
                    .child(
                        el().grow(1.0).shrink().child(
                            text(hit.message.body.as_deref().unwrap_or("[Encrypted]"))
                                .font(type_::BODY)
                                .color(theme.text)
                                .truncate(),
                        ),
                    )
                    .child(
                        text("Jump")
                            .font(TextStyle::new(11.0, 500.0))
                            .color(theme.text_muted),
                    ),
            );
        }
    }

    if !app.search_file_hits.is_empty()
        && matches!(app.search_scope, SearchScope::All | SearchScope::Files)
    {
        results = results.child(
            el().pt(6.0).child(
                text("FILES")
                    .font(TextStyle::new(10.5, 600.0))
                    .color(theme.text_muted),
            ),
        );
        for hit in &app.search_file_hits {
            let aid = hit.id;
            let fname = hit.filename.clone();
            let size_label = if hit.size_bytes >= 1024 * 1024 {
                format!("{:.1} MB", hit.size_bytes as f64 / (1024.0 * 1024.0))
            } else {
                format!("{} KB", (hit.size_bytes / 1024).max(1))
            };
            results = results.child(
                row()
                    .key(format!("search-file-hit-{}", hit.id))
                    .role("button")
                    .focusable(true)
                    .w_full()
                    .padding(10.0)
                    .justify_between()
                    .center_y()
                    .radius(7.0)
                    .fill(theme.surface)
                    .hover(theme.surface_hover)
                    .border(1.0, theme.border)
                    .on_press(move |_: &mut ClientApp, tx: &mut rune::Tx| {
                        let opts = rune::FileDialogOptions {
                            title: "Save File".into(),
                            file_name: Some(fname.clone()),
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
                    .child(
                        text(format!("{} ({size_label})", hit.filename))
                            .font(type_::BODY)
                            .color(theme.text),
                    )
                    .child(
                        text("Download")
                            .font(TextStyle::new(11.0, 500.0))
                            .color(theme.accent),
                    ),
            );
        }
    }

    let has_any_hits = !matching_channels.is_empty() && app.search_scope == SearchScope::All
        || (!app.search_message_hits.is_empty()
            && matches!(app.search_scope, SearchScope::All | SearchScope::Messages))
        || (!app.search_file_hits.is_empty()
            && matches!(app.search_scope, SearchScope::All | SearchScope::Files));
    if !has_any_hits && !q.is_empty() {
        results = results.child(
            col()
                .key("search-empty-state")
                .w_full()
                .py(24.0)
                .center()
                .child(
                    text("No results found.")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                ),
        );
    }

    let scope_pill = |id: &str, label: String, scope: SearchScope| {
        let active = app.search_scope == scope;
        el()
            .key(id.to_string())
            .role("button")
            .focusable(true)
            .px(10.0)
            .py(4.0)
            .radius(999.0)
            .fill(if active { theme.accent_dim } else { theme.surface })
            .hover(theme.surface_hover)
            .border(1.0, if active { theme.accent } else { theme.border })
            .on_press(move |s: &mut ClientApp| s.search_scope = scope)
            .child(
                text(label)
                    .font(TextStyle::new(11.0, 600.0))
                    .color(if active { theme.accent } else { theme.text_muted }),
            )
    };

    col()
        .key("modal-search")
        .w(640.0)
        .h(480.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .on_key(|s: &mut ClientApp, ev: &rune::KeyEvent, _| {
            let total = s.search_message_hits.len();
            match ev.key {
                Key::Down if total > 0 => {
                    s.search_selected_idx = (s.search_selected_idx + 1).min(total - 1);
                    true
                }
                Key::Up if total > 0 => {
                    s.search_selected_idx = s.search_selected_idx.saturating_sub(1);
                    true
                }
                Key::Enter => {
                    if let Some(hit) = s.search_message_hits.get(s.search_selected_idx) {
                        let cid = hit.message.channel_id;
                        s.switch_channel(cid);
                        s.dispatch(AppAction::SetActiveModal(None));
                    }
                    true
                }
                _ => false,
            }
        })
        .child(
            row()
                .w_full()
                .px(16.0)
                .py(12.0)
                .gap(10.0)
                .center_y()
                .child(glyph(&icons::SEARCH, 16.0, theme.text_muted))
                .child(
                    text_input(&app.search_query, type_::BODY)
                        .key("search-query-input")
                        .label("Search")
                        .placeholder("Search messages, channels, peers, files...", theme.text_muted)
                        .color(theme.text)
                        .grow(1.0)
                        .py(4.0)
                        .fill(theme.rail)
                        .on_edit(|s: &mut ClientApp| &mut s.search_query)
                        .on_submit(|s: &mut ClientApp, _| {
                            s.emit_command(BackendCommand::Search {
                                query: s.search_query.text.clone(),
                            });
                        }),
                )
                .child(button(
                    "search-submit-btn",
                    "Search",
                    theme.accent,
                    theme.accent_text,
                    |s: &mut ClientApp| {
                        s.emit_command(BackendCommand::Search {
                            query: s.search_query.text.clone(),
                        });
                    },
                ))
                .child(close_icon_btn(theme)),
        )
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(
            row()
                .w_full()
                .px(16.0)
                .py(8.0)
                .gap(6.0)
                .child(scope_pill("scope-all", "All".to_string(), SearchScope::All))
                .child(scope_pill(
                    "scope-msgs",
                    format!("Messages ({})", app.search_message_hits.len()),
                    SearchScope::Messages,
                ))
                .child(scope_pill(
                    "scope-files",
                    format!("Files ({})", app.search_file_hits.len()),
                    SearchScope::Files,
                )),
        )
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(col().w_full().grow(1.0).padding(14.0).child(results))
}

fn split_nav_item(
    key: &str,
    label: &str,
    active: bool,
    theme: GridTheme,
    on_press: impl Fn(&mut ClientApp) + 'static,
) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .w_full()
        .h(32.0)
        .pr(10.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .fill(if active { theme.surface } else { theme.sidebar })
        .on_press(on_press)
        .child(el().w(3.0).h(16.0).radius(2.0).fill(if active {
            theme.accent
        } else {
            theme.sidebar
        }))
        .child(
            text(label)
                .font(TextStyle::new(12.5, if active { 600.0 } else { 400.0 }))
                .color(if active { theme.text } else { theme.text_muted }),
        )
}

fn user_settings_modal(app: &ClientApp, theme: GridTheme) -> El {
    let body = match app.settings_tab {
        SettingsTab::Profile => {
            let display_name = app
                .state
                .current_user
                .as_ref()
                .map(|u| u.display_name.as_str())
                .unwrap_or("Guest");
            let username = app
                .state
                .current_user
                .as_ref()
                .map(|u| u.username.as_str())
                .unwrap_or("guest");
            let active_status = app
                .state
                .current_user
                .as_ref()
                .map(|u| u.status_mode)
                .unwrap_or(StatusMode::Online);

            let status_pill = |id: &str, label: &str, mode: StatusMode, color: rune::Color| {
                let is_active = active_status == mode;
                row()
                    .key(id.to_string())
                    .role("button")
                    .focusable(true)
                    .px(10.0)
                    .py(5.0)
                    .gap(6.0)
                    .center_y()
                    .radius(6.0)
                    .fill(if is_active {
                        theme.accent_dim
                    } else {
                        theme.surface
                    })
                    .hover(theme.surface_hover)
                    .border(1.0, if is_active { theme.accent } else { theme.border })
                    .on_press(move |s: &mut ClientApp| {
                        s.emit_command(BackendCommand::UpdateProfile {
                            display_name: None,
                            status_mode: Some(mode),
                            custom_status: None,
                        });
                    })
                    .child(status_dot(color, 7.0))
                    .child(
                        text(label)
                            .font(TextStyle::new(11.5, 500.0))
                            .color(if is_active { theme.text } else { theme.text_muted }),
                    )
            };

            let mut profile_col = col()
                .gap(14.0)
                .child(
                    col()
                        .gap(2.0)
                        .child(
                            text("Profile & Status")
                                .font(TextStyle::new(17.0, 600.0))
                                .color(theme.text),
                        )
                        .child(
                            text("Manage how you appear to peers on the local subnet.")
                                .font(type_::BODY)
                                .color(theme.text_muted),
                        ),
                )
                .child(
                    row()
                        .gap(14.0)
                        .center_y()
                        .child(avatar_circle(
                            display_name,
                            52.0,
                            theme.surface_hover,
                            theme.text,
                        ))
                        .child(
                            col()
                                .gap(2.0)
                                .child(
                                    text(display_name)
                                        .font(TextStyle::new(15.0, 600.0))
                                        .color(theme.text),
                                )
                                .child(
                                    text(format!("@{username}"))
                                        .font(type_::BODY)
                                        .color(theme.text_muted),
                                ),
                        ),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(status_pill(
                            "presence-online",
                            "Online",
                            StatusMode::Online,
                            theme.accent,
                        ))
                        .child(status_pill(
                            "presence-away",
                            "Away",
                            StatusMode::Idle,
                            theme.warning,
                        ))
                        .child(status_pill(
                            "presence-dnd",
                            "Do Not Disturb",
                            StatusMode::Dnd,
                            theme.danger,
                        )),
                )
                .child(
                    col()
                        .gap(6.0)
                        .child(
                            text("DISPLAY NAME")
                                .font(TextStyle::new(10.5, 600.0))
                                .color(theme.text_muted),
                        )
                        .child(
                            text_input(&app.profile_display_name, type_::BODY)
                                .key("settings-display-name-input")
                                .w_full()
                                .px(12.0)
                                .py(8.0)
                                .radius(8.0)
                                .fill(theme.surface)
                                .border(1.0, theme.border)
                                .on_edit(|s: &mut ClientApp| &mut s.profile_display_name),
                        ),
                )
                .child(
                    col()
                        .gap(6.0)
                        .child(
                            text("CUSTOM STATUS")
                                .font(TextStyle::new(10.5, 600.0))
                                .color(theme.text_muted),
                        )
                        .child(
                            text_input(&app.profile_custom_status, type_::BODY)
                                .key("settings-custom-status-input")
                                .w_full()
                                .px(12.0)
                                .py(8.0)
                                .radius(8.0)
                                .fill(theme.surface)
                                .border(1.0, theme.border)
                                .placeholder("Working on lab rig...", theme.text_muted)
                                .on_edit(|s: &mut ClientApp| &mut s.profile_custom_status),
                        ),
                );

            if let Some(info) = &app.info_banner {
                profile_col = profile_col.child(
                    text(info.clone())
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.accent),
                );
            }

            profile_col
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .center_y()
                        .child(button(
                            "settings-save-profile-btn",
                            "Save Profile",
                            theme.accent,
                            theme.accent_text,
                            |s: &mut ClientApp| {
                                let name = s.profile_display_name.text.trim().to_string();
                                let custom = s.profile_custom_status.text.trim().to_string();
                                s.emit_command(BackendCommand::UpdateProfile {
                                    display_name: (!name.is_empty()).then_some(name),
                                    status_mode: None,
                                    custom_status: Some(if custom.is_empty() {
                                        None
                                    } else {
                                        Some(custom)
                                    }),
                                });
                            },
                        ))
                        .child(button(
                            "settings-logout-btn",
                            "Sign Out",
                            theme.danger,
                            rune::Color::srgb_u8(255, 255, 255),
                            |s: &mut ClientApp| s.emit_command(BackendCommand::Logout),
                        )),
                )
        }
        SettingsTab::Sessions => {
            let mut list = col()
                .gap(10.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .shrink()
                .min_h(0.0)
                .child(
                    text("Active Sessions")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                );
            for sess in &app.sessions {
                let sess_id = sess.id;
                let is_current = app.state.current_session_id == Some(sess_id);
                let mut row_el = row()
                    .key(format!("session-row-{sess_id}"))
                    .w_full()
                    .px(12.0)
                    .py(9.0)
                    .justify_between()
                    .center_y()
                    .radius(8.0)
                    .fill(theme.surface)
                    .border(1.0, if is_current { theme.accent } else { theme.border })
                    .child(
                        text(format!("{} ({})", sess.device_name, sess.platform))
                            .font(type_::BODY)
                            .color(theme.text),
                    );
                if is_current {
                    row_el = row_el.child(
                        text("Current device")
                            .font(TextStyle::new(11.5, 600.0))
                            .color(theme.accent),
                    );
                } else {
                    row_el = row_el.child(button(
                        format!("revoke-session-{sess_id}"),
                        "Revoke",
                        theme.danger,
                        rune::Color::srgb_u8(255, 255, 255),
                        move |s: &mut ClientApp| {
                            s.emit_command(BackendCommand::RevokeSession {
                                session_id: sess_id,
                            });
                        },
                    ));
                }
                list = list.child(row_el);
            }
            list
        }
        SettingsTab::Security => {
            let totp_status = app
                .state
                .current_user
                .as_ref()
                .is_some_and(|u| u.totp_enabled);
            let mut sec_col = col()
                .gap(12.0)
                .child(
                    text("Security & 2FA")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(
                    row()
                        .padding(12.0)
                        .gap(8.0)
                        .center_y()
                        .radius(8.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .child(status_dot(
                            if totp_status {
                                theme.accent
                            } else {
                                theme.text_muted
                            },
                            8.0,
                        ))
                        .child(
                            text(if totp_status {
                                "TOTP Two-Factor Authentication is enabled."
                            } else {
                                "TOTP Two-Factor Authentication is disabled."
                            })
                            .font(type_::BODY)
                            .color(theme.text),
                        ),
                );

            if totp_status {
                sec_col = sec_col
                    .child(
                        text_input(&app.totp_disable_password, type_::BODY)
                            .key("settings-totp-disable-password")
                            .w_full()
                            .px(12.0)
                            .py(8.0)
                            .radius(8.0)
                            .fill(theme.surface)
                            .border(1.0, theme.border)
                            .secure()
                            .placeholder("Current password", theme.text_muted)
                            .on_edit(|s: &mut ClientApp| &mut s.totp_disable_password),
                    )
                    .child(
                        row()
                            .gap(8.0)
                            .child(
                                text_input(&app.totp_code_input, type_::BODY)
                                    .key("settings-totp-disable-code")
                                    .grow(1.0)
                                    .px(12.0)
                                    .py(8.0)
                                    .radius(8.0)
                                    .fill(theme.surface)
                                    .border(1.0, theme.border)
                                    .placeholder("Enter 6-digit code to disable", theme.text_muted)
                                    .on_edit(|s: &mut ClientApp| &mut s.totp_code_input),
                            )
                            .child(button(
                                "settings-totp-disable-btn",
                                "Disable 2FA",
                                theme.danger,
                                rune::Color::srgb_u8(255, 255, 255),
                                |s: &mut ClientApp| {
                                    let code = s.totp_code_input.text.trim().to_string();
                                    let password = s.totp_disable_password.text.clone();
                                    if !code.is_empty() && !password.is_empty() {
                                        s.emit_command(BackendCommand::TotpDisable {
                                            code,
                                            password,
                                        });
                                    }
                                },
                            )),
                    );
            } else if let Some(secret) = &app.totp_setup_secret {
                let secret_copy = secret.clone();
                sec_col = sec_col
                    .child(
                        row()
                            .w_full()
                            .px(12.0)
                            .py(9.0)
                            .justify_between()
                            .center_y()
                            .radius(8.0)
                            .fill(theme.surface)
                            .border(1.0, theme.border)
                            .child(
                                text(format!("Secret: {secret}"))
                                    .font(TextStyle::new(12.0, 600.0))
                                    .color(theme.text),
                            )
                            .child(outline_button_tx(
                                "settings-copy-totp-secret",
                                "Copy Secret",
                                theme,
                                move |s: &mut ClientApp, tx: &mut rune::Tx| {
                                    tx.copy(secret_copy.clone());
                                    s.info_banner = Some("2FA secret copied.".to_string());
                                },
                            )),
                    )
                    .child(
                        row()
                            .gap(8.0)
                            .child(
                                text_input(&app.totp_code_input, type_::BODY)
                                    .key("settings-totp-enable-code")
                                    .grow(1.0)
                                    .px(12.0)
                                    .py(8.0)
                                    .radius(8.0)
                                    .fill(theme.surface)
                                    .border(1.0, theme.border)
                                    .placeholder("Enter 6-digit authenticator code", theme.text_muted)
                                    .on_edit(|s: &mut ClientApp| &mut s.totp_code_input),
                            )
                            .child(button(
                                "settings-totp-enable-btn",
                                "Verify & Enable",
                                theme.accent,
                                theme.accent_text,
                                |s: &mut ClientApp| {
                                    let code = s.totp_code_input.text.trim().to_string();
                                    if !code.is_empty() {
                                        s.emit_command(BackendCommand::TotpEnable { code });
                                    }
                                },
                            )),
                    );
            } else {
                sec_col = sec_col.child(button(
                    "settings-totp-setup-btn",
                    "Setup 2FA",
                    theme.accent,
                    theme.accent_text,
                    |s: &mut ClientApp| s.emit_command(BackendCommand::TotpSetup),
                ));
            }

            if let Some(info) = &app.info_banner {
                sec_col = sec_col.child(
                    text(info.clone())
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.accent),
                );
            }
            sec_col
        }
        SettingsTab::Appearance => {
            let notif_on = app.ui_prefs.notifications_enabled;
            col()
                .gap(12.0)
                .child(
                    text("Appearance & Notifications")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(
                    text(match app.ui_prefs.theme {
                        ThemeMode::Dark => "Active theme: Dark",
                        ThemeMode::Light => "Active theme: Light",
                    })
                    .font(type_::BODY)
                    .color(theme.text_muted),
                )
                .child(button(
                    "settings-toggle-theme",
                    "Toggle Dark / Light Theme",
                    theme.accent,
                    theme.accent_text,
                    |s: &mut ClientApp| {
                        s.ui_prefs.theme = match s.ui_prefs.theme {
                            ThemeMode::Dark => ThemeMode::Light,
                            ThemeMode::Light => ThemeMode::Dark,
                        };
                        s.emit_command(BackendCommand::SavePrefs(s.ui_prefs.clone()));
                    },
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .center_y()
                        .child(
                            text("Desktop Notifications")
                                .font(type_::BODY)
                                .color(theme.text),
                        )
                        .child(button(
                            "settings-notifications-toggle",
                            if notif_on { "Enabled" } else { "Disabled" },
                            if notif_on { theme.accent } else { theme.surface },
                            if notif_on { theme.accent_text } else { theme.text_muted },
                            |s: &mut ClientApp| {
                                s.ui_prefs.notifications_enabled =
                                    !s.ui_prefs.notifications_enabled;
                                s.emit_command(BackendCommand::SavePrefs(s.ui_prefs.clone()));
                            },
                        )),
                )
        }
    };

    let nav_rail = col()
        .w(196.0)
        .h_full()
        .padding(12.0)
        .gap(4.0)
        .fill(theme.sidebar)
        .child(
            el().px(8.0).pb(6.0).child(
                text("USER SETTINGS")
                    .font(TextStyle::new(10.5, 600.0))
                    .color(theme.text_muted),
            ),
        )
        .child(split_nav_item(
            "settings-tab-profile",
            "Profile & Status",
            app.settings_tab == SettingsTab::Profile,
            theme,
            |s: &mut ClientApp| s.settings_tab = SettingsTab::Profile,
        ))
        .child(split_nav_item(
            "settings-tab-sessions",
            "Sessions",
            app.settings_tab == SettingsTab::Sessions,
            theme,
            |s: &mut ClientApp| {
                s.settings_tab = SettingsTab::Sessions;
                s.emit_command(BackendCommand::LoadSessions);
            },
        ))
        .child(split_nav_item(
            "settings-tab-security",
            "Security / 2FA",
            app.settings_tab == SettingsTab::Security,
            theme,
            |s: &mut ClientApp| s.settings_tab = SettingsTab::Security,
        ))
        .child(split_nav_item(
            "settings-tab-appearance",
            "Appearance",
            app.settings_tab == SettingsTab::Appearance,
            theme,
            |s: &mut ClientApp| s.settings_tab = SettingsTab::Appearance,
        ))
        .child(el().grow(1.0))
        .child(close_icon_btn(theme));

    row()
        .key("modal-user-settings")
        .w(720.0)
        .h(480.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(nav_rail)
        .child(el().w(1.0).h_full().fill(theme.border))
        .child(
            col()
                .key("settings-tab-content")
                .grow(1.0)
                .h_full()
                .padding(24.0)
                .child(body.transition(Transition::none())),
        )
}

fn admin_panel_modal(app: &ClientApp, theme: GridTheme) -> El {
    let tab_body = match app.admin_tab {
        AdminTab::Workspace => {
            let name = app
                .state
                .workspace
                .as_ref()
                .map(|w| w.name.as_str())
                .unwrap_or("Workspace");
            let reg_btn = |id: &'static str, label: &'static str, mode: RegistrationMode| {
                let active = app.workspace_reg_mode == mode;
                button(
                    id,
                    label,
                    if active { theme.accent } else { theme.surface },
                    if active { theme.accent_text } else { theme.text_muted },
                    move |s: &mut ClientApp| s.workspace_reg_mode = mode,
                )
            };
            let mut ws_col = col()
                .gap(12.0)
                .child(
                    text(format!("Workspace Settings — {name}"))
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(
                    col()
                        .gap(4.0)
                        .child(
                            text("WORKSPACE NAME")
                                .font(TextStyle::new(10.5, 600.0))
                                .color(theme.text_muted),
                        )
                        .child(
                            text_input(&app.workspace_name_edit, type_::BODY)
                                .key("admin-workspace-name-input")
                                .w_full()
                                .px(12.0)
                                .py(9.0)
                                .radius(8.0)
                                .fill(theme.surface)
                                .border(1.0, theme.border)
                                .on_edit(|s: &mut ClientApp| &mut s.workspace_name_edit),
                        ),
                )
                .child(
                    col()
                        .gap(6.0)
                        .child(
                            text("REGISTRATION MODE")
                                .font(TextStyle::new(10.5, 600.0))
                                .color(theme.text_muted),
                        )
                        .child(
                            row()
                                .gap(6.0)
                                .child(reg_btn("ws-reg-open", "Open", RegistrationMode::Open))
                                .child(reg_btn(
                                    "ws-reg-invite",
                                    "Invite Only",
                                    RegistrationMode::InviteOnly,
                                ))
                                .child(reg_btn(
                                    "ws-reg-approval",
                                    "Admin Approval",
                                    RegistrationMode::AdminApproval,
                                )),
                        ),
                )
                .child(
                    col()
                        .gap(4.0)
                        .child(
                            text("MAX UPLOAD SIZE (MB)")
                                .font(TextStyle::new(10.5, 600.0))
                                .color(theme.text_muted),
                        )
                        .child(
                            text_input(&app.workspace_max_upload_mb, type_::BODY)
                                .key("admin-workspace-upload-mb")
                                .w(140.0)
                                .px(12.0)
                                .py(8.0)
                                .radius(8.0)
                                .fill(theme.surface)
                                .border(1.0, theme.border)
                                .on_edit(|s: &mut ClientApp| &mut s.workspace_max_upload_mb),
                        ),
                );
            if let Some(info) = &app.info_banner {
                ws_col = ws_col.child(
                    text(info.clone())
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.accent),
                );
            }
            ws_col.child(button(
                "admin-workspace-save-btn",
                "Save Workspace Settings",
                theme.accent,
                theme.accent_text,
                |s: &mut ClientApp| {
                    let name = s.workspace_name_edit.text.trim().to_string();
                    if !name.is_empty() {
                        let max_mb = s
                            .workspace_max_upload_mb
                            .text
                            .trim()
                            .parse::<i64>()
                            .ok()
                            .filter(|&v| v > 0);
                        s.emit_command(BackendCommand::UpdateWorkspaceSettings {
                            name,
                            registration_mode: s.workspace_reg_mode,
                            max_upload_bytes: max_mb.map(|mb| mb * 1024 * 1024),
                        });
                    }
                },
            ))
        }
        AdminTab::Roles => {
            let mut list = col()
                .gap(10.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .shrink()
                .min_h(0.0)
                .child(
                    text(format!("Roles ({} configured)", app.state.roles.len()))
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(
                            text_input(&app.new_role_name, type_::BODY)
                                .key("admin-new-role-input")
                                .grow(1.0)
                                .px(12.0)
                                .py(8.0)
                                .radius(8.0)
                                .fill(theme.surface)
                                .border(1.0, theme.border)
                                .placeholder("New role name (e.g. Moderator)", theme.text_muted)
                                .on_edit(|s: &mut ClientApp| &mut s.new_role_name),
                        )
                        .child(button(
                            "admin-create-role-btn",
                            "+ Create Role",
                            theme.accent,
                            theme.accent_text,
                            |s: &mut ClientApp| {
                                let name = s.new_role_name.text.trim().to_string();
                                if !name.is_empty() {
                                    s.new_role_name.clear();
                                    s.emit_command(BackendCommand::CreateRole {
                                        name,
                                        permissions: Permission::SEND_MESSAGES
                                            | Permission::MANAGE_MESSAGES,
                                    });
                                }
                            },
                        )),
                );
            for role in &app.state.roles {
                let role_id = role.id;
                let mut row_el = row()
                    .key(format!("admin-role-{}", role.id))
                    .w_full()
                    .px(12.0)
                    .py(9.0)
                    .justify_between()
                    .center_y()
                    .radius(8.0)
                    .fill(theme.surface)
                    .border(1.0, theme.border)
                    .child(
                        col()
                            .gap(2.0)
                            .child(
                                text(role.name.clone())
                                    .font(TextStyle::new(13.0, 600.0))
                                    .color(theme.text),
                            )
                            .child(
                                text(format!(
                                    "Pos {}{}",
                                    role.position,
                                    if role.is_system { " • System" } else { "" }
                                ))
                                .font(type_::LABEL)
                                .color(theme.text_muted),
                            ),
                    );
                if !role.is_system {
                    row_el = row_el.child(button(
                        format!("admin-delete-role-{role_id}"),
                        "Delete",
                        theme.danger,
                        rune::Color::srgb_u8(255, 255, 255),
                        move |s: &mut ClientApp| {
                            s.emit_command(BackendCommand::DeleteRole { role_id });
                        },
                    ));
                }
                list = list.child(row_el);
            }
            list
        }
        AdminTab::Invites => {
            let mut list = col()
                .gap(10.0)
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
                        .child(
                            text("Invite Tokens")
                                .font(TextStyle::new(16.0, 600.0))
                                .color(theme.text),
                        )
                        .child(button(
                            "admin-create-invite-btn",
                            "+ Create Invite Token",
                            theme.accent,
                            theme.accent_text,
                            |s: &mut ClientApp| s.emit_command(BackendCommand::CreateInvite),
                        )),
                );
            if let Some(info) = &app.info_banner {
                list = list.child(
                    text(info.clone())
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.accent),
                );
            }
            for inv in &app.invites {
                let inv_id = inv.id;
                let code_copy = inv.code.clone();
                list = list.child(
                    row()
                        .key(format!("invite-row-{inv_id}"))
                        .w_full()
                        .px(12.0)
                        .py(9.0)
                        .justify_between()
                        .center_y()
                        .radius(8.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .child(
                            col()
                                .gap(2.0)
                                .child(
                                    text(inv.code.clone())
                                        .font(TextStyle::new(12.5, 600.0))
                                        .color(theme.text),
                                )
                                .child(
                                    text(format!("Uses: {}", inv.uses))
                                        .font(type_::LABEL)
                                        .color(theme.text_muted),
                                ),
                        )
                        .child(
                            row()
                                .gap(6.0)
                                .child(outline_button_tx(
                                    format!("copy-invite-{inv_id}"),
                                    "Copy",
                                    theme,
                                    move |s: &mut ClientApp, tx: &mut rune::Tx| {
                                        tx.copy(code_copy.clone());
                                        s.info_banner =
                                            Some("Invite token copied to clipboard.".to_string());
                                    },
                                ))
                                .child(button(
                                    format!("revoke-invite-{inv_id}"),
                                    "Revoke",
                                    theme.danger,
                                    rune::Color::srgb_u8(255, 255, 255),
                                    move |s: &mut ClientApp| {
                                        s.emit_command(BackendCommand::RevokeInvite {
                                            invite_id: inv_id,
                                        });
                                    },
                                )),
                        ),
                );
            }
            list
        }
        AdminTab::Approvals => {
            let mut list = col().gap(10.0).child(
                text("Member Approvals")
                    .font(TextStyle::new(16.0, 600.0))
                    .color(theme.text),
            );
            if app.pending_users.is_empty() {
                list = list.child(
                    text("No pending member approvals.")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                );
            } else {
                for user in &app.pending_users {
                    let uid = user.id;
                    list = list.child(
                        row()
                            .key(format!("pending-user-{uid}"))
                            .w_full()
                            .px(12.0)
                            .py(9.0)
                            .justify_between()
                            .center_y()
                            .radius(8.0)
                            .fill(theme.surface)
                            .border(1.0, theme.border)
                            .child(
                                text(format!("{} (@{})", user.display_name, user.username))
                                    .font(type_::BODY)
                                    .color(theme.text),
                            )
                            .child(
                                row()
                                    .gap(6.0)
                                    .child(button(
                                        format!("approve-user-{uid}"),
                                        "Approve",
                                        theme.accent,
                                        theme.accent_text,
                                        move |s: &mut ClientApp| {
                                            s.emit_command(BackendCommand::ApprovePendingUser {
                                                user_id: uid,
                                            });
                                        },
                                    ))
                                    .child(button(
                                        format!("reject-user-{uid}"),
                                        "Reject",
                                        theme.danger,
                                        rune::Color::srgb_u8(255, 255, 255),
                                        move |s: &mut ClientApp| {
                                            s.emit_command(BackendCommand::RejectPendingUser {
                                                user_id: uid,
                                            });
                                        },
                                    )),
                            ),
                    );
                }
            }
            list
        }
        AdminTab::Moderation => {
            let current_uid = app.state.current_user_id();
            let mut mod_col = col()
                .gap(10.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .shrink()
                .min_h(0.0)
                .child(
                    text("Member Moderation")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(
                    text_input(&app.moderation_reason, type_::BODY)
                        .key("admin-mod-reason-input")
                        .w_full()
                        .px(12.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .placeholder("Optional moderation reason...", theme.text_muted)
                        .on_edit(|s: &mut ClientApp| &mut s.moderation_reason),
                );
            if let Some(info) = &app.info_banner {
                mod_col = mod_col.child(
                    text(info.clone())
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.accent),
                );
            }
            for user in app.state.users.values() {
                if Some(user.id) == current_uid {
                    continue;
                }
                let uid = user.id;
                mod_col = mod_col.child(
                    row()
                        .key(format!("admin-mod-user-{uid}"))
                        .w_full()
                        .px(12.0)
                        .py(8.0)
                        .justify_between()
                        .center_y()
                        .radius(8.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .child(
                            col()
                                .gap(1.0)
                                .child(
                                    text(user.display_name.clone())
                                        .font(TextStyle::new(13.0, 600.0))
                                        .color(theme.text),
                                )
                                .child(
                                    text(format!("@{}", user.username))
                                        .font(type_::LABEL)
                                        .color(theme.text_muted),
                                ),
                        )
                        .child(
                            row()
                                .gap(6.0)
                                .child(outline_button(
                                    format!("mod-timeout-{uid}"),
                                    "Timeout 10m",
                                    theme,
                                    move |s: &mut ClientApp| {
                                        let reason = s.moderation_reason.text.trim().to_string();
                                        s.emit_command(BackendCommand::TimeoutUser {
                                            user_id: uid,
                                            duration_secs: 600,
                                            reason: (!reason.is_empty()).then_some(reason),
                                        });
                                    },
                                ))
                                .child(outline_button(
                                    format!("mod-kick-{uid}"),
                                    "Kick",
                                    theme,
                                    move |s: &mut ClientApp| {
                                        let reason = s.moderation_reason.text.trim().to_string();
                                        s.emit_command(BackendCommand::KickUser {
                                            user_id: uid,
                                            reason: (!reason.is_empty()).then_some(reason),
                                        });
                                    },
                                ))
                                .child(button(
                                    format!("mod-ban-{uid}"),
                                    "Ban",
                                    theme.danger,
                                    rune::Color::srgb_u8(255, 255, 255),
                                    move |s: &mut ClientApp| {
                                        let reason = s.moderation_reason.text.trim().to_string();
                                        s.emit_command(BackendCommand::BanUser {
                                            user_id: uid,
                                            reason: (!reason.is_empty()).then_some(reason),
                                        });
                                    },
                                ))
                                .child(outline_button(
                                    format!("mod-unban-{uid}"),
                                    "Unban",
                                    theme,
                                    move |s: &mut ClientApp| {
                                        s.emit_command(BackendCommand::UnbanUser { user_id: uid });
                                    },
                                )),
                        ),
                );
            }
            mod_col
        }
        AdminTab::AuditLog => {
            let mut list = col()
                .gap(10.0)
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
                        .child(
                            text("Audit Log")
                                .font(TextStyle::new(16.0, 600.0))
                                .color(theme.text),
                        )
                        .child(outline_button(
                            "admin-refresh-audit-btn",
                            "Refresh",
                            theme,
                            |s: &mut ClientApp| s.emit_command(BackendCommand::LoadAuditLogs),
                        )),
                );
            if app.audit_logs.is_empty() {
                list = list.child(
                    text("No audit log entries loaded.")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                );
            } else {
                for entry in &app.audit_logs {
                    list = list.child(
                        row()
                            .key(format!("audit-{}", entry.id))
                            .w_full()
                            .px(12.0)
                            .py(8.0)
                            .justify_between()
                            .center_y()
                            .radius(8.0)
                            .fill(theme.surface)
                            .border(1.0, theme.border)
                            .child(
                                text(format!("{} • {}", entry.action, entry.target_type))
                                    .font(type_::BODY)
                                    .color(theme.text),
                            )
                            .child(
                                text(entry.target_id.as_deref().unwrap_or(""))
                                    .font(type_::LABEL)
                                    .color(theme.text_muted),
                            ),
                    );
                }
            }
            list
        }
        AdminTab::Storage => {
            let mut stats_col = col()
                .gap(12.0)
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .center_y()
                        .child(
                            text("Storage Usage")
                                .font(TextStyle::new(16.0, 600.0))
                                .color(theme.text),
                        )
                        .child(outline_button(
                            "admin-refresh-storage-btn",
                            "Refresh",
                            theme,
                            |s: &mut ClientApp| s.emit_command(BackendCommand::LoadStorageStats),
                        )),
                );
            if let Some(st) = &app.storage_stats {
                let mb = st.total_used_bytes as f64 / (1024.0 * 1024.0);
                stats_col = stats_col.child(
                    col()
                        .padding(14.0)
                        .gap(6.0)
                        .radius(8.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .child(
                            text(format!("Total Used: {mb:.2} MB ({} attachments)", st.total_attachment_count))
                                .font(type_::BODY)
                                .color(theme.text),
                        )
                        .child(
                            text(format!("Pending Uploads: {} ({} bytes)", st.pending_upload_count, st.pending_upload_bytes))
                                .font(type_::LABEL)
                                .color(theme.text_muted),
                        ),
                );
            } else if let Some(err) = &app.storage_load_error {
                stats_col = stats_col.child(
                    text(format!("Failed to load storage stats: {err}"))
                        .font(type_::BODY)
                        .color(theme.danger),
                );
            } else {
                stats_col = stats_col.child(
                    text("Loading storage stats...")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                );
            }
            stats_col
        }
    };

    let nav_rail = col()
        .w(196.0)
        .h_full()
        .padding(12.0)
        .gap(4.0)
        .fill(theme.sidebar)
        .child(
            el().px(8.0).pb(6.0).child(
                text("WORKSPACE ADMIN")
                    .font(TextStyle::new(10.5, 600.0))
                    .color(theme.text_muted),
            ),
        )
        .child(admin_tab_btn(app, theme, AdminTab::Workspace, "Workspace"))
        .child(admin_tab_btn(app, theme, AdminTab::Invites, "Invite Tokens"))
        .child(admin_tab_btn(app, theme, AdminTab::Roles, "Roles"))
        .child(admin_tab_btn(app, theme, AdminTab::Approvals, "Approvals"))
        .child(admin_tab_btn(app, theme, AdminTab::Moderation, "Moderation"))
        .child(admin_tab_btn(app, theme, AdminTab::AuditLog, "Audit Log"))
        .child(admin_tab_btn(app, theme, AdminTab::Storage, "Storage"))
        .child(el().grow(1.0))
        .child(close_icon_btn(theme));

    row()
        .key("modal-admin-panel")
        .w(780.0)
        .h(500.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(nav_rail)
        .child(el().w(1.0).h_full().fill(theme.border))
        .child(
            col()
                .key("admin-tab-content")
                .grow(1.0)
                .h_full()
                .padding(24.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .shrink()
                .min_h(0.0)
                .child(tab_body.transition(Transition::none())),
        )
}

fn admin_tab_btn(app: &ClientApp, theme: GridTheme, tab: AdminTab, label: &str) -> El {
    split_nav_item(
        &format!("admin-tab-{label}"),
        label,
        app.admin_tab == tab,
        theme,
        move |s: &mut ClientApp| s.admin_tab = tab,
    )
}

fn create_channel_modal(app: &ClientApp, theme: GridTheme) -> El {
    let mut cat_row = row().gap(6.0);
    for cat in &app.state.categories {
        let cid = cat.id;
        let selected = app.create_channel_category_id == Some(cid);
        cat_row = cat_row.child(
            el()
                .key(format!("create-ch-cat-{cid}"))
                .role("button")
                .focusable(true)
                .px(9.0)
                .py(5.0)
                .radius(6.0)
                .fill(if selected {
                    theme.accent_dim
                } else {
                    theme.surface
                })
                .hover(theme.surface_hover)
                .border(1.0, if selected { theme.accent } else { theme.border })
                .on_press(move |s: &mut ClientApp| {
                    s.create_channel_category_id = Some(cid);
                })
                .child(
                    text(cat.name.clone())
                        .font(TextStyle::new(11.5, 500.0))
                        .color(if selected { theme.text } else { theme.text_muted }),
                ),
        );
    }

    let mut modal = col()
        .key("modal-create-channel")
        .w(420.0)
        .padding(24.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text("Create Channel")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(close_icon_btn(theme)),
        )
        .child(
            text_input(&app.create_channel_name, type_::BODY)
                .key("create-channel-name-input")
                .label("Channel name")
                .placeholder("engineering-lab", theme.text_muted)
                .color(theme.text)
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(8.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .on_edit(|s: &mut ClientApp| &mut s.create_channel_name)
                .on_submit(|s: &mut ClientApp, _| {
                    let name = s.create_channel_name.text.trim().to_string();
                    if !name.is_empty() {
                        let category_id = s.create_channel_category_id;
                        let kind = if s.create_channel_private {
                            ChannelKind::PrivateText
                        } else {
                            ChannelKind::PublicText
                        };
                        s.create_channel_name.clear();
                        s.dispatch(AppAction::SetActiveModal(None));
                        s.emit_command(BackendCommand::CreateChannel {
                            name,
                            kind,
                            category_id,
                        });
                    }
                }),
        )
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text("CHANNEL VISIBILITY")
                        .font(TextStyle::new(10.5, 600.0))
                        .color(theme.text_muted),
                )
                .child(
                    row()
                        .gap(6.0)
                        .child(button(
                            "create-channel-public",
                            "Public",
                            if !app.create_channel_private {
                                theme.accent
                            } else {
                                theme.surface
                            },
                            if !app.create_channel_private {
                                theme.accent_text
                            } else {
                                theme.text_muted
                            },
                            |s: &mut ClientApp| s.create_channel_private = false,
                        ))
                        .child(button(
                            "create-channel-private",
                            "Private",
                            if app.create_channel_private {
                                theme.accent
                            } else {
                                theme.surface
                            },
                            if app.create_channel_private {
                                theme.accent_text
                            } else {
                                theme.text_muted
                            },
                            |s: &mut ClientApp| s.create_channel_private = true,
                        )),
                ),
        );

    if !app.state.categories.is_empty() {
        modal = modal.child(
            col()
                .gap(6.0)
                .child(
                    text("SECTION")
                        .font(TextStyle::new(10.5, 600.0))
                        .color(theme.text_muted),
                )
                .child(cat_row),
        );
    }

    modal.child(
        row()
            .w_full()
            .justify_end()
            .gap(8.0)
            .child(outline_button(
                "create-channel-cancel",
                "Cancel",
                theme,
                |s: &mut ClientApp| s.dispatch(AppAction::SetActiveModal(None)),
            ))
            .child(button(
                "create-channel-submit",
                "Create Channel",
                theme.accent,
                theme.accent_text,
                |s: &mut ClientApp| {
                    let name = s.create_channel_name.text.trim().to_string();
                    if !name.is_empty() {
                        let category_id = s.create_channel_category_id;
                        let kind = if s.create_channel_private {
                            ChannelKind::PrivateText
                        } else {
                            ChannelKind::PublicText
                        };
                        s.create_channel_name.clear();
                        s.dispatch(AppAction::SetActiveModal(None));
                        s.emit_command(BackendCommand::CreateChannel {
                            name,
                            kind,
                            category_id,
                        });
                    }
                },
            )),
    )
}

fn create_category_modal(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("modal-create-category")
        .w(420.0)
        .padding(24.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text("Create Section")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(close_icon_btn(theme)),
        )
        .child(
            text_input(&app.create_category_name, type_::BODY)
                .key("create-category-name-input")
                .label("Section name")
                .placeholder("Engineering", theme.text_muted)
                .color(theme.text)
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(8.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .on_edit(|s: &mut ClientApp| &mut s.create_category_name)
                .on_submit(|s: &mut ClientApp, _| {
                    let name = s.create_category_name.text.trim().to_string();
                    if !name.is_empty() {
                        s.create_category_name.clear();
                        s.dispatch(AppAction::SetActiveModal(None));
                        s.emit_command(BackendCommand::CreateCategory { name });
                    }
                }),
        )
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(outline_button(
                    "create-category-cancel",
                    "Cancel",
                    theme,
                    |s: &mut ClientApp| s.dispatch(AppAction::SetActiveModal(None)),
                ))
                .child(button(
                    "create-category-submit",
                    "Create Section",
                    theme.accent,
                    theme.accent_text,
                    |s: &mut ClientApp| {
                        let name = s.create_category_name.text.trim().to_string();
                        if !name.is_empty() {
                            s.create_category_name.clear();
                            s.dispatch(AppAction::SetActiveModal(None));
                            s.emit_command(BackendCommand::CreateCategory { name });
                        }
                    },
                )),
        )
}

fn new_dm_modal(app: &ClientApp, theme: GridTheme) -> El {
    let q = app.dm_filter.text.trim().to_lowercase();
    let current_uid = app.state.current_user_id();

    let mut users_list = col()
        .gap(6.0)
        .grow(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0);

    for user in app.state.users.values() {
        if Some(user.id) == current_uid {
            continue;
        }
        if !q.is_empty()
            && !user.display_name.to_lowercase().contains(&q)
            && !user.username.to_lowercase().contains(&q)
        {
            continue;
        }
        let uid = user.id;
        let selected = app.dm_selected_users.contains(&uid);
        users_list = users_list.child(
            row()
                .key(format!("dm-pick-{uid}"))
                .role("button")
                .focusable(true)
                .w_full()
                .px(10.0)
                .py(8.0)
                .gap(10.0)
                .justify_between()
                .center_y()
                .radius(8.0)
                .fill(if selected {
                    theme.accent_dim
                } else {
                    theme.surface
                })
                .hover(theme.surface_hover)
                .border(1.0, if selected { theme.accent } else { theme.border })
                .on_press(move |s: &mut ClientApp| {
                    if !s.dm_selected_users.remove(&uid) {
                        s.dm_selected_users.insert(uid);
                    }
                })
                .child(
                    row()
                        .gap(10.0)
                        .center_y()
                        .child(avatar_circle(
                            &user.display_name,
                            28.0,
                            theme.surface_hover,
                            theme.text,
                        ))
                        .child(
                            col()
                                .gap(1.0)
                                .child(
                                    text(user.display_name.clone())
                                        .font(TextStyle::new(13.0, 600.0))
                                        .color(theme.text),
                                )
                                .child(
                                    text(format!("@{}", user.username))
                                        .font(TextStyle::new(11.0, 400.0))
                                        .color(theme.text_muted),
                                ),
                        ),
                )
                .child(
                    text(if selected { "Selected" } else { "Select" })
                        .font(TextStyle::new(11.5, 600.0))
                        .color(if selected {
                            theme.accent
                        } else {
                            theme.text_muted
                        }),
                ),
        );
    }

    let selected_count = app.dm_selected_users.len();
    col()
        .key("modal-new-dm")
        .w(440.0)
        .h(450.0)
        .padding(20.0)
        .gap(12.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text("New Direct Message")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(close_icon_btn(theme)),
        )
        .child(
            text_input(&app.dm_filter, type_::BODY)
                .key("new-dm-filter-input")
                .placeholder("Filter members by name or username...", theme.text_muted)
                .color(theme.text)
                .w_full()
                .px(12.0)
                .py(9.0)
                .radius(8.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .on_edit(|s: &mut ClientApp| &mut s.dm_filter),
        )
        .child(users_list)
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(outline_button(
                    "dm-cancel-btn",
                    "Cancel",
                    theme,
                    |s: &mut ClientApp| {
                        s.dm_selected_users.clear();
                        s.dispatch(AppAction::SetActiveModal(None));
                    },
                ))
                .child(button(
                    "dm-start-btn",
                    if selected_count > 1 {
                        format!("Start Group DM ({selected_count})")
                    } else {
                        "Start Conversation".to_string()
                    },
                    theme.accent,
                    theme.accent_text,
                    |s: &mut ClientApp| {
                        if !s.dm_selected_users.is_empty() {
                            let user_ids: Vec<_> = s.dm_selected_users.drain().collect();
                            s.dispatch(AppAction::SetActiveModal(None));
                            s.emit_command(BackendCommand::StartDm { user_ids });
                        }
                    },
                )),
        )
}

fn server_switcher_modal(app: &ClientApp, theme: GridTheme) -> El {
    let mut list = col()
        .gap(8.0)
        .grow(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0);

    for profile in &app.state.profiles {
        let pid = profile.id;
        let is_active = app.state.active_profile_id == Some(pid);
        list = list.child(
            row()
                .key(format!("switcher-profile-{pid}"))
                .role("button")
                .focusable(true)
                .w_full()
                .px(12.0)
                .py(10.0)
                .justify_between()
                .center_y()
                .radius(8.0)
                .fill(if is_active {
                    theme.accent_dim
                } else {
                    theme.surface
                })
                .hover(theme.surface_hover)
                .border(1.0, if is_active { theme.accent } else { theme.border })
                .on_press(move |s: &mut ClientApp| {
                    s.dispatch(AppAction::SetActiveModal(None));
                    if !is_active {
                        s.dispatch(AppAction::SelectProfile(Some(pid)));
                        s.emit_command(BackendCommand::SelectProfile { profile_id: pid });
                    }
                })
                .child(
                    col()
                        .gap(2.0)
                        .child(
                            text(profile.name.clone())
                                .font(TextStyle::new(13.0, 600.0))
                                .color(theme.text),
                        )
                        .child(
                            text(profile.base_url.clone())
                                .font(TextStyle::new(11.0, 400.0))
                                .color(theme.text_muted),
                        ),
                )
                .child(
                    text(if is_active { "Connected" } else { "Switch" })
                        .font(TextStyle::new(11.5, 600.0))
                        .color(if is_active {
                            theme.accent
                        } else {
                            theme.text_muted
                        }),
                ),
        );
    }

    col()
        .key("modal-server-switcher")
        .w(460.0)
        .h(380.0)
        .padding(20.0)
        .gap(12.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text("Switch Server")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(close_icon_btn(theme)),
        )
        .child(list)
        .child(
            row().w_full().justify_end().child(outline_button(
                "switcher-manage-servers",
                "Manage / Add Server",
                theme,
                |s: &mut ClientApp| {
                    s.dispatch(AppAction::SetActiveModal(None));
                    s.dispatch(AppAction::Navigate(Screen::ServerPicker));
                },
            )),
        )
}

fn channel_settings_modal(
    app: &ClientApp,
    theme: GridTheme,
    channel_id: grid_proto::ChannelId,
) -> El {
    let current_name = app
        .state
        .channels
        .iter()
        .find(|c| c.id == channel_id)
        .map(|c| c.name.as_str())
        .unwrap_or("channel");

    col()
        .key("modal-channel-settings")
        .w(440.0)
        .padding(24.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(
                    text(format!("Channel Settings — #{current_name}"))
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.text),
                )
                .child(close_icon_btn(theme)),
        )
        .child(
            col()
                .gap(4.0)
                .child(
                    text("CHANNEL NAME")
                        .font(TextStyle::new(10.5, 600.0))
                        .color(theme.text_muted),
                )
                .child(
                    text_input(&app.channel_settings_name, type_::BODY)
                        .key("ch-settings-name-input")
                        .w_full()
                        .px(12.0)
                        .py(9.0)
                        .radius(8.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .color(theme.text)
                        .on_edit(|s: &mut ClientApp| &mut s.channel_settings_name),
                ),
        )
        .child(
            col()
                .gap(4.0)
                .child(
                    text("TOPIC")
                        .font(TextStyle::new(10.5, 600.0))
                        .color(theme.text_muted),
                )
                .child(
                    text_input(&app.channel_settings_topic, type_::BODY)
                        .key("ch-settings-topic-input")
                        .w_full()
                        .px(12.0)
                        .py(9.0)
                        .radius(8.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .placeholder("Channel topic...", theme.text_muted)
                        .color(theme.text)
                        .on_edit(|s: &mut ClientApp| &mut s.channel_settings_topic),
                ),
        )
        .child(
            col()
                .gap(4.0)
                .child(
                    text("SLOWMODE (SECONDS)")
                        .font(TextStyle::new(10.5, 600.0))
                        .color(theme.text_muted),
                )
                .child(
                    text_input(&app.channel_settings_slowmode, type_::BODY)
                        .key("ch-settings-slowmode-input")
                        .w(140.0)
                        .px(12.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .color(theme.text)
                        .on_edit(|s: &mut ClientApp| &mut s.channel_settings_slowmode),
                ),
        )
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(button(
                    "ch-settings-delete-btn",
                    "Delete Channel",
                    theme.danger,
                    rune::Color::srgb_u8(255, 255, 255),
                    move |s: &mut ClientApp| {
                        s.emit_command(BackendCommand::DeleteChannel { channel_id });
                    },
                ))
                .child(button(
                    "ch-settings-save-btn",
                    "Save Changes",
                    theme.accent,
                    theme.accent_text,
                    move |s: &mut ClientApp| {
                        let name = s.channel_settings_name.text.trim().to_string();
                        let topic_raw = s.channel_settings_topic.text.trim().to_string();
                        let slowmode = s
                            .channel_settings_slowmode
                            .text
                            .trim()
                            .parse::<i32>()
                            .ok();
                        s.emit_command(BackendCommand::UpdateChannel {
                            channel_id,
                            name: (!name.is_empty()).then_some(name),
                            topic: Some(if topic_raw.is_empty() {
                                None
                            } else {
                                Some(topic_raw)
                            }),
                            slowmode_secs: slowmode,
                            archived: None,
                        });
                    },
                )),
        )
}
