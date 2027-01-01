use crate::app::{AuthMode, BackendCommand, ClientApp};
use crate::ui::theme::{GridTheme, button};
use grid_client_core::state::{AppAction, Screen};
use grid_proto::models::RegistrationMode;
use rune::tok::type_;
use rune::{El, col, el, row, text};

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
        .padding(16.0)
        .radius(8.0)
        .fill(theme.surface)
        .gap(10.0)
        .child(
            text(format!("Username: {}", non_empty_or(&app.auth_username, "<username>")))
                .font(type_::BODY)
                .color(theme.text),
        )
        .child(
            text("Password: ********")
                .font(type_::BODY)
                .color(theme.text),
        )
        .child(button(
            "auth-login-submit",
            "Sign In",
            theme.accent,
            theme.text,
            |s: &mut ClientApp| {
                s.emit_command(BackendCommand::Login {
                    username: s.auth_username.clone(),
                    password: s.auth_password.clone(),
                });
            },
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
        .padding(16.0)
        .radius(8.0)
        .fill(theme.surface)
        .gap(10.0)
        .child(text(mode_hint).font(type_::BODY).color(theme.text))
        .child(
            text(format!("Username: {}", non_empty_or(&app.auth_username, "<username>")))
                .font(type_::BODY)
                .color(theme.text),
        )
        .child(
            text(format!(
                "Display Name: {}",
                non_empty_or(&app.auth_display_name, "<display_name>")
            ))
            .font(type_::BODY)
            .color(theme.text),
        );

    if reg_mode == RegistrationMode::InviteOnly {
        form = form.child(
            text(format!(
                "Invite Code: {}",
                non_empty_or(&app.auth_invite_code, "<invite_code>")
            ))
            .font(type_::BODY)
            .color(theme.text),
        );
    }

    form.child(button(
        "auth-register-submit",
        "Create Account",
        theme.accent,
        theme.text,
        |s: &mut ClientApp| {
            let invite_code = if s.auth_invite_code.trim().is_empty() {
                None
            } else {
                Some(s.auth_invite_code.trim().to_string())
            };
            s.emit_command(BackendCommand::Register {
                username: s.auth_username.clone(),
                display_name: s.auth_display_name.clone(),
                password: s.auth_password.clone(),
                invite_code,
            });
        },
    ))
}

fn totp_form(app: &ClientApp, theme: GridTheme) -> El {
    col()
        .key("auth-totp-form")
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
            text(format!(
                "6-digit TOTP or recovery code: {}",
                non_empty_or(&app.auth_totp_code, "000000")
            ))
            .font(type_::BODY)
            .color(theme.text),
        )
        .child(button(
            "auth-totp-submit",
            "Verify 2FA",
            theme.accent,
            theme.text,
            |s: &mut ClientApp| {
                s.emit_command(BackendCommand::VerifyTotp {
                    challenge_token: s.auth_totp_challenge.clone().unwrap_or_default(),
                    code: s.auth_totp_code.clone(),
                });
            },
        ))
}

fn non_empty_or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.trim().is_empty() {
        fallback
    } else {
        value
    }
}
