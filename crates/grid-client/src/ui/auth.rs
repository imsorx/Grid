use crate::app::{AuthMode, BackendCommand, ClientApp};
use crate::ui::theme::{GridTheme, avatar_circle, button, pill_button};
use grid_client_core::state::{AppAction, Screen};
use grid_proto::models::RegistrationMode;
use rune::tok::type_;
use rune::{El, col, el, row, text, text_input};

/// Renders the centered Authentication screen inspired by `login.png`.
pub fn view(app: &ClientApp, theme: GridTheme) -> El {
    let server_label = app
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
        .unwrap_or_else(|| "LAN Server".to_string());

    let mut card = col()
        .w(400.0)
        .padding(28.0)
        .gap(16.0)
        .radius(14.0)
        .fill(theme.rail)
        .border(1.0, theme.border)
        .child(
            col()
                .w_full()
                .center()
                .gap(6.0)
                .child(avatar_circle("G", 44.0, theme.accent, theme.accent_text))
                .child(text("Welcome!").font(type_::TITLE).color(theme.text))
                .child(
                    text(format!("Sign in to {server_label}"))
                        .font(type_::BODY)
                        .color(theme.text_muted),
                ),
        )
        .child(
            row()
                .w_full()
                .center()
                .gap(6.0)
                .child(button(
                    "auth-tab-login",
                    "Login",
                    if app.auth_mode == AuthMode::Login {
                        theme.surface_hover
                    } else {
                        theme.rail
                    },
                    theme.text,
                    |s: &mut ClientApp| s.auth_mode = AuthMode::Login,
                ))
                .child(button(
                    "auth-tab-register",
                    "Sign Up",
                    if app.auth_mode == AuthMode::Register {
                        theme.surface_hover
                    } else {
                        theme.rail
                    },
                    theme.text,
                    |s: &mut ClientApp| s.auth_mode = AuthMode::Register,
                ))
                .child(button(
                    "auth-tab-totp",
                    "2FA",
                    if app.auth_mode == AuthMode::Totp {
                        theme.surface_hover
                    } else {
                        theme.rail
                    },
                    theme.text,
                    |s: &mut ClientApp| s.auth_mode = AuthMode::Totp,
                )),
        );

    if let Some(info) = &app.info_banner {
        card = card.child(
            el()
                .key("auth-info")
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(8.0)
                .fill(theme.success)
                .child(text(info.clone()).font(type_::BODY).color(theme.accent_text)),
        );
    }

    if let Some(err) = &app.state.last_error {
        card = card.child(
            el()
                .key("auth-error")
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(8.0)
                .fill(theme.danger)
                .child(text(err.clone()).font(type_::BODY).color(theme.text)),
        );
    }

    let form = match app.auth_mode {
        AuthMode::Login => login_form(app, theme),
        AuthMode::Register => register_form(app, theme),
        AuthMode::Totp => totp_form(app, theme),
    };

    card = card.child(form).child(
        row().w_full().center().pt(4.0).child(button(
            "auth-back-server-picker",
            "< Change Server",
            theme.rail,
            theme.text_muted,
            |s: &mut ClientApp| s.dispatch(AppAction::Navigate(Screen::ServerPicker)),
        )),
    );

    col()
        .key("auth-screen")
        .w_full()
        .h_full()
        .center()
        .padding(24.0)
        .child(card)
}

fn pill_field(
    key: &str,
    label: &str,
    placeholder_text: &str,
    edit: &rune::TextEdit,
    theme: GridTheme,
    on_edit: impl Fn(&mut ClientApp) -> &mut rune::TextEdit + 'static,
) -> El {
    text_input(edit, type_::BODY)
        .key(key)
        .label(label)
        .placeholder(placeholder_text, theme.text_muted)
        .color(theme.text)
        .w_full()
        .px(16.0)
        .py(11.0)
        .radius(22.0)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .on_edit(on_edit)
}

fn login_form(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("auth-login-form")
        .w_full()
        .gap(12.0)
        .child(pill_field(
            "auth-username-input",
            "Username",
            "Username",
            &app.auth_username,
            theme,
            |s: &mut ClientApp| &mut s.auth_username,
        ))
        .child(
            pill_field(
                "auth-password-input",
                "Password",
                "Password",
                &app.auth_password,
                theme,
                |s: &mut ClientApp| &mut s.auth_password,
            )
            .on_submit(|s: &mut ClientApp, _| submit_login(s)),
        )
        .child(
            row().w_full().justify_end().pt(4.0).child(pill_button(
                "auth-login-submit",
                "LOGIN",
                theme.accent,
                theme.accent_text,
                submit_login,
            )),
        )
}

fn register_form(app: &ClientApp, theme: GridTheme) -> El {
    let reg_mode = app
        .state
        .workspace
        .as_ref()
        .map(|w| w.registration_mode)
        .unwrap_or(RegistrationMode::InviteOnly);

    let mode_hint = match reg_mode {
        RegistrationMode::InviteOnly => "Invite code required to join this workspace.",
        RegistrationMode::AdminApproval => "Account will await admin approval.",
        RegistrationMode::Open => "Open workspace — join immediately.",
    };

    let mut form = col()
        .key("auth-register-form")
        .w_full()
        .gap(10.0)
        .child(text(mode_hint).font(type_::LABEL).color(theme.text_muted))
        .child(pill_field(
            "auth-reg-username-input",
            "Username",
            "Username",
            &app.auth_username,
            theme,
            |s: &mut ClientApp| &mut s.auth_username,
        ))
        .child(pill_field(
            "auth-reg-display-input",
            "Display Name",
            "Display Name",
            &app.auth_display_name,
            theme,
            |s: &mut ClientApp| &mut s.auth_display_name,
        ))
        .child(
            pill_field(
                "auth-reg-password-input",
                "Password",
                "Password",
                &app.auth_password,
                theme,
                |s: &mut ClientApp| &mut s.auth_password,
            )
            .on_submit(|s: &mut ClientApp, _| submit_register(s)),
        );

    if reg_mode == RegistrationMode::InviteOnly {
        form = form.child(
            pill_field(
                "auth-reg-invite-input",
                "Invite Code",
                "Invite Code",
                &app.auth_invite_code,
                theme,
                |s: &mut ClientApp| &mut s.auth_invite_code,
            )
            .on_submit(|s: &mut ClientApp, _| submit_register(s)),
        );
    }

    form.child(
        row().w_full().justify_end().pt(4.0).child(pill_button(
            "auth-register-submit",
            "SIGN UP",
            theme.accent,
            theme.accent_text,
            submit_register,
        )),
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
            pill_field(
                "auth-totp-input",
                "2FA Code",
                "000000",
                &app.auth_totp_code,
                theme,
                |s: &mut ClientApp| &mut s.auth_totp_code,
            )
            .on_submit(|s: &mut ClientApp, _| submit_totp(s)),
        )
        .child(
            row().w_full().justify_end().pt(4.0).child(pill_button(
                "auth-totp-submit",
                "VERIFY",
                theme.accent,
                theme.accent_text,
                submit_totp,
            )),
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
