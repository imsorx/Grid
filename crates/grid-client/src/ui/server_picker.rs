use crate::app::{BackendCommand, ClientApp};
use crate::ui::theme::{
    GridTheme, badge, button, glyph, icons, outline_button, status_dot, window_titlebar,
};
use grid_client_core::net::tls::format_fingerprint_colon;
use grid_client_core::state::{AppAction, TofuPrompt};
use rune::tok::type_;
use rune::{El, ScrollSpec, TextStyle, col, el, row, text, text_input};

/// Renders the calm, centered Entry / Server Picker screen with custom titlebar
/// and an optional TOFU TLS verification modal overlay.
pub fn view(app: &ClientApp, theme: GridTheme) -> El {
    let titlebar = window_titlebar(
        "entry-titlebar",
        theme,
        row()
            .gap(8.0)
            .center_y()
            .child(glyph(&icons::GRID_LOGO, 16.0, theme.accent))
            .child(text("Grid").font(TextStyle::new(13.0, 600.0)).color(theme.text))
            .child(badge("entry-lan-badge", "• LAN", theme.accent_dim, theme.accent)),
        None,
        None,
    );

    let mut card = col()
        .w(440.0)
        .padding(28.0)
        .gap(18.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    row()
                        .gap(8.0)
                        .center_y()
                        .child(glyph(&icons::GRID_LOGO, 20.0, theme.accent))
                        .child(text("Grid").font(TextStyle::new(18.0, 600.0)).color(theme.text)),
                )
                .child(
                    text("Connect to a Workspace")
                        .font(TextStyle::new(20.0, 600.0))
                        .color(theme.text),
                )
                .child(
                    text("Select an auto-discovered local server or enter an address.")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                ),
        );

    if let Some(err) = &app.state.last_error {
        card = card.child(
            row()
                .key("server-picker-error")
                .w_full()
                .px(12.0)
                .py(10.0)
                .gap(8.0)
                .justify_between()
                .center_y()
                .radius(8.0)
                .fill(theme.danger.alpha(0.16))
                .border(1.0, theme.danger)
                .transition(rune::Transition::none())
                .child(
                    el().grow(1.0).shrink().child(
                        text(err.clone()).font(type_::BODY).color(theme.text),
                    ),
                )
                .child(
                    el()
                        .key("server-picker-error-dismiss")
                        .role("button")
                        .focusable(true)
                        .px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .on_press(|s: &mut ClientApp| s.dispatch(AppAction::SetError(None)))
                        .child(
                            text("×")
                                .font(TextStyle::new(14.0, 600.0))
                                .color(theme.text_muted),
                        ),
                ),
        );
    }

    card = card
        .child(available_servers_section(app, theme))
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(manual_connect_section(app, theme));

    let body = col()
        .key("server-picker-screen")
        .w_full()
        .grow(1.0)
        .center()
        .padding(24.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .shrink()
        .min_h(0.0)
        .child(card);

    let mut root = col()
        .w_full()
        .h_full()
        .child(titlebar)
        .child(body);

    if let Some(tofu) = &app.state.pending_tofu {
        let overlay = el()
            .key("tofu-modal-overlay")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(theme.bg.alpha(0.75))
            .transition(rune::Transition::none())
            .child(tofu_dialog(theme, tofu).transition(rune::Transition::scale(0.97)));
        root = root.child(overlay);
    }

    root
}

