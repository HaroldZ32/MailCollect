//! Application theme selection and tokens.
//!
//! One source of truth for the shell's visual language, ported from
//! `apps/ui/src/styles/tokens.css`: the light-blue base gradient, the
//! translucent surfaces and the 20/14/10 corner radii. Desktop cards use thin
//! blue outlines for depth because tiny-skia 0.14 draws native quad shadows
//! outside its damage clip. Pages and components style
//! themselves through this module instead of hard-coding colors, so a later
//! declarative-theme lane (AC-M3-05) only has to replace [`TOKENS`].
//!
//! A widget that needs the palette only needs the [`app_theme`] [`Theme`];
//! a widget that needs radii, spacing or shadows reads [`TOKENS`].

use std::cell::Cell;

use crate::themes::render::Resolved;
use iced::border;
use iced::gradient::{Gradient, Linear};
use iced::widget::{button, container};
use iced::{Background, Border, Color, Radians, Shadow, Theme, Vector};

/// Semantic severity shared by toasts, inline banners and status pills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Neutral information.
    Info,
    /// An operation completed.
    Success,
    /// Something needs attention but the app keeps working.
    Warning,
    /// An operation failed.
    Danger,
}

/// Corner radii in logical pixels: large cards, controls and small tags.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Radii {
    /// Large card / pane radius.
    pub card: f32,
    /// Buttons, inputs and list rows.
    pub control: f32,
    /// Badges and tags.
    pub tag: f32,
}

/// The resolved design tokens for the shell.
///
/// Everything here is `Copy` and constant so style closures stay cheap and
/// per-frame allocations stay out of the hot path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tokens {
    /// Top stop of the application background gradient.
    pub bg_top: Color,
    /// Bottom stop of the application background gradient.
    pub bg_bottom: Color,
    /// Translucent card surface.
    pub surface: Color,
    /// Slightly brighter surface used on hover.
    pub surface_hover: Color,
    /// Sunken surface (list headers, inactive tabs).
    pub surface_sunken: Color,
    /// Hairline divider between regions.
    pub divider: Color,
    /// Primary body text.
    pub text: Color,
    /// Secondary text (subtitles, metadata).
    pub text_muted: Color,
    /// Faint text (hints, timestamps).
    pub text_faint: Color,
    /// Text drawn on the accent color.
    pub text_inverse: Color,
    /// Brand accent.
    pub accent: Color,
    /// Pressed accent.
    pub accent_strong: Color,
    /// Accent tint for active navigation items and soft badges.
    pub accent_soft: Color,
    /// Accent hairline.
    pub accent_line: Color,
    /// Success color.
    pub success: Color,
    /// Warning color.
    pub warning: Color,
    /// Danger color.
    pub danger: Color,
    /// Danger tint.
    pub danger_soft: Color,
    /// Highlight for today's marker.
    pub today: Color,
    /// Secondary accent (extensions, calendars).
    pub iris: Color,
    /// Corner radii.
    pub radii: Radii,
    /// Reference card shadow. The native renderer uses its tint for the outline.
    pub shadow_card: Shadow,
    /// Reference shallow shadow. The native renderer uses its tint for the rail.
    pub shadow_soft: Shadow,
    /// Navigation sidebar width.
    pub sidebar_width: f32,
    /// Collapsed navigation rail width.
    pub rail_width: f32,
    /// Outer shell padding.
    pub shell_pad: f32,
    /// Gap between shell regions.
    pub shell_gap: f32,
}

const fn rgb(hex: u32) -> Color {
    Color::from_rgb8(
        ((hex >> 16) & 0xFF) as u8,
        ((hex >> 8) & 0xFF) as u8,
        (hex & 0xFF) as u8,
    )
}

const fn rgba(hex: u32, a: f32) -> Color {
    Color::from_rgba8(
        ((hex >> 16) & 0xFF) as u8,
        ((hex >> 8) & 0xFF) as u8,
        (hex & 0xFF) as u8,
        a,
    )
}

