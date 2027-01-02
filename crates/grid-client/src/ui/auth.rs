use crate::app::{AuthMode, BackendCommand, ClientApp};
use crate::ui::theme::{GridTheme, button, glyph, icons, window_titlebar};
use grid_client_core::state::{AppAction, Screen};
use grid_proto::models::RegistrationMode;
use rune::tok::type_;
use rune::{El, TextStyle, col, el, row, text, text_input};
use rune_kit::SegmentedControl;

/// Renders the centered Authentication screen with custom titlebar, workspace banner,
/// and Sign In / Create Account / 2FA segmented toggle.
pub fn view(app: &ClientApp, theme: GridTheme) -> El {
    let kit = theme.kit();
    let server_label = app
        .state
        .profiles
        .iter()
        .find(|p| Some(p.id) == app.state.active_profile_id)
        .map(|p| {
            let host = p
                .base_url
                .trim_start_matches("https://")
                .trim_start_matches("http://");
            if p.name == p.base_url {
                host.to_string()
            } else {
                format!("{} • {host}", p.name)
            }
        })
        .unwrap_or_else(|| "Local LAN Server".to_string());

    let titlebar = window_titlebar(
        "auth-titlebar",
        theme,
        row()
            .gap(8.0)
            .center_y()
            .child(glyph(&icons::GRID_LOGO, 16.0, theme.accent))
            .child(
                text("Grid • LAN Authentication")
                    .font(TextStyle::new(13.0, 500.0))
                    .color(theme.text_muted),
            ),
        None,
        None,
    );

    let tab_index = match app.auth_mode {
        AuthMode::Login => Some(0),
        AuthMode::Register => Some(1),
        AuthMode::Totp => None,
    };

    let tabs = SegmentedControl::new(&["Sign In", "Create Account"], tab_index)
        .width(Some(364.0))
        .on_pick(|s: &mut ClientApp, idx, _| {
            s.auth_mode = if idx == 0 {
                AuthMode::Login
            } else {
                AuthMode::Register
            };
            s.dispatch(AppAction::SetError(None));
            s.info_banner = None;
        })
        .build(&kit);

    let mut card = col()
        .w(420.0)
        .padding(28.0)
        .gap(16.0)
        .radius(12.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(glyph(&icons::GRID_LOGO, 20.0, theme.accent))
                .child(
                    text("Grid")
                        .font(TextStyle::new(18.0, 600.0))
                        .color(theme.text),
                ),
        )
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
                    text(format!("Connected to {server_label}"))
                        .font(TextStyle::new(12.0, 400.0))
                        .color(theme.text_muted)
                        .truncate(),
                )
                .child(
                    el()
                        .key("auth-back-server-picker")
                        .role("button")
                        .focusable(true)
                        .on_press(|s: &mut ClientApp| {
                            s.auth_password.clear();
                            s.auth_totp_code.clear();
                            s.auth_totp_challenge = None;
                            s.auth_mode = AuthMode::Login;
                            s.dispatch(AppAction::SetError(None));
                            s.info_banner = None;
                            s.dispatch(AppAction::SetServerInfo(None));
                            s.dispatch(AppAction::Navigate(Screen::ServerPicker));
                        })
                        .child(
                            text("Switch Server")
                                .font(TextStyle::new(12.0, 600.0))
                                .color(theme.accent),
                        ),
                ),
        )
        .child(tabs);

    if let Some(info) = &app.info_banner {
        card = card.child(
            el()
                .key("auth-info")
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(8.0)
                .fill(theme.accent_dim)
                .border(1.0, theme.accent)
                .child(text(info.clone()).font(type_::BODY).color(theme.text)),
        );
    }

    if let Some(err) = &app.state.last_error {
        card = card.child(
            row()
                .key("auth-error")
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
                        .key("auth-error-dismiss")
                        .role("button")
                        .focusable(true)
                        .px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .on_press(|s: &mut ClientApp| s.dispatch(AppAction::SetError(None)))
                        .child(glyph(&icons::CLOSE, 12.0, theme.text_muted)),
                ),
        );
    }

    let form = match app.auth_mode {
        AuthMode::Login => login_form(app, theme),
        AuthMode::Register => register_form(app, theme),
        AuthMode::Totp => totp_form(app, theme),
    };

    card = card.child(form).child(
        col()
            .w_full()
            .center()
            .pt(2.0)
            .child(
                text("Authentication is handled locally on this server • No cloud sync.")
                    .font(TextStyle::new(11.0, 400.0))
                    .color(theme.text_muted),
            ),
    );

    col()
        .key("auth-screen")
        .w_full()
        .h_full()
        .child(titlebar)
        .child(
            col()
                .w_full()
                .grow(1.0)
                .center()
                .padding(24.0)
                .child(card),
        )
}

fn labeled_field(
    key: &str,
    label: &str,
    placeholder_text: &str,
    edit: &rune::TextEdit,
    theme: GridTheme,
    secure: bool,
    on_edit: impl Fn(&mut ClientApp) -> &mut rune::TextEdit + 'static,
    on_submit: Option<fn(&mut ClientApp)>,
) -> El {
    let mut input = text_input(edit, type_::BODY)
        .key(key)
        .label(label)
        .placeholder(placeholder_text, theme.text_muted)
        .color(theme.text)
        .w_full()
        .px(12.0)
        .py(10.0)
        .radius(8.0)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .on_edit(on_edit);

    if secure {
        input = input.secure();
    }
    if let Some(cb) = on_submit {
        input = input.on_submit(move |s: &mut ClientApp, _| cb(s));
    }

    col()
        .w_full()
        .gap(5.0)
        .child(
            text(label.to_uppercase())
                .font(TextStyle::new(10.5, 600.0))
                .color(theme.text_muted),
        )
        .child(input)
}