fn available_servers_section(app: &ClientApp, theme: GridTheme) -> El {
    let mut section = col()
        .key("available-servers-section")
        .w_full()
        .gap(8.0)
        .child(
            text("AVAILABLE ON LAN")
                .font(TextStyle::new(11.0, 600.0))
                .color(theme.text_muted),
        );

    if app.state.profiles.is_empty() && app.state.discovered_servers.is_empty() {
        section = section.child(
            row()
                .w_full()
                .px(12.0)
                .py(11.0)
                .gap(8.0)
                .center_y()
                .radius(8.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(status_dot(theme.accent, 7.0))
                .child(
                    text("Scanning local network (_grid._tcp.local.)...")
                        .font(type_::BODY)
                        .color(theme.text_muted),
                ),
        );
        return section;
    }

    let saved_urls: std::collections::HashSet<&str> = app
        .state
        .profiles
        .iter()
        .map(|p| p.base_url.as_str())
        .collect();

    if !app.state.profiles.is_empty() {
        section = section.child(
            text("SAVED WORKSPACES")
                .font(TextStyle::new(10.5, 600.0))
                .color(theme.text_muted),
        );
    }

    for (idx, profile) in app.state.profiles.iter().enumerate() {
        let profile_id = profile.id;
        let is_active = app.state.active_profile_id == Some(profile_id);
        let is_connecting = app.connecting_target.as_deref() == Some(profile.base_url.as_str());
        let target_url = profile.base_url.clone();
        let display_name = if profile.name == profile.base_url {
            "Saved Workspace".to_string()
        } else {
            profile.name.clone()
        };
        let url_sub = profile
            .base_url
            .trim_start_matches("https://")
            .trim_start_matches("http://");

        let item = row()
            .key(format!("saved-profile-{idx}"))
            .role("button")
            .focusable(true)
            .w_full()
            .px(12.0)
            .py(10.0)
            .justify_between()
            .center_y()
            .radius(8.0)
            .fill(if is_active {
                theme.surface_hover
            } else {
                theme.surface
            })
            .hover(theme.surface_hover)
            .border(1.0, theme.border)
            .on_press(move |s: &mut ClientApp| {
                s.connecting_target = Some(target_url.clone());
                s.dispatch(AppAction::SelectProfile(Some(profile_id)));
                s.emit_command(BackendCommand::SelectProfile { profile_id });
            })
            .child(
                row()
                    .gap(9.0)
                    .center_y()
                    .child(status_dot(
                        if is_connecting {
                            theme.warning
                        } else {
                            theme.accent
                        },
                        7.0,
                    ))
                    .child(
                        text(format!("{display_name}  •  {url_sub}"))
                            .font(type_::BODY)
                            .color(theme.text),
                    ),
            )
            .child(
                row()
                    .gap(6.0)
                    .center_y()
                    .child(badge(
                        format!("profile-switch-{idx}"),
                        if is_connecting {
                            "Connecting..."
                        } else if is_active {
                            "Open"
                        } else {
                            "Saved"
                        },
                        theme.accent_dim,
                        theme.accent,
                    ))
                    .child(
                        el()
                            .key(format!("profile-remove-{idx}"))
                            .role("button")
                            .label("Remove server")
                            .focusable(true)
                            .size(22.0, 22.0)
                            .center()
                            .radius(5.0)
                            .hover(theme.bg)
                            .on_press(move |s: &mut ClientApp| {
                                s.emit_command(BackendCommand::RemoveProfile { profile_id });
                            })
                            .child(glyph(&icons::CLOSE, 11.0, theme.text_muted)),
                    ),
            );
        section = section.child(item);
    }

    let undiscovered: Vec<(usize, &_)> = app
        .state
        .discovered_servers
        .iter()
        .enumerate()
        .filter(|(_, srv)| {
            let url = format!("https://{}:{}", srv.host, srv.port);
            !saved_urls.contains(url.as_str())
        })
        .collect();

    if !undiscovered.is_empty() {
        section = section.child(
            text("DISCOVERED ON LAN")
                .font(TextStyle::new(10.5, 600.0))
                .color(theme.text_muted),
        );
    }

    for (idx, srv) in undiscovered {
        let name = srv.name.clone();
        let host_port = format!("{}:{}", srv.host, srv.port);
        let full_url = format!("https://{host_port}");
        let is_connecting = app.connecting_target.as_deref() == Some(full_url.as_str());

        let item = row()
            .key(format!("discovered-server-{idx}"))
            .role("button")
            .focusable(true)
            .w_full()
            .px(12.0)
            .py(10.0)
            .justify_between()
            .center_y()
            .radius(8.0)
            .fill(theme.surface)
            .hover(theme.surface_hover)
            .border(1.0, theme.border)
            .on_press(move |s: &mut ClientApp| s.connect_discovered_server(idx))
            .child(
                row()
                    .gap(9.0)
                    .center_y()
                    .child(status_dot(
                        if is_connecting {
                            theme.warning
                        } else {
                            theme.accent
                        },
                        7.0,
                    ))
                    .child(
                        text(format!("{name}  •  {host_port}"))
                            .font(type_::BODY)
                            .color(theme.text),
                    ),
            )
            .child(badge(
                format!("server-connect-{idx}"),
                if is_connecting { "Connecting..." } else { "Connect" },
                theme.accent_dim,
                theme.accent,
            ));
        section = section.child(item);
    }

    section
}

fn manual_connect_section(app: &ClientApp, theme: GridTheme) -> El {
    let manual_busy = app.connecting_target.is_some();
    col()
        .key("manual-connect-section")
        .w_full()
        .gap(10.0)
        .child(
            text("MANUAL CONNECTION")
                .font(TextStyle::new(11.0, 600.0))
                .color(theme.text_muted),
        )
        .child(
            text_input(&app.manual_server_url, type_::BODY)
                .key("manual-host-input")
                .label("Server address")
                .placeholder("192.168.1.50:8080", theme.text_muted)
                .color(theme.text)
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(8.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .on_edit(|s: &mut ClientApp| &mut s.manual_server_url)
                .on_submit(|s: &mut ClientApp, _| s.connect_manual_server()),
        )
        .child(
            button(
                "manual-connect-btn",
                if manual_busy { "Connecting..." } else { "Connect" },
                theme.accent,
                theme.accent_text,
                |s: &mut ClientApp| s.connect_manual_server(),
            )
            .w_full(),
        )
        .child(
            text("Searching local network (_grid._tcp.local.) • Offline-only node")
                .font(TextStyle::new(11.0, 400.0))
                .color(theme.text_muted),
        )
}

fn tofu_dialog(theme: GridTheme, tofu: &TofuPrompt) -> El {
    let title = tofu.server_name.as_deref().unwrap_or("Local Grid Server");
    let display_fp = format_fingerprint_colon(&tofu.fingerprint_sha256);
    let url_clean = tofu
        .base_url
        .trim_start_matches("https://")
        .trim_start_matches("http://");

    col()
        .key("tofu-confirm-dialog")
        .w(440.0)
        .padding(24.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(
            1.0,
            if tofu.is_mismatch {
                theme.danger
            } else {
                theme.border
            },
        )
        .gap(14.0)
        .child(
            col()
                .w_full()
                .center()
                .gap(6.0)
                .child(glyph(
                    &icons::SHIELD,
                    28.0,
                    if tofu.is_mismatch {
                        theme.danger
                    } else {
                        theme.accent
                    },
                ))
                .child(
                    text(if tofu.is_mismatch {
                        "Certificate Changed"
                    } else {
                        "Verify Server Security"
                    })
                    .font(TextStyle::new(18.0, 600.0))
                    .color(if tofu.is_mismatch {
                        theme.danger
                    } else {
                        theme.text
                    }),
                )
                .child(
                    text(if tofu.is_mismatch {
                        "WARNING: This server's TLS certificate does not match the pinned fingerprint. Only trust if the server was reinstalled."
                    } else {
                        "First time connecting to this local server"
                    })
                    .font(type_::BODY)
                    .color(if tofu.is_mismatch {
                        theme.danger
                    } else {
                        theme.text_muted
                    }),
                ),
        )
        .child(
            col()
                .w_full()
                .padding(14.0)
                .gap(10.0)
                .radius(10.0)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(
                    col()
                        .gap(2.0)
                        .child(
                            text("TARGET SERVER")
                                .font(TextStyle::new(10.0, 600.0))
                                .color(theme.text_muted),
                        )
                        .child(
                            text(format!("{title} • {url_clean}"))
                                .font(TextStyle::new(13.0, 600.0))
                                .color(theme.text),
                        ),
                )
                .child(
                    col()
                        .gap(4.0)
                        .child(
                            text("SHA-256 CERTIFICATE FINGERPRINT")
                                .font(TextStyle::new(10.0, 600.0))
                                .color(theme.text_muted),
                        )
                        .child(
                            el()
                                .w_full()
                                .padding(10.0)
                                .radius(6.0)
                                .fill(theme.bg)
                                .border(1.0, theme.border)
                                .child(
                                    text(format!("SHA-256: {display_fp}"))
                                        .font(TextStyle::new(11.5, 500.0))
                                        .color(theme.text)
                                        .wrap(),
                                ),
                        ),
                )
                .child(
                    text("This server uses a self-signed local TLS certificate. Once trusted, Grid verifies this fingerprint on every future connection.")
                        .font(TextStyle::new(11.5, 400.0))
                        .color(theme.text_muted)
                        .wrap(),
                ),
        )
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(outline_button(
                    "tofu-reject-btn",
                    "Cancel",
                    theme,
                    |s: &mut ClientApp| s.dispatch(AppAction::DismissTofu),
                ))
                .child(button(
                    "tofu-accept-btn",
                    "Trust & Connect",
                    theme.accent,
                    theme.accent_text,
                    |s: &mut ClientApp| s.accept_tofu_prompt(),
                )),
        )
}