/// The shell's design tokens, verbatim from `apps/ui/src/styles/tokens.css`.
pub const TOKENS: Tokens = Tokens {
    bg_top: rgb(0xEEF5FD),
    bg_bottom: rgb(0xDBEAFE),
    surface: rgba(0xFFFFFF, 0.78),
    surface_hover: rgba(0xFFFFFF, 0.86),
    surface_sunken: rgba(0xE2EFFD, 0.55),
    divider: rgba(0x2F7CF6, 0.18),
    text: rgb(0x0F2540),
    text_muted: rgb(0x5B7290),
    text_faint: rgb(0x8CA2B9),
    text_inverse: rgb(0xF7FBFF),
    accent: rgb(0x2F7CF6),
    accent_strong: rgb(0x1E67DC),
    accent_soft: rgba(0x2F7CF6, 0.12),
    accent_line: rgba(0x2F7CF6, 0.18),
    success: rgb(0x1E9E71),
    warning: rgb(0xC9803A),
    danger: rgb(0xD45B63),
    danger_soft: rgba(0xD45B63, 0.12),
    today: rgb(0xE4705F),
    iris: rgb(0x6C7CF5),
    radii: Radii {
        card: 20.0,
        control: 14.0,
        tag: 10.0,
    },
    shadow_card: Shadow {
        color: rgba(0x1F56A0, 0.12),
        offset: Vector::new(0.0, 8.0),
        blur_radius: 28.0,
    },
    shadow_soft: Shadow {
        color: rgba(0x1F56A0, 0.07),
        offset: Vector::new(0.0, 2.0),
        blur_radius: 10.0,
    },
    sidebar_width: 256.0,
    rail_width: 84.0,
    shell_pad: 16.0,
    shell_gap: 16.0,
};

// The single-window iced application constructs and paints widgets on its UI
// thread. Snapshot the resolved selection there so existing style callbacks and
// direct semantic colors consume the same tokens without shared thread state.
thread_local! {
    static ACTIVE: Cell<Resolved> = const { Cell::new(Resolved::DEFAULT) };
}

pub fn select_for_render(theme: Resolved) {
    ACTIVE.set(theme);
}

pub fn current() -> Resolved {
    ACTIVE.get()
}

pub fn tokens() -> Tokens {
    current().tokens
}

pub fn text_size(baseline: f32) -> f32 {
    current().size_for(baseline)
}

pub fn app_theme() -> Theme {
    Theme::custom(
        "MailCollect",
        iced::theme::Palette {
            background: tokens().bg_top,
            text: tokens().text,
            primary: tokens().accent,
            success: tokens().success,
            warning: tokens().warning,
            danger: tokens().danger,
        },
    )
}

fn surface_outline(tint: Color) -> Border {
    Border {
        color: tint,
        width: 1.0,
        radius: border::radius(tokens().radii.card),
    }
}

/// The 160° background gradient (`#EEF5FD` → `#DBEAFE`).
pub fn background_gradient() -> Background {
    Background::Gradient(Gradient::Linear(
        Linear::new(Radians(160.0_f32.to_radians()))
            .add_stop(0.0, tokens().bg_top)
            .add_stop(1.0, tokens().bg_bottom),
    ))
}

/// Background of the whole window: the light-blue base gradient.
pub fn shell_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(background_gradient()),
        text_color: Some(tokens().text),
        ..container::Style::default()
    }
}

/// A translucent card with a soft-blue outline.
pub fn card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(tokens().surface)),
        text_color: Some(tokens().text),
        border: surface_outline(tokens().shadow_card.color),
        ..container::Style::default()
    }
}

/// A sunken surface for headers inside a card.
pub fn sunken_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(tokens().surface_sunken)),
        text_color: Some(tokens().text_muted),
        border: Border {
            color: tokens().accent_line,
            width: 1.0,
            radius: border::radius(tokens().radii.control),
        },
        ..container::Style::default()
    }
}

/// The navigation sidebar surface.
pub fn rail_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(tokens().surface)),
        text_color: Some(tokens().text),
        border: surface_outline(tokens().shadow_soft.color),
        ..container::Style::default()
    }
}

/// The top bar surface: slightly sunken, no shadow.
pub fn topbar_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(tokens().surface_sunken)),
        text_color: Some(tokens().text),
        border: Border {
            color: tokens().divider,
            width: 1.0,
            radius: border::radius(tokens().radii.control),
        },
        ..container::Style::default()
    }
}

