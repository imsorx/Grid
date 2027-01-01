use crate::app::ClientApp;
use rune::tok::{self, type_};
use rune::{El, el, text};

/// Theme palette derived from Rune design tokens for dark and light modes.
#[derive(Clone, Copy)]
pub struct GridTheme {
    pub dark: bool,
    pub bg: rune::Color,
    pub text: rune::Color,
    pub surface: rune::Color,
    pub accent: rune::Color,
    pub danger: rune::Color,
    pub success: rune::Color,
}

impl GridTheme {
    /// Builds a [`GridTheme`] for dark or light mode using Rune's token palette.
    pub fn for_mode(dark: bool) -> Self {
        let t = tok::theme(dark);
        Self {
            dark,
            bg: t.bg,
            text: t.text,
            surface: t.control_off,
            accent: tok::accent(0, dark),
            danger: tok::accent(1, dark),
            success: tok::accent(2, dark),
        }
    }
}

/// Renders a standard clickable button with a key, label, and press handler.
pub fn button(
    key: impl Into<String>,
    label: impl Into<String>,
    fill: rune::Color,
    text_color: rune::Color,
    on_press: impl Fn(&mut ClientApp) + 'static,
) -> El {
    let label_str = label.into();
    el()
        .key(key.into())
        .role("button")
        .label(label_str.clone())
        .focusable(true)
        .padding(8.0)
        .radius(6.0)
        .fill(fill)
        .on_press(on_press)
        .child(text(label_str).font(type_::BODY).color(text_color))
}

/// Renders a compact pill badge (e.g. unread count, mention count, or role tag).
pub fn badge(
    key: impl Into<String>,
    label: impl Into<String>,
    fill: rune::Color,
    text_color: rune::Color,
) -> El {
    el()
        .key(key.into())
        .padding(4.0)
        .radius(8.0)
        .fill(fill)
        .child(text(label.into()).font(type_::BODY).color(text_color))
}
