use crate::app::{AuthMode, BackendCommand, ClientApp};
use crate::ui::theme::{GridTheme, button};
use grid_client_core::state::{AppAction, Screen};
use grid_proto::models::RegistrationMode;
use rune::tok::type_;
use rune::{El, col, el, row, text, text_input};

/// Renders the Authentication screen supporting Login, Invite/Approval/Open registration,
/// and TOTP 2FA verification.
pub fn view(app: &ClientApp, theme: GridTheme) -> El {
    let server_label = app
        .state
        .profiles
        .iter()
        .find(|p| Some(p.id) == app.state.active_profile_id)
        .map(|p| format!("{} ({})", p.name, p.base_url))
        .unwrap_or_else(|| "Selected Server".to_string());

    let mut root = col()
        .key("auth-screen")
        .w_full()
        .h_full()
        .center()
        .padding(24.0)
        .gap(16.0)
        .child(
            text(format!("Sign In — {server_label}"))
                .font(type_::TITLE)
                .color(theme.text),
        )
        .child(
            row()
                .gap(8.0)
                .child(button(
                    "auth-tab-login",
                    "Login",
                    if app.auth_mode == AuthMode::Login {
                        theme.accent
                    } else {
                        theme.surface
                    },
                    theme.text,
                    |s: &mut ClientApp| s.auth_mode = AuthMode::Login,
                ))
                .child(button(
                    "auth-tab-register",
                    "Register",
                    if app.auth_mode == AuthMode::Register {
                        theme.accent
                    } else {
                        theme.surface
                    },
                    theme.text,
                    |s: &mut ClientApp| s.auth_mode = AuthMode::Register,
                ))
                .child(button(
                    "auth-tab-totp",
                    "2FA Code",
                    if app.auth_mode == AuthMode::Totp {
                        theme.accent
                    } else {
                        theme.surface
                    },
                    theme.text,
                    |s: &mut ClientApp| s.auth_mode = AuthMode::Totp,
                ))
                .child(button(
                    "auth-back-server-picker",
                    "Change Server",
                    theme.surface,
                    theme.text,
                    |s: &mut ClientApp| s.dispatch(AppAction::Navigate(Screen::ServerPicker)),
                )),
        );

    if let Some(info) = &app.info_banner {
        root = root.child(
            el()
                .key("auth-info")
                .padding(10.0)
                .radius(6.0)
                .fill(theme.success)
                .child(text(info.clone()).font(type_::BODY).color(theme.text)),
        );
    }

    if let Some(err) = &app.state.last_error {
        root = root.child(
            el()
                .key("auth-error")
                .padding(10.0)
                .radius(6.0)
                .fill(theme.danger)
                .child(text(err.clone()).font(type_::BODY).color(theme.text)),
        );
    }

    let form = match app.auth_mode {
        AuthMode::Login => login_form(app, theme),
        AuthMode::Register => register_form(app, theme),
        AuthMode::Totp => totp_form(app, theme),
    };

    root.child(form)
}

fn login_form(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("auth-login-form")
        .size(360.0, 220.0)
        .padding(16.0)
        .radius(8.0)
        .fill(theme.surface)
        .gap(10.0)
        .child(text("Username").font(type_::BODY).color(theme.text))
        .child(
            text_input(&app.auth_username, type_::BODY)
                .key("auth-username-input")
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .on_edit(|s: &mut ClientApp| &mut s.auth_username),
        )
        .child(text("Password").font(type_::BODY).color(theme.text))
        .child(
            text_input(&app.auth_password, type_::BODY)
                .key("auth-password-input")
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .on_edit(|s: &mut ClientApp| &mut s.auth_password)
                .on_submit(|s: &mut ClientApp, _| submit_login(s)),
        )
        .child(button(
            "auth-login-submit",
            "Sign In",
            theme.accent,
            theme.text,
            submit_login,
        ))
}

fn register_form(app: &ClientApp, theme: GridTheme) -> El {
    let reg_mode = app
        .state
        .workspace
        .as_ref()
        .map(|w| w.registration_mode)
        .unwrap_or(RegistrationMode::InviteOnly);

    let mode_hint = match reg_mode {
        RegistrationMode::InviteOnly => "Invite-only workspace: an invite code is required.",
        RegistrationMode::AdminApproval => {
            "Admin approval required: your account will wait for approval."
        }
        RegistrationMode::Open => "Open registration: create an account to join immediately.",
    };

    let mut form = col()
        .key("auth-register-form")
        .size(380.0, 320.0)
        .padding(16.0)
        .radius(8.0)
        .fill(theme.surface)
        .gap(8.0)
        .child(text(mode_hint).font(type_::BODY).color(theme.text))
        .child(text("Username").font(type_::BODY).color(theme.text))
        .child(
            text_input(&app.auth_username, type_::BODY)
                .key("auth-reg-username-input")
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .on_edit(|s: &mut ClientApp| &mut s.auth_username),
        )
        .child(text("Display Name").font(type_::BODY).color(theme.text))
        .child(
            text_input(&app.auth_display_name, type_::BODY)
                .key("auth-reg-display-input")
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .on_edit(|s: &mut ClientApp| &mut s.auth_display_name),
        )
        .child(text("Password").font(type_::BODY).color(theme.text))
        .child(
            text_input(&app.auth_password, type_::BODY)
                .key("auth-reg-password-input")
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .on_edit(|s: &mut ClientApp| &mut s.auth_password),
        );

    if reg_mode == RegistrationMode::InviteOnly {
        form = form
            .child(text("Invite Code").font(type_::BODY).color(theme.text))
            .child(
                text_input(&app.auth_invite_code, type_::BODY)
                    .key("auth-reg-invite-input")
                    .padding(8.0)
                    .radius(6.0)
                    .fill(theme.bg)
                    .on_edit(|s: &mut ClientApp| &mut s.auth_invite_code)
                    .on_submit(|s: &mut ClientApp, _| submit_register(s)),
            );
    }

    form.child(button(
        "auth-register-submit",
        "Create Account",
        theme.accent,
        theme.text,
        submit_register,
    ))
}

fn totp_form(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("auth-totp-form")
        .size(360.0, 180.0)
        .padding(16.0)
        .radius(8.0)
        .fill(theme.surface)
        .gap(10.0)
        .child(
            text("Two-Factor Authentication Required")
                .font(type_::TITLE)
                .color(theme.text),
        )
        .child(
            text_input(&app.auth_totp_code, type_::BODY)
                .key("auth-totp-input")
                .padding(8.0)
                .radius(6.0)
                .fill(theme.bg)
                .on_edit(|s: &mut ClientApp| &mut s.auth_totp_code)
                .on_submit(|s: &mut ClientApp, _| submit_totp(s)),
        )
        .child(button(
            "auth-totp-submit",
            "Verify 2FA",
            theme.accent,
            theme.text,
            submit_totp,
        ))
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
