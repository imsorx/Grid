use crate::app::ClientApp;
use rune::tok::type_;
use rune::{Color, El, Icon, TextStyle, el, icon, row, text};
use rune_kit::Kit;

/// Crisp monochrome SVG icons (24x24 viewBox) for Grid's native desktop UI.
pub mod icons {
    use rune::Icon;

    pub static GRID_LOGO: Icon = Icon {
        name: "grid-logo",
        view: 24.0,
        body: r#"<path d="M4 9h16M4 15h16M9 4v16M15 4v16" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>"#,
    };

    pub static SHIELD: Icon = Icon {
        name: "grid-shield",
        view: 24.0,
        body: r#"<path d="M12 3l7 3v5c0 4.97-3.05 9.18-7 10-3.95-.82-7-5.03-7-10V6l7-3z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round"/>"#,
    };

    pub static SEARCH: Icon = Icon {
        name: "grid-search",
        view: 24.0,
        body: r#"<circle cx="11" cy="11" r="7" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M20 20l-3.5-3.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
    };

    pub static GEAR: Icon = Icon {
        name: "grid-gear",
        view: 24.0,
        body: r#"<circle cx="12" cy="12" r="3" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06A1.65 1.65 0 0 0 4.68 15a1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06A1.65 1.65 0 0 0 9 4.68a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06A1.65 1.65 0 0 0 19.4 9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" fill="none" stroke="currentColor" stroke-width="1.6"/>"#,
    };

    pub static PAPERCLIP: Icon = Icon {
        name: "grid-paperclip",
        view: 24.0,
        body: r#"<path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static SEND: Icon = Icon {
        name: "grid-send",
        view: 24.0,
        body: r#"<path d="M22 2L11 13M22 2l-7 20-4-9-9-4 20-7z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static PIN: Icon = Icon {
        name: "grid-pin",
        view: 24.0,
        body: r#"<path d="M12 17v5M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static USERS: Icon = Icon {
        name: "grid-users",
        view: 24.0,
        body: r#"<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8zM22 21v-2a4 4 0 0 0-3-3.87M16 3.13a4 4 0 0 1 0 7.75" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static THREAD: Icon = Icon {
        name: "grid-thread",
        view: 24.0,
        body: r#"<path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static PLUS: Icon = Icon {
        name: "grid-plus",
        view: 24.0,
        body: r#"<path d="M12 5v14M5 12h14" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>"#,
    };

    pub static CLOSE: Icon = Icon {
        name: "grid-close",
        view: 24.0,
        body: r#"<path d="M18 6L6 18M6 6l12 12" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>"#,
    };

    pub static FOLDER_PLUS: Icon = Icon {
        name: "grid-folder-plus",
        view: 24.0,
        body: r#"<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round"/><path d="M12 11v6M9 14h6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
    };

    pub static LOGOUT: Icon = Icon {
        name: "grid-logout",
        view: 24.0,
        body: r#"<path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4M16 17l5-5-5-5M21 12H9" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static CHEVRON_DOWN: Icon = Icon {
        name: "grid-chevron-down",
        view: 24.0,
        body: r#"<path d="M6 9l6 6 6-6" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static CHEVRON_RIGHT: Icon = Icon {
        name: "grid-chevron-right",
        view: 24.0,
        body: r#"<path d="M9 18l6-6-6-6" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static HASH: Icon = Icon {
        name: "grid-hash",
        view: 24.0,
        body: r#"<path d="M4 9h16M4 15h16M10 3L8 21M16 3l-2 18" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
    };

    pub static LOCK: Icon = Icon {
        name: "grid-lock",
        view: 24.0,
        body: r#"<rect x="3" y="11" width="18" height="11" rx="2" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M7 11V7a5 5 0 0 1 10 0v4" fill="none" stroke="currentColor" stroke-width="1.8"/>"#,
    };

    pub static VOLUME: Icon = Icon {
        name: "grid-volume",
        view: 24.0,
        body: r#"<path d="M11 5L6 9H2v6h4l5 4V5zM15.54 8.46a5 5 0 0 1 0 7.07M19.07 4.93a10 10 0 0 1 0 14.14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static AT: Icon = Icon {
        name: "grid-at",
        view: 24.0,
        body: r#"<circle cx="12" cy="12" r="4" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M16 8v5a3 3 0 0 0 6 0v-1a10 10 0 1 0-3.92 7.94" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
    };

