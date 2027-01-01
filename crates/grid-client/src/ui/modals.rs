use crate::app::{AdminTab, BackendCommand, ClientApp, SettingsTab};
use crate::ui::theme::{GridTheme, button};
use grid_client_core::state::{ActiveModal, AppAction};
use grid_client_core::store::profiles::ThemeMode;
use rune::tok::type_;
use rune::{El, col, el, row, text};

/// Renders the active modal overlay (Search, User Settings, Admin Panel, or Channel modals).
pub fn view(app: &ClientApp, theme: GridTheme, modal: ActiveModal) -> El {
    match modal {
        ActiveModal::Search => search_modal(app, theme),
        ActiveModal::UserSettings => user_settings_modal(app, theme),
        ActiveModal::AdminPanel => admin_panel_modal(app, theme),
        ActiveModal::CreateChannel => create_channel_modal(theme),
        ActiveModal::ChannelSettings(ch_id) => channel_settings_modal(theme, ch_id),
    }
}

fn modal_header(title: &str, theme: GridTheme) -> El {
    row()
        .gap(12.0)
        .child(text(title).font(type_::TITLE).color(theme.text))
        .child(button(
            "modal-close-btn",
            "Close",
            theme.danger,
            theme.text,
            |s: &mut ClientApp| s.dispatch(AppAction::SetActiveModal(None)),
        ))
}

fn search_modal(app: &ClientApp, theme: GridTheme) -> El {
    let mut modal = col()
        .key("modal-search")
        .padding(20.0)
        .radius(8.0)
        .fill(theme.surface)
        .border(2.0, theme.accent)
        .gap(12.0)
        .child(modal_header("Search Messages & Files", theme))
        .child(
            row()
                .gap(8.0)
                .child(
                    el()
                        .key("search-query-input")
                        .padding(8.0)
                        .radius(6.0)
                        .fill(theme.bg)
                        .child(
                            text(if app.search_query.is_empty() {
                                "Search workspace...".to_string()
                            } else {
                                app.search_query.clone()
                            })
                            .font(type_::BODY)
                            .color(theme.text),
                        ),
                )
                .child(button(
                    "search-submit-btn",
                    "Search",
                    theme.accent,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.emit_command(BackendCommand::Search {
                            query: s.search_query.clone(),
                        });
                    },
                )),
        )
        .child(
            text(format!(
                "Messages ({}) | Files ({})",
                app.search_message_hits.len(),
                app.search_file_hits.len()
            ))
            .font(type_::BODY)
            .color(theme.text),
        );

    for hit in &app.search_message_hits {
        modal = modal.child(
            el()
                .key(format!("search-msg-hit-{}", hit.message.id))
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .child(
                    text(hit.message.body.as_deref().unwrap_or("[Encrypted]"))
                        .font(type_::BODY)
                        .color(theme.text),
                ),
        );
    }

    for hit in &app.search_file_hits {
        modal = modal.child(
            el()
                .key(format!("search-file-hit-{}", hit.id))
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .child(
                    text(format!("{} ({} B)", hit.filename, hit.size_bytes))
                        .font(type_::BODY)
                        .color(theme.text),
                ),
        );
    }

    modal
}

fn user_settings_modal(app: &ClientApp, theme: GridTheme) -> El {
    let mut modal = col()
        .key("modal-user-settings")
        .padding(20.0)
        .radius(8.0)
        .fill(theme.surface)
        .border(2.0, theme.accent)
        .gap(12.0)
        .child(modal_header("User Settings", theme))
        .child(
            row()
                .gap(8.0)
                .child(button(
                    "settings-tab-profile",
                    "Profile & Status",
                    if app.settings_tab == SettingsTab::Profile {
                        theme.accent
                    } else {
                        theme.bg
                    },
                    theme.text,
                    |s: &mut ClientApp| s.settings_tab = SettingsTab::Profile,
                ))
                .child(button(
                    "settings-tab-sessions",
                    "Sessions",
                    if app.settings_tab == SettingsTab::Sessions {
                        theme.accent
                    } else {
                        theme.bg
                    },
                    theme.text,
                    |s: &mut ClientApp| s.settings_tab = SettingsTab::Sessions,
                ))
                .child(button(
                    "settings-tab-security",
                    "TOTP 2FA",
                    if app.settings_tab == SettingsTab::Security {
                        theme.accent
                    } else {
                        theme.bg
                    },
                    theme.text,
                    |s: &mut ClientApp| s.settings_tab = SettingsTab::Security,
                ))
                .child(button(
                    "settings-tab-appearance",
                    "Theme",
                    if app.settings_tab == SettingsTab::Appearance {
                        theme.accent
                    } else {
                        theme.bg
                    },
                    theme.text,
                    |s: &mut ClientApp| s.settings_tab = SettingsTab::Appearance,
                )),
        );

    let body = match app.settings_tab {
        SettingsTab::Profile => {
            let user_line = app
                .state
                .current_user
                .as_ref()
                .map(|u| format!("{} (@{})", u.display_name, u.username))
                .unwrap_or_else(|| "Not signed in".to_string());
            col()
                .gap(8.0)
                .child(text(user_line).font(type_::BODY).color(theme.text))
                .child(
                    text("Avatar, status mode, and custom status")
                        .font(type_::BODY)
                        .color(theme.text),
                )
        }
        SettingsTab::Sessions => col()
            .gap(8.0)
            .child(text("Active Sessions").font(type_::BODY).color(theme.text))
            .child(button(
                "settings-logout-btn",
                "Sign Out",
                theme.danger,
                theme.text,
                |s: &mut ClientApp| s.emit_command(BackendCommand::Logout),
            )),
        SettingsTab::Security => {
            let totp_status = app
                .state
                .current_user
                .as_ref()
                .is_some_and(|u| u.totp_enabled);
            col()
                .gap(8.0)
                .child(
                    text(if totp_status {
                        "TOTP 2FA is enabled."
                    } else {
                        "TOTP 2FA is disabled."
                    })
                    .font(type_::BODY)
                    .color(theme.text),
                )
        }
        SettingsTab::Appearance => col()
            .gap(8.0)
            .child(
                text(format!("Current theme: {:?}", app.ui_prefs.theme))
                    .font(type_::BODY)
                    .color(theme.text),
            )
            .child(button(
                "settings-toggle-theme",
                "Toggle Dark / Light Theme",
                theme.accent,
                theme.text,
                |s: &mut ClientApp| {
                    s.ui_prefs.theme = match s.ui_prefs.theme {
                        ThemeMode::Dark => ThemeMode::Light,
                        ThemeMode::Light => ThemeMode::Dark,
                    };
                },
            )),
    };

    modal = modal.child(body);
    modal
}

