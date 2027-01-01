use crate::app::{BackendCommand, ClientApp};
use crate::ui::theme::{GridTheme, avatar_circle, badge, button, pill_button};
use grid_client_core::net::tls::format_fingerprint_colon;
use grid_client_core::state::AppAction;
use rune::tok::type_;
use rune::{El, ScrollSpec, col, el, row, text, text_input};

/// Renders the centered Server Picker card (`login.png`-inspired layout) with
/// saved servers, LAN discovery, manual address entry, and TOFU verification.
pub fn view(app: &ClientApp, theme: GridTheme) -> El {
    let mut card = col()
        .w(460.0)
        .padding(28.0)
        .gap(18.0)
        .radius(14.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(
            col()
                .w_full()
                .center()
                .gap(6.0)
                .child(avatar_circle("G", 48.0, theme.accent, theme.accent_text))
                .child(
                    text("Welcome to Grid")
                        .font(type_::TITLE)
                        .color(theme.text),
                )
                .child(
                    text("Connect to a server on your local network")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                ),
        );

    if let Some(err) = &app.state.last_error {
        card = card.child(
            el()
                .key("server-picker-error")
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(8.0)
                .fill(theme.danger)
                .child(text(err.clone()).font(type_::BODY).color(theme.text)),
        );
    }

    card = card
        .child(saved_profiles_section(app, theme))
        .child(discovered_servers_section(app, theme))
        .child(manual_connect_section(app, theme));

    if let Some(tofu) = &app.state.pending_tofu {
        card = card.child(tofu_dialog(theme, tofu));
    }

    col()
        .key("server-picker-screen")
        .w_full()
        .h_full()
        .center()
        .padding(24.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(card)
}

fn saved_profiles_section(app: &ClientApp, theme: GridTheme) -> El {
    let mut section = col()
        .key("saved-profiles-section")
        .w_full()
        .gap(8.0)
        .child(
            text("SAVED SERVERS")
                .font(type_::LABEL)
                .color(theme.text_muted),
        );

    if app.state.profiles.is_empty() {
        section = section.child(
            el()
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(10.0)
                .fill(theme.surface)
                .child(
                    text("No saved servers yet.")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                ),
        );
    } else {
        for (idx, profile) in app.state.profiles.iter().enumerate() {
            let profile_id = profile.id;
            let is_active = app.state.active_profile_id == Some(profile_id);
            let display_name = if profile.name == profile.base_url {
                "Grid Server".to_string()
            } else {
                profile.name.clone()
            };
            let url_sub = profile
                .base_url
                .trim_start_matches("https://")
                .trim_start_matches("http://");

            let item = row()
                .key(format!("saved-profile-{idx}"))
                .w_full()
                .px(12.0)
                .py(10.0)
                .justify_between()
                .center_y()
                .radius(10.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(
                    row()
                        .gap(10.0)
                        .center_y()
                        .child(avatar_circle(&display_name, 32.0, theme.surface_hover, theme.text))
                        .child(
                            col()
                                .gap(2.0)
                                .child(text(display_name).font(type_::BODY).color(theme.text))
                                .child(text(url_sub).font(type_::LABEL).color(theme.text_muted)),
                        ),
                )
                .child(button(
                    format!("profile-switch-{idx}"),
                    if is_active { "Open" } else { "Connect" },
                    theme.accent,
                    theme.accent_text,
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
        .w_full()
        .gap(8.0)
        .child(
            text("NEARBY ON NETWORK")
                .font(type_::LABEL)
                .color(theme.text_muted),
        );

    if app.state.discovered_servers.is_empty() {
        section = section.child(
            el()
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(10.0)
                .fill(theme.surface)
                .child(
                    text("Scanning local network...")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                ),
        );
    } else {
        for (idx, srv) in app.state.discovered_servers.iter().enumerate() {
            let name = srv.name.clone();
            let host_port = format!("{}:{}", srv.host, srv.port);
            let fp = srv.tls_fingerprint.clone();

            let mut info = row()
                .gap(10.0)
                .center_y()
                .child(avatar_circle(&name, 32.0, theme.surface_hover, theme.text))
                .child(
                    col()
                        .gap(2.0)
                        .child(text(name).font(type_::BODY).color(theme.text))
                        .child(text(host_port).font(type_::LABEL).color(theme.text_muted)),
                );
            if fp.is_some() {
                info = info.child(badge(
                    format!("discovered-tls-{idx}"),
                    "TLS",
                    theme.surface_hover,
                    theme.accent,
                ));
            }

            let item = row()
                .key(format!("discovered-server-{idx}"))
                .w_full()
                .px(12.0)
                .py(10.0)
                .justify_between()
                .center_y()
                .radius(10.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(info)
                .child(button(
                    format!("server-connect-{idx}"),
                    "Connect",
                    theme.accent,
                    theme.accent_text,
                    move |s: &mut ClientApp| s.connect_discovered_server(idx),
                ));
            section = section.child(item);
        }
    }

    section
}

fn manual_connect_section(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("manual-connect-section")
        .w_full()
        .gap(8.0)
        .child(
            text("CONNECT BY ADDRESS")
                .font(type_::LABEL)
                .color(theme.text_muted),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text_input(&app.manual_server_url, type_::BODY)
                        .key("manual-host-input")
                        .label("Server address")
                        .placeholder("192.168.1.50:8080", theme.text_muted)
                        .color(theme.text)
                        .grow(1.0)
                        .px(14.0)
                        .py(10.0)
                        .radius(20.0)
                        .fill(theme.surface)
                        .border(1.0, theme.border)
                        .on_edit(|s: &mut ClientApp| &mut s.manual_server_url)
                        .on_submit(|s: &mut ClientApp, _| s.connect_manual_server()),
                )
                .child(pill_button(
                    "manual-connect-btn",
                    "Connect",
                    theme.accent,
                    theme.accent_text,
                    |s: &mut ClientApp| s.connect_manual_server(),
                )),
        )
}

fn tofu_dialog(theme: GridTheme, tofu: &grid_client_core::state::TofuPrompt) -> El {
    let title = tofu
        .server_name
        .as_deref()
        .unwrap_or("Grid Server");
    let display_fp = format_fingerprint_colon(&tofu.fingerprint_sha256);

    col()
        .key("tofu-confirm-dialog")
        .w_full()
        .padding(14.0)
        .radius(10.0)
        .fill(theme.surface)
        .border(1.0, theme.accent)
        .gap(8.0)
        .child(
            text(format!("Verify Certificate — {title}"))
                .font(type_::TITLE)
                .color(theme.text),
        )
        .child(
            text(format!("Trust certificate for {}?", tofu.base_url))
                .font(type_::BODY)
                .color(theme.text_muted),
        )
        .child(
            el()
                .w_full()
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .child(text(display_fp).font(type_::LABEL).color(theme.text)),
        )
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(button(
                    "tofu-reject-btn",
                    "Cancel",
                    theme.surface_hover,
                    theme.text,
                    |s: &mut ClientApp| s.dispatch(AppAction::DismissTofu),
                ))
                .child(button(
                    "tofu-accept-btn",
                    "Trust & Continue",
                    theme.accent,
                    theme.accent_text,
                    |s: &mut ClientApp| s.accept_tofu_prompt(),
                )),
        )
}
