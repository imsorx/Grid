use crate::app::ClientApp;
use rune::tok::type_;
use rune::{Color, El, el, text};

/// Refined Discord/Linear-inspired palette for dark and light modes.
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
    pub danger: Color,
    pub success: Color,
}

impl GridTheme {
    /// Builds a [`GridTheme`] for dark or light mode.
    pub fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                bg: Color::srgb_u8(0x11, 0x13, 0x18),
                rail: Color::srgb_u8(0x0B, 0x0D, 0x11),
                sidebar: Color::srgb_u8(0x16, 0x19, 0x20),
                surface: Color::srgb_u8(0x1E, 0x22, 0x2B),
                surface_hover: Color::srgb_u8(0x27, 0x2C, 0x37),
                border: Color::srgb_u8(0x2A, 0x2F, 0x3B),
                text: Color::srgb_u8(0xF2, 0xF4, 0xF8),
                text_muted: Color::srgb_u8(0x94, 0x9B, 0xA4),
                accent: Color::srgb_u8(0x58, 0x65, 0xF2),
                danger: Color::srgb_u8(0xDA, 0x37, 0x3C),
                success: Color::srgb_u8(0x23, 0xA5, 0x5A),
            }
        } else {
            Self {
                bg: Color::srgb_u8(0xFF, 0xFF, 0xFF),
                rail: Color::srgb_u8(0xE3, 0xE5, 0xE8),
                sidebar: Color::srgb_u8(0xF2, 0xF3, 0xF5),
                surface: Color::srgb_u8(0xEB, 0xED, 0xF0),
                surface_hover: Color::srgb_u8(0xDC, 0xE0, 0xE5),
                border: Color::srgb_u8(0xD4, 0xD7, 0xDD),
                text: Color::srgb_u8(0x1E, 0x20, 0x25),
                text_muted: Color::srgb_u8(0x5C, 0x64, 0x70),
                accent: Color::srgb_u8(0x4F, 0x5C, 0xEB),
                danger: Color::srgb_u8(0xC9, 0x2A, 0x30),
                success: Color::srgb_u8(0x1A, 0x8A, 0x48),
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
        .px(12.0)
        .py(7.0)
        .center()
        .radius(6.0)
        .fill(fill)
        .on_press(on_press)
        .child(text(label_str).font(type_::LABEL).color(text_color))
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
        .py(3.0)
        .radius(999.0)
        .fill(fill)
        .child(text(label.into()).font(type_::LABEL).color(text_color))
}