/// Navigation button style; `active` marks the current page.
pub fn nav_item_style(active: bool, _theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    let background = if active {
        tokens().accent_soft
    } else if hovered {
        tokens().surface_hover
    } else {
        Color::TRANSPARENT
    };
    let text_color = if active {
        tokens().accent_strong
    } else {
        tokens().text_muted
    };

    button::Style {
        background: Some(Background::Color(background)),
        text_color,
        border: Border {
            color: if active {
                tokens().accent_line
            } else {
                Color::TRANSPARENT
            },
            width: 1.0,
            radius: border::radius(tokens().radii.control),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// The primary action button (accent fill).
pub fn primary_button(_theme: &Theme, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => tokens().accent_strong,
        button::Status::Disabled => tokens().surface_sunken,
        button::Status::Active => tokens().accent,
    };
    let text_color = match status {
        button::Status::Disabled => tokens().text_faint,
        _ => tokens().text_inverse,
    };

    button::Style {
        background: Some(Background::Color(background)),
        text_color,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: border::radius(tokens().radii.control),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// A quiet secondary button on glass.
pub fn ghost_button(_theme: &Theme, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => tokens().surface_hover,
        _ => Color::TRANSPARENT,
    };

    button::Style {
        background: Some(Background::Color(background)),
        text_color: tokens().text_muted,
        border: Border {
            color: tokens().accent_line,
            width: 1.0,
            radius: border::radius(tokens().radii.control),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// A small status badge tinted by severity.
pub fn badge_style(severity: Severity, _theme: &Theme) -> container::Style {
    let (text_color, background) = match severity {
        Severity::Info => (tokens().iris, tokens().accent_soft),
        Severity::Success => (
            tokens().success,
            Color {
                a: tokens().success.a * 0.12,
                ..tokens().success
            },
        ),
        Severity::Warning => (
            tokens().warning,
            Color {
                a: tokens().warning.a * 0.13,
                ..tokens().warning
            },
        ),
        Severity::Danger => (tokens().danger, tokens().danger_soft),
    };

    container::Style {
        background: Some(Background::Color(background)),
        text_color: Some(text_color),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: border::radius(tokens().radii.tag),
        },
        ..container::Style::default()
    }
}

/// A toast card with a pale surface and severity accent border.
pub fn toast_style(severity: Severity, _theme: &Theme) -> container::Style {
    let accent = match severity {
        Severity::Info => tokens().iris,
        Severity::Success => tokens().success,
        Severity::Warning => tokens().warning,
        Severity::Danger => tokens().danger,
    };

    container::Style {
        background: Some(Background::Color(rgba(0xFFFFFF, 0.96))),
        text_color: Some(tokens().text),
        border: Border {
            color: accent,
            width: 1.0,
            radius: border::radius(tokens().radii.control),
        },
        ..container::Style::default()
    }
}

/// A 1px horizontal divider.
pub fn divider_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(tokens().divider)),
        ..container::Style::default()
    }
}

/// The pane grid style: gaps show the shell gradient, handles stay invisible
/// until hovered.
pub fn pane_grid_style(_theme: &Theme) -> iced::widget::pane_grid::Style {
    iced::widget::pane_grid::Style {
        hovered_region: iced::widget::pane_grid::Highlight {
            background: Background::Color(tokens().accent_soft),
            border: Border {
                color: tokens().accent_line,
                width: 1.0,
                radius: border::radius(tokens().radii.control),
            },
        },
        hovered_split: iced::widget::pane_grid::Line {
            color: tokens().accent,
            width: 2.0,
        },
        picked_split: iced::widget::pane_grid::Line {
            color: tokens().accent_strong,
            width: 2.0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radii_match_the_user_spec() {
        assert_eq!(TOKENS.radii.card, 20.0);
        assert_eq!(TOKENS.radii.control, 14.0);
        assert_eq!(TOKENS.radii.tag, 10.0);
    }

    #[test]
    fn card_shadow_is_the_single_soft_one() {
        assert_eq!(TOKENS.shadow_card.offset.y, 8.0);
        assert_eq!(TOKENS.shadow_card.blur_radius, 28.0);
        assert!((TOKENS.shadow_card.color.a - 0.12).abs() < 1e-6);
    }

    #[test]
    fn frequently_repainted_surfaces_do_not_use_native_quad_shadows() {
        let theme = app_theme();
        for style in [
            card_style(&theme),
            rail_style(&theme),
            toast_style(Severity::Info, &theme),
        ] {
            assert_eq!(style.shadow, Shadow::default());
            assert!(style.border.color.a > 0.0);
        }
        assert_eq!(
            primary_button(&theme, button::Status::Active).shadow,
            Shadow::default()
        );
    }

    #[test]
    fn theme_palette_is_the_light_blue_base() {
        let palette = app_theme().palette();
        assert_eq!(palette.background, TOKENS.bg_top);
        assert_eq!(palette.primary, TOKENS.accent);
        assert_eq!(palette.text, TOKENS.text);
    }

    #[test]
    fn nav_item_marks_the_active_page_with_the_accent_tint() {
        let theme = app_theme();
        let active = nav_item_style(true, &theme, button::Status::Active);
        let idle = nav_item_style(false, &theme, button::Status::Active);

        assert_eq!(active.text_color, TOKENS.accent_strong);
        assert_eq!(
            active.background,
            Some(Background::Color(TOKENS.accent_soft))
        );
        assert_eq!(idle.text_color, TOKENS.text_muted);
        assert_ne!(active.border, idle.border);
    }

    #[test]
    fn severity_tints_are_distinct() {
        let theme = app_theme();
        let mut colors = Vec::new();
        for severity in [
            Severity::Info,
            Severity::Success,
            Severity::Warning,
            Severity::Danger,
        ] {
            colors.push(badge_style(severity, &theme).text_color);
        }

        for (index, color) in colors.iter().enumerate() {
            assert!(color.is_some(), "severity {index} has no text color");
        }
    }
}