fn login_form(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("auth-login-form")
        .w_full()
        .gap(12.0)
        .child(labeled_field(
            "auth-username-input",
            "Username",
            "alex_m",
            &app.auth_username,
            theme,
            false,
            |s: &mut ClientApp| &mut s.auth_username,
            Some(submit_login),
        ))
        .child(labeled_field(
            "auth-password-input",
            "Password",
            "••••••••••••",
            &app.auth_password,
            theme,
            true,
            |s: &mut ClientApp| &mut s.auth_password,
            Some(submit_login),
        ))
        .child(
            button(
                "auth-login-submit",
                "Sign In",
                theme.accent,
                theme.accent_text,
                submit_login,
            )
            .w_full(),
        )
}

fn register_form(app: &ClientApp, theme: GridTheme) -> El {
    let reg_mode = app
        .state
        .server_info
        .as_ref()
        .map(|i| i.registration_mode)
        .or_else(|| app.state.workspace.as_ref().map(|w| w.registration_mode))
        .unwrap_or(RegistrationMode::InviteOnly);

    let mode_hint = match reg_mode {
        RegistrationMode::InviteOnly => "Invite token required to join this workspace.",
        RegistrationMode::AdminApproval => "Account will await admin approval.",
        RegistrationMode::Open => "Open workspace — join immediately.",
    };

    let mut form = col()
        .key("auth-register-form")
        .w_full()
        .gap(10.0)
        .child(text(mode_hint).font(type_::LABEL).color(theme.text_muted))
        .child(labeled_field(
            "auth-reg-username-input",
            "Username",
            "alex_m",
            &app.auth_username,
            theme,
            false,
            |s: &mut ClientApp| &mut s.auth_username,
            None,
        ))
        .child(labeled_field(
            "auth-reg-display-input",
            "Display Name",
            "Alex M",
            &app.auth_display_name,
            theme,
            false,
            |s: &mut ClientApp| &mut s.auth_display_name,
            None,
        ))
        .child(labeled_field(
            "auth-reg-password-input",
            "Password",
            "••••••••••••",
            &app.auth_password,
            theme,
            true,
            |s: &mut ClientApp| &mut s.auth_password,
            Some(submit_register),
        ));

    if reg_mode == RegistrationMode::InviteOnly {
        form = form.child(labeled_field(
            "auth-reg-invite-input",
            "Invite Token",
            "grid-tok_...",
            &app.auth_invite_code,
            theme,
            false,
            |s: &mut ClientApp| &mut s.auth_invite_code,
            Some(submit_register),
        ));
    }

    form.child(
        button(
            "auth-register-submit",
            "Create Account",
            theme.accent,
            theme.accent_text,
            submit_register,
        )
        .w_full(),
    )
}

fn totp_form(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("auth-totp-form")
        .w_full()
        .gap(12.0)
        .child(
            text("Enter your 6-digit 2FA code")
                .font(type_::BODY)
                .color(theme.text_muted),
        )
        .child(
            labeled_field(
                "auth-totp-input",
                "2FA Code",
                "000000",
                &app.auth_totp_code,
                theme,
                false,
                |s: &mut ClientApp| &mut s.auth_totp_code,
                Some(submit_totp),
            ),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .child(
                    button(
                        "auth-totp-back",
                        "Back",
                        theme.surface,
                        theme.text,
                        |s: &mut ClientApp| {
                            s.auth_totp_code.clear();
                            s.auth_totp_challenge = None;
                            s.auth_mode = AuthMode::Login;
                            s.dispatch(AppAction::SetError(None));
                        },
                    )
                    .w(100.0),
                )
                .child(
                    button(
                        "auth-totp-submit",
                        "Verify",
                        theme.accent,
                        theme.accent_text,
                        submit_totp,
                    )
                    .grow(1.0),
                ),
        )
}

fn submit_login(s: &mut ClientApp) {
    s.info_banner = None;
    s.emit_command(BackendCommand::Login {
        username: s.auth_username.text.clone(),
        password: s.auth_password.text.clone(),
    });
}

fn submit_register(s: &mut ClientApp) {
    s.info_banner = None;
    let invite_code = if s.auth_invite_code.text.trim().is_empty() {
        None
    } else {
        Some(s.auth_invite_code.text.trim().to_string())
    };
    s.emit_command(BackendCommand::Register {
        username: s.auth_username.text.clone(),
        display_name: s.auth_display_name.text.clone(),
        password: s.auth_password.text.clone(),
        invite_code,
    });
}

fn submit_totp(s: &mut ClientApp) {
    s.info_banner = None;
    s.emit_command(BackendCommand::VerifyTotp {
        challenge_token: s.auth_totp_challenge.clone().unwrap_or_default(),
        code: s.auth_totp_code.text.clone(),
    });
}