fn admin_panel_modal(app: &ClientApp, theme: GridTheme) -> El {
    let mut modal = col()
        .key("modal-admin-panel")
        .padding(20.0)
        .radius(8.0)
        .fill(theme.surface)
        .border(2.0, theme.accent)
        .gap(12.0)
        .child(modal_header("Workspace Administration", theme))
        .child(
            row()
                .gap(6.0)
                .child(admin_tab_btn(app, theme, AdminTab::Workspace, "Workspace"))
                .child(admin_tab_btn(app, theme, AdminTab::Roles, "Roles"))
                .child(admin_tab_btn(app, theme, AdminTab::Invites, "Invites"))
                .child(admin_tab_btn(app, theme, AdminTab::Approvals, "Approvals"))
                .child(admin_tab_btn(app, theme, AdminTab::Moderation, "Moderation"))
                .child(admin_tab_btn(app, theme, AdminTab::AuditLog, "Audit Log"))
                .child(admin_tab_btn(app, theme, AdminTab::Storage, "Storage")),
        );

    let tab_body = match app.admin_tab {
        AdminTab::Workspace => {
            let name = app
                .state
                .workspace
                .as_ref()
                .map(|w| w.name.as_str())
                .unwrap_or("Workspace");
            text(format!("Workspace Settings: {name}"))
                .font(type_::BODY)
                .color(theme.text)
        }
        AdminTab::Roles => text(format!("Roles Matrix ({} roles)", app.state.roles.len()))
            .font(type_::BODY)
            .color(theme.text),
        AdminTab::Invites => text("Invites Management")
            .font(type_::BODY)
            .color(theme.text),
        AdminTab::Approvals => text("Pending Member Approvals")
            .font(type_::BODY)
            .color(theme.text),
        AdminTab::Moderation => text("Moderation (Kick / Ban / Timeout)")
            .font(type_::BODY)
            .color(theme.text),
        AdminTab::AuditLog => text("Audit Log Viewer")
            .font(type_::BODY)
            .color(theme.text),
        AdminTab::Storage => text("Storage Quota & Retention Usage")
            .font(type_::BODY)
            .color(theme.text),
    };

    modal = modal.child(
        el()
            .key("admin-tab-content")
            .padding(12.0)
            .radius(6.0)
            .fill(theme.bg)
            .child(tab_body),
    );

    modal
}

fn admin_tab_btn(app: &ClientApp, theme: GridTheme, tab: AdminTab, label: &str) -> El {
    button(
        format!("admin-tab-{label}"),
        label,
        if app.admin_tab == tab {
            theme.accent
        } else {
            theme.bg
        },
        theme.text,
        move |s: &mut ClientApp| s.admin_tab = tab,
    )
}

fn create_channel_modal(theme: GridTheme) -> El {
    col()
        .key("modal-create-channel")
        .padding(20.0)
        .radius(8.0)
        .fill(theme.surface)
        .border(2.0, theme.accent)
        .gap(12.0)
        .child(modal_header("Create Channel", theme))
}

fn channel_settings_modal(theme: GridTheme, channel_id: grid_proto::ChannelId) -> El {
    col()
        .key("modal-channel-settings")
        .padding(20.0)
        .radius(8.0)
        .fill(theme.surface)
        .border(2.0, theme.accent)
        .gap(12.0)
        .child(modal_header(
            &format!("Channel Settings ({channel_id})"),
            theme,
        ))
}
