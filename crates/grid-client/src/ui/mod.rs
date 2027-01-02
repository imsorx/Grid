pub mod auth;
pub mod modals;
pub mod server_picker;
pub mod shell;
pub mod theme;

use crate::app::ClientApp;
use grid_client_core::state::{AppAction, Screen};
use grid_client_core::store::profiles::ThemeMode;
use rune::tok::type_;
use rune::{Cx, El, Key, Transition, col, el, row, text};
use theme::{GridTheme, button};

/// Root Rune view function dispatching to the active screen and any open modal overlay.
pub fn view(app: &ClientApp, _cx: &mut Cx<ClientApp>) -> El {
    let dark = matches!(app.ui_prefs.theme, ThemeMode::Dark);
    let theme = GridTheme::for_mode(dark);

    let screen_el = match app.state.screen {
        Screen::ServerPicker => server_picker::view(app, theme),
        Screen::Auth => auth::view(app, theme),
        Screen::Workspace => shell::view(app, theme),
    }
    .transition(Transition::none());

    let mut root = col()
        .key("grid-root")
        .w_full()
        .h_full()
        .fill(theme.bg)
        .on_key(|s: &mut ClientApp, ev: &rune::KeyEvent, _| {
            if ev.mods.primary() && matches!(&ev.key, Key::Text(t) if t.eq_ignore_ascii_case("k"))
                && s.state.screen == Screen::Workspace
            {
                let next = if s.state.active_modal == Some(grid_client_core::state::ActiveModal::Search) {
                    None
                } else {
                    Some(grid_client_core::state::ActiveModal::Search)
                };
                s.dispatch(AppAction::SetActiveModal(next));
                return true;
            }
            if ev.key == Key::Escape {
                if s.state.active_modal.is_some() {
                    s.dispatch(AppAction::SetActiveModal(None));
                    return true;
                }
                if s.state.pending_tofu.is_some() {
                    s.dispatch(AppAction::DismissTofu);
                    return true;
                }
                if s.state.thread_drawer.is_some() || s.state.right_drawer.is_some() {
                    s.dispatch(AppAction::SetRightDrawer(None));
                    s.dispatch(AppAction::CloseThread);
                    return true;
                }
            }
            false
        })
        .child(screen_el);

    if let Some(modal) = app.state.active_modal {
        let overlay = el()
            .key("modal-overlay")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(theme.bg.alpha(0.65))
            .transition(Transition::none())
            .child(modals::view(app, theme, modal).transition(Transition::scale(0.97)));
        root = root.child(overlay);
    }

    if app.state.screen == Screen::Workspace {
        if let Some(err) = &app.state.last_error {
            let banner = row()
                .key("workspace-error-banner")
                .absolute(16.0, 52.0)
                .padding(10.0)
                .radius(6.0)
                .gap(8.0)
                .center_y()
                .fill(theme.danger)
                .child(
                    text(err.clone())
                        .font(type_::BODY)
                        .color(rune::Color::srgb_u8(255, 255, 255)),
                )
                .child(button(
                    "workspace-error-dismiss",
                    "Dismiss",
                    theme.bg,
                    theme.text,
                    |s: &mut ClientApp| s.dispatch(AppAction::SetError(None)),
                ));
            root = root.child(banner);
        }
    }

    root
}
