//! Resolve a manifest onto the existing native shell design.

use iced::{Color, Font, Theme, font::Family, widget};
use mc_shared::themes::{DEFAULT_ID, FontFamily, HexColor, ThemeManifest};

use crate::{
    fonts,
    theme::{self, Tokens},
};

#[derive(Clone, Copy, Debug)]
pub struct Resolved {
    pub tokens: Tokens,
    pub ui: Font,
    pub mono: Font,
    pub size: u8,
    pub builtin: bool,
}

impl Resolved {
    pub const DEFAULT: Self = Self {
        tokens: theme::TOKENS,
        ui: fonts::cjk_font(),
        mono: Font::MONOSPACE,
        size: 14,
        builtin: true,
    };

    pub fn new(manifest: &ThemeManifest) -> Self {
        let mut resolved = Self::DEFAULT;
        if manifest.id == DEFAULT_ID {
            return resolved;
        }
        resolved.builtin = false;
        if let Some(colors) = &manifest.tokens.colors {
            macro_rules! apply_colors {
                ($($field:ident),+ $(,)?) => { $(if let Some(value) = colors.$field { resolved.tokens.$field = color(value); })+ };
            }
            apply_colors!(
                bg_top,
                bg_bottom,
                surface,
                surface_hover,
                surface_sunken,
                divider,
                text,
                text_muted,
                text_faint,
                text_inverse,
                accent,
                accent_strong,
                accent_soft,
                accent_line,
                success,
                warning,
                danger,
                danger_soft,
                today,
                iris,
            );
        }
        if let Some(radii) = &manifest.tokens.radii {
            resolved.tokens.radii.card = radii.card.map_or(resolved.tokens.radii.card, f32::from);
            resolved.tokens.radii.control = radii
                .control
                .map_or(resolved.tokens.radii.control, f32::from);
            resolved.tokens.radii.tag = radii.tag.map_or(resolved.tokens.radii.tag, f32::from);
        }
        if let Some(fonts) = &manifest.tokens.fonts {
            resolved.ui = fonts.ui.map_or(resolved.ui, font);
            resolved.mono = fonts.mono.map_or(resolved.mono, font);
            resolved.size = fonts.base_size.unwrap_or(resolved.size);
        }
        resolved
    }

    pub fn size_for(self, baseline: f32) -> f32 {
        (baseline + f32::from(self.size) - 14.0).max(9.0)
    }
}

fn color(hex: HexColor) -> Color {
    let [r, g, b, a] = hex.channels();
    Color::from_rgba8(r, g, b, f32::from(a) / 255.0)
}

fn font(family: FontFamily) -> Font {
    match family {
        FontFamily::NotoSansCjkSc => fonts::cjk_font(),
        FontFamily::SystemSans => Font {
            family: Family::SansSerif,
            ..Font::DEFAULT
        },
        FontFamily::SystemMono => Font::MONOSPACE,
    }
}

pub fn text<'a>(content: impl widget::text::IntoFragment<'a>) -> widget::Text<'a, Theme> {
    let resolved = theme::current();
    let widget = widget::text(content);
    if resolved.builtin {
        widget
    } else {
        widget.font(resolved.ui).size(f32::from(resolved.size))
    }
}

pub fn text_input<'a, Message: Clone + 'a>(
    placeholder: &str,
    value: &str,
) -> widget::TextInput<'a, Message> {
    let resolved = theme::current();
    let input = widget::text_input(placeholder, value);
    if resolved.builtin {
        input
    } else {
        input
            .font(resolved.ui)
            .size(f32::from(resolved.size))
            .style(move |iced_theme, status| {
                let mut style = widget::text_input::default(iced_theme, status);
                style.border.radius = resolved.tokens.radii.control.into();
                style
            })
    }
}
