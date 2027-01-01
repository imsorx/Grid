use crate::app::{BackendCommand, ClientApp};
use crate::ui::theme::{GridTheme, badge, button};
use grid_client_core::net::tls::format_fingerprint_colon;
use grid_client_core::state::AppAction;
use rune::tok::type_;
use rune::{El, ScrollSpec, col, el, row, text, text_input};

/// Renders the Server Picker screen with saved profiles, LAN mDNS discovery,
/// manual `host:port` entry, and the TOFU TLS fingerprint confirmation dialog.
pub fn view(app: &ClientApp, theme: GridTheme) -> El {
    let mut main_col = col()
        .key("server-picker-screen")
        .w_full()
        .h_full()
        .padding(24.0)
        .gap(16.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(
            text("Grid — Select a LAN Server")
                .font(type_::TITLE)
                .color(theme.text),
        );

    if let Some(err) = &app.state.last_error {
        main_col = main_col.child(
            el()
                .key("server-picker-error")
                .padding(10.0)
                .radius(6.0)
                .fill(theme.danger)
                .child(text(err.clone()).font(type_::BODY).color(theme.text)),
        );
    }

    main_col = main_col
        .child(saved_profiles_section(app, theme))
        .child(discovered_servers_section(app, theme))
        .child(manual_connect_section(app, theme));

    if let Some(tofu) = &app.state.pending_tofu {
        main_col = main_col.child(tofu_dialog(theme, tofu));
    }

    main_col
}

fn saved_profiles_section(app: &ClientApp, theme: GridTheme) -> El {
    let mut section = col()
        .key("saved-profiles-section")
        .padding(12.0)
        .radius(8.0)
        .fill(theme.surface)
        .gap(8.0)
        .child(text("Saved Servers").font(type_::TITLE).color(theme.text));

    if app.state.profiles.is_empty() {
        section = section.child(
            text("No saved server profiles yet.")
                .font(type_::BODY)
                .color(theme.text),
        );
    } else {
        for (idx, profile) in app.state.profiles.iter().enumerate() {
            let profile_id = profile.id;
            let is_active = app.state.active_profile_id == Some(profile_id);
            let label = if is_active {
                format!("{} ({}) [Active]", profile.name, profile.base_url)
            } else {
                format!("{} ({})", profile.name, profile.base_url)
            };

            let item = row()
                .key(format!("saved-profile-{idx}"))
                .gap(8.0)
                .child(text(label).font(type_::BODY).color(theme.text))
                .child(button(
                    format!("profile-switch-{idx}"),
                    "Switch",
                    theme.accent,
                    theme.text,
                    move |s: &mut ClientApp| {
                        s.dispatch(AppAction::SelectProfile(Some(profile_id)));
                        s.emit_command(BackendCommand::SelectProfile { profile_id });
                    },
                ));
            section = section.child(item);
        }
    }

    section
}

fn discovered_servers_section(app: &ClientApp, theme: GridTheme) -> El {
    let mut section = col()
        .key("discovered-servers-section")
        .padding(12.0)
        .radius(8.0)
        .fill(theme.surface)
        .gap(8.0)
        .child(
            text("Discovered on LAN (_grid._tcp.local.)")
                .font(type_::TITLE)
                .color(theme.text),
        );

    if app.state.discovered_servers.is_empty() {
        section = section.child(
            text("Scanning local network for Grid servers...")
                .font(type_::BODY)
                .color(theme.text),
        );
    } else {
        for (idx, srv) in app.state.discovered_servers.iter().enumerate() {
            let fp_badge = if srv.tls_fingerprint.is_some() {
                badge(
                    format!("server-fp-badge-{idx}"),
                    "TLS",
                    theme.success,
                    theme.text,
                )
            } else {
                badge(
                    format!("server-fp-badge-{idx}"),
                    "TOFU",
                    theme.accent,
                    theme.text,
                )
            };

            let item = row()
                .key(format!("discovered-server-{idx}"))
                .gap(10.0)
                .child(
                    text(format!("{} ({}:{})", srv.name, srv.host, srv.port))
                        .font(type_::BODY)
                        .color(theme.text),
                )
                .child(fp_badge)
                .child(button(
                    format!("server-connect-{idx}"),
                    "Connect",
                    theme.accent,
                    theme.text,
                    move |s: &mut ClientApp| {
                        s.connect_discovered_server(idx);
                    },
                ));
            section = section.child(item);
        }
    }

    section
}

fn manual_connect_section(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("manual-connect-section")
        .padding(12.0)
        .radius(8.0)
        .fill(theme.surface)
        .gap(8.0)
        .child(
            text("Manual Connection (host:port or https://...)")
                .font(type_::TITLE)
                .color(theme.text),
        )
        .child(
            row()
                .gap(8.0)
                .child(
                    text_input(&app.manual_server_url, type_::BODY)
                        .key("manual-host-input")
                        .grow(1.0)
                        .padding(8.0)
                        .radius(6.0)
                        .fill(theme.bg)
                        .border(1.0, theme.accent)
                        .on_edit(|s: &mut ClientApp| &mut s.manual_server_url)
                        .on_submit(|s: &mut ClientApp, _| {
                            s.connect_manual_server();
                        }),
                )
                .child(button(
                    "manual-connect-btn",
                    "Connect",
                    theme.accent,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.connect_manual_server();
                    },
                )),
        )
}

fn tofu_dialog(
    theme: GridTheme,
    tofu: &grid_client_core::state::TofuPrompt,
) -> El {
    let title = tofu
        .server_name
        .as_deref()
        .unwrap_or("Unknown Grid Server");
    let formatted_fp = format_fingerprint_colon(&tofu.fingerprint_sha256);

    col()
        .key("tofu-confirm-dialog")
        .padding(16.0)
        .radius(8.0)
        .fill(theme.surface)
        .border(2.0, theme.accent)
        .gap(10.0)
        .child(
            text(format!("Trust TLS Certificate for {title}?"))
                .font(type_::TITLE)
                .color(theme.text),
        )
        .child(
            text(format!("URL: {}", tofu.base_url))
                .font(type_::BODY)
                .color(theme.text),
        )
        .child(
            text(format!("SHA-256 Fingerprint: {formatted_fp}"))
                .font(type_::BODY)
                .color(theme.text),
        )
        .child(
            row()
                .gap(8.0)
                .child(button(
                    "tofu-accept-btn",
                    "Trust & Continue",
                    theme.success,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.accept_tofu_prompt();
                    },
                ))
                .child(button(
                    "tofu-reject-btn",
                    "Cancel",
                    theme.danger,
                    theme.text,
                    |s: &mut ClientApp| {
                        s.dispatch(AppAction::DismissTofu);
                    },
                )),
        )
}