    pub static REPLY: Icon = Icon {
        name: "grid-reply",
        view: 24.0,
        body: r#"<path d="M9 17l-5-5 5-5M4 12h11a4 4 0 0 1 4 4v3" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static EDIT: Icon = Icon {
        name: "grid-edit",
        view: 24.0,
        body: r#"<path d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/><path d="M18.5 2.5a2.121 2.121 0 0 1 3 3L12 15l-4 1 1-4 9.5-9.5z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static TRASH: Icon = Icon {
        name: "grid-trash",
        view: 24.0,
        body: r#"<path d="M3 6h18M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static SMILE: Icon = Icon {
        name: "grid-smile",
        view: 24.0,
        body: r#"<circle cx="12" cy="12" r="10" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M8 14s1.5 2 4 2 4-2 4-2M9 9h.01M15 9h.01" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
    };
}

/// Grid Messenger matte charcoal + emerald palette.
#[derive(Clone, Copy)]
pub struct GridTheme {
    pub dark: bool,
    pub bg: Color,
    pub titlebar: Color,
    pub rail: Color,
    pub sidebar: Color,
    pub surface: Color,
    pub surface_hover: Color,
    pub border: Color,
    pub text: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub accent_dim: Color,
    pub accent_text: Color,
    pub danger: Color,
    pub warning: Color,
}

impl GridTheme {
    /// Builds a [`GridTheme`] for dark or light mode.
    pub fn for_mode(dark: bool) -> Self {
        if dark {
            let accent = Color::srgb_u8(0x18, 0xC9, 0x64);
            Self {
                dark: true,
                bg: Color::srgb_u8(0x11, 0x12, 0x14),
                titlebar: Color::srgb_u8(0x14, 0x15, 0x18),
                rail: Color::srgb_u8(0x17, 0x18, 0x1B),
                sidebar: Color::srgb_u8(0x17, 0x18, 0x1B),
                surface: Color::srgb_u8(0x1F, 0x20, 0x24),
                surface_hover: Color::srgb_u8(0x26, 0x28, 0x2D),
                border: Color::srgb_u8(0x2A, 0x2C, 0x32),
                text: Color::srgb_u8(0xF3, 0xF4, 0xF6),
                text_muted: Color::srgb_u8(0x9C, 0xA3, 0xAF),
                accent,
                accent_dim: accent.alpha(0.14),
                accent_text: Color::srgb_u8(0x07, 0x14, 0x0C),
                danger: Color::srgb_u8(0xF4, 0x3F, 0x5E),
                warning: Color::srgb_u8(0xF5, 0x9E, 0x0B),
            }
        } else {
            let accent = Color::srgb_u8(0x0E, 0x8F, 0x44);
            Self {
                dark: false,
                bg: Color::srgb_u8(0xFF, 0xFF, 0xFF),
                titlebar: Color::srgb_u8(0xF6, 0xF7, 0xF9),
                rail: Color::srgb_u8(0xF4, 0xF5, 0xF7),
                sidebar: Color::srgb_u8(0xF4, 0xF5, 0xF7),
                surface: Color::srgb_u8(0xEB, 0xED, 0xF0),
                surface_hover: Color::srgb_u8(0xE2, 0xE5, 0xEA),
                border: Color::srgb_u8(0xE2, 0xE4, 0xE9),
                text: Color::srgb_u8(0x11, 0x18, 0x27),
                text_muted: Color::srgb_u8(0x6B, 0x72, 0x80),
                accent,
                accent_dim: accent.alpha(0.12),
                accent_text: Color::srgb_u8(0xFF, 0xFF, 0xFF),
                danger: Color::srgb_u8(0xE0, 0x31, 0x31),
                warning: Color::srgb_u8(0xD9, 0x77, 0x06),
            }
        }
    }

    /// Builds a `rune_kit::Kit` aligned with Grid's matte charcoal + emerald tokens.
    pub fn kit(self) -> Kit {
        let mut k = Kit::neutral(self.dark);
        k.c.bg_base = self.bg;
        k.c.surface_base = self.rail;
        k.c.surface_raised = self.surface;
        k.c.border_weak = self.border;
        k.c.border_base = self.border;
        k.c.text_base = self.text;
        k.c.text_muted = self.text_muted;
        k.c.text_accent = self.accent;
        k.c.bg_accent = self.accent;
        k.c.submit_highlight = self.accent;
        k.c.submit_fg = self.accent_text;
        k
    }
}

