pub mod auth;
pub mod modals;
pub mod server_picker;
pub mod shell;
pub mod theme;

use crate::app::ClientApp;
use grid_client_core::state::Screen;
use grid_client_core::store::profiles::ThemeMode;
use rune::{Cx, El, col, el};
use theme::GridTheme;

/// Root Rune view function dispatching to the active screen and any open modal overlay.
pub fn view(app: &ClientApp, _cx: &mut Cx<ClientApp>) -> El {
    let dark = matches!(app.ui_prefs.theme, ThemeMode::Dark);
    let theme = GridTheme::for_mode(dark);

    let screen_el = match app.state.screen {
        Screen::ServerPicker => server_picker::view(app, theme),
        Screen::Auth => auth::view(app, theme),
        Screen::Workspace => shell::view(app, theme),
    };

    let mut root = col()
        .key("grid-root")
        .w_full()
        .h_full()
        .fill(theme.bg)
        .child(screen_el);

    if let Some(modal) = app.state.active_modal {
        let overlay = el()
            .key("modal-overlay")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(theme.bg.alpha(0.65))
            .child(modals::view(app, theme, modal));
        root = root.child(overlay);
    }

    root
}
