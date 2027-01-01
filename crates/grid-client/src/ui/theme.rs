use crate::app::ClientApp;
use rune::tok::type_;
use rune::{Color, El, el, text};

/// Grid Messenger palette modeled on the v2 reference screenshots:
/// matte charcoal surfaces with a mint-emerald primary accent.
#[derive(Clone, Copy)]
pub struct GridTheme {
    pub bg: Color,
    pub rail: Color,
    pub sidebar: Color,
    pub surface: Color,
    pub surface_hover: Color,
    pub border: Color,
    pub text: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub accent_text: Color,
    pub danger: Color,
    pub success: Color,
}

impl GridTheme {
    /// Builds a [`GridTheme`] for dark or light mode.
    pub fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                bg: Color::srgb_u8(0x14, 0x15, 0x17),
                rail: Color::srgb_u8(0x1A, 0x1B, 0x1E),
                sidebar: Color::srgb_u8(0x16, 0x17, 0x1A),
                surface: Color::srgb_u8(0x22, 0x24, 0x28),
                surface_hover: Color::srgb_u8(0x2C, 0x2E, 0x33),
                border: Color::srgb_u8(0x2C, 0x2E, 0x33),
                text: Color::srgb_u8(0xF2, 0xF3, 0xF5),
                text_muted: Color::srgb_u8(0x90, 0x92, 0x96),
                accent: Color::srgb_u8(0x18, 0xC9, 0x64),
                accent_text: Color::srgb_u8(0x0B, 0x15, 0x0F),
                danger: Color::srgb_u8(0xF4, 0x3F, 0x5E),
                success: Color::srgb_u8(0x18, 0xC9, 0x64),
            }
        } else {
            Self {
                bg: Color::srgb_u8(0xFF, 0xFF, 0xFF),
                rail: Color::srgb_u8(0xF1, 0xF3, 0xF5),
                sidebar: Color::srgb_u8(0xF8, 0xF9, 0xFA),
                surface: Color::srgb_u8(0xE9, 0xEC, 0xEF),
                surface_hover: Color::srgb_u8(0xDE, 0xE2, 0xE6),
                border: Color::srgb_u8(0xDE, 0xE2, 0xE6),
                text: Color::srgb_u8(0x1A, 0x1B, 0x1E),
                text_muted: Color::srgb_u8(0x68, 0x6D, 0x76),
                accent: Color::srgb_u8(0x12, 0xB8, 0x86),
                accent_text: Color::srgb_u8(0xFF, 0xFF, 0xFF),
                danger: Color::srgb_u8(0xE0, 0x31, 0x31),
                success: Color::srgb_u8(0x12, 0xB8, 0x86),
            }
        }
    }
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
        .on_press(on_press)
        .child(text(label_str).font(type_::LABEL).color(text_color))
}

/// Renders a pill-shaped primary/secondary button (used on login/composer/server cards).
pub fn pill_button(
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
        .px(18.0)
        .py(9.0)
        .center()
        .radius(20.0)
        .fill(fill)
        .on_press(on_press)
        .child(text(label_str).font(type_::LABEL).color(text_color))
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
        .child(text(initial).font(type_::LABEL).color(text_color))
}

/// Renders a compact pill badge (e.g. unread count, mention count, or role tag).
pub fn badge(
    key: impl Into<String>,
    label: impl Into<String>,
    fill: Color,
    text_color: Color,
) -> El {
    el()
        .key(key.into())
        .px(7.0)
        .py(2.0)
        .radius(999.0)
        .fill(fill)
        .child(text(label.into()).font(type_::LABEL).color(text_color))
}