/// Renders an SVG icon with consistent sizing and color.
pub fn glyph(ic: &'static Icon, size: f32, color: Color) -> El {
    icon(ic, size).color(color)
}

/// Renders the custom integrated window titlebar (with drag region + space for native caption controls).
pub fn window_titlebar(
    key: impl Into<String>,
    theme: GridTheme,
    leading: El,
    center: Option<El>,
    trailing: Option<El>,
) -> El {
    let mut bar = row()
        .w_full()
        .h(41.0)
        .pl(if cfg!(target_os = "macos") {
            84.0
        } else {
            14.0
        })
        .pr(if cfg!(target_os = "macos") {
            14.0
        } else {
            144.0
        })
        .center_y()
        .gap(12.0)
        .fill(theme.titlebar)
        .window_drag()
        .child(leading);

    if let Some(mid) = center {
        bar = bar
            .child(el().grow(1.0))
            .child(mid)
            .child(el().grow(1.0));
    } else {
        bar = bar.child(el().grow(1.0));
    }

    if let Some(right) = trailing {
        bar = bar.child(right);
    }

    rune::col()
        .key(key.into())
        .w_full()
        .child(bar)
        .child(el().w_full().h(1.0).fill(theme.border))
}

/// Renders a standard clickable button with a key, label, and press handler.
pub fn button(
    key: impl Into<String>,
    label: impl Into<String>,
    fill: Color,
    text_color: Color,
    on_press: impl Fn(&mut ClientApp) + 'static,
) -> El {
    let label_str = label.into();
    el()
        .key(key.into())
        .role("button")
        .label(label_str.clone())
        .focusable(true)
        .px(14.0)
        .py(8.0)
        .center()
        .radius(8.0)
        .fill(fill)
        .hover(fill.alpha(0.86))
        .on_press(on_press)
        .child(text(label_str).font(type_::LABEL).color(text_color))
}

/// Renders a bordered secondary button.
pub fn outline_button(
    key: impl Into<String>,
    label: impl Into<String>,
    theme: GridTheme,
    on_press: impl Fn(&mut ClientApp) + 'static,
) -> El {
    let label_str = label.into();
    el()
        .key(key.into())
        .role("button")
        .label(label_str.clone())
        .focusable(true)
        .px(12.0)
        .py(7.0)
        .center()
        .radius(8.0)
        .fill(theme.surface)
        .hover(theme.surface_hover)
        .border(1.0, theme.border)
        .on_press(on_press)
        .child(text(label_str).font(type_::LABEL).color(theme.text))
}

/// Renders a secondary outlined button whose press handler also receives `&mut rune::Tx`.
pub fn outline_button_tx(
    key: impl Into<String>,
    label: impl Into<String>,
    theme: GridTheme,
    on_press: impl Fn(&mut ClientApp, &mut rune::Tx) + 'static,
) -> El {
    let label_str = label.into();
    el()
        .key(key.into())
        .role("button")
        .label(label_str.clone())
        .focusable(true)
        .px(12.0)
        .py(7.0)
        .center()
        .radius(8.0)
        .fill(theme.surface)
        .hover(theme.surface_hover)
        .border(1.0, theme.border)
        .on_press(on_press)
        .child(text(label_str).font(type_::LABEL).color(theme.text))
}

/// Renders a circular monogram avatar.
pub fn avatar_circle(name: &str, size: f32, fill: Color, text_color: Color) -> El {
    let initial = name
        .trim()
        .chars()
        .next()
        .unwrap_or('G')
        .to_uppercase()
        .to_string();
    el()
        .size(size, size)
        .radius(size / 2.0)
        .center()
        .fill(fill)
        .child(
            text(initial)
                .font(TextStyle::new((size * 0.42).max(11.0), 600.0))
                .color(text_color),
        )
}

/// Renders a compact pill badge (e.g. unread count, LAN status, or role tag).
pub fn badge(
    key: impl Into<String>,
    label: impl Into<String>,
    fill: Color,
    text_color: Color,
) -> El {
    el()
        .key(key.into())
        .px(8.0)
        .py(3.0)
        .radius(999.0)
        .fill(fill)
        .child(text(label.into()).font(type_::LABEL).color(text_color))
}

/// Renders a small colored status dot.
pub fn status_dot(color: Color, size: f32) -> El {
    el().size(size, size).radius(size / 2.0).fill(color)
}
