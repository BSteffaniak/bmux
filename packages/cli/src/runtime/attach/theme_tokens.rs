//! The colors of the theme tokens producers paint with, from the runtime's
//! appearance: what [`bmux_presentation_scene::RenderColor::Token`] resolves
//! to when the attach client lowers plugin surfaces.
//!
//! Raised surfaces are blends of the theme's background toward its foreground
//! or accent, so they read the same on light and dark themes. Without a theme
//! (or with colors that do not parse) the terminal's own colors are used.

use bmux_appearance::RuntimeAppearance;
use bmux_color::{Rgb, mix};
use bmux_presentation_scene::{RenderColor, ThemeColors, ThemeToken};

const fn rgb(color: Rgb) -> RenderColor {
    RenderColor::Rgb {
        r: color.r,
        g: color.g,
        b: color.b,
    }
}

/// The token colors of `appearance`.
#[must_use]
pub fn theme_colors(appearance: &RuntimeAppearance) -> ThemeColors {
    let unthemed = RuntimeAppearance::default();
    if appearance.foreground == unthemed.foreground && appearance.background == unthemed.background
    {
        return ThemeColors::default();
    }
    let (Ok(fg), Ok(bg)) = (
        appearance.foreground.parse::<Rgb>(),
        appearance.background.parse::<Rgb>(),
    ) else {
        return ThemeColors::default();
    };
    let accent = appearance.cursor.parse::<Rgb>().unwrap_or(fg);
    let parsed = |value: &str, fallback: Rgb| value.parse::<Rgb>().unwrap_or(fallback);
    ThemeColors::default()
        .with(ThemeToken::Foreground, rgb(fg))
        .with(ThemeToken::Background, rgb(bg))
        .with(ThemeToken::Accent, rgb(accent))
        .with(ThemeToken::Muted, rgb(mix(fg, bg, 0.58)))
        .with(ThemeToken::Faint, rgb(mix(fg, bg, 0.36)))
        .with(ThemeToken::Surface, rgb(mix(fg, bg, 0.10)))
        .with(ThemeToken::SurfaceHover, rgb(mix(fg, bg, 0.15)))
        .with(ThemeToken::SurfaceAccent, rgb(mix(accent, bg, 0.16)))
        .with(
            ThemeToken::Selection,
            rgb(parsed(
                &appearance.selection_background,
                mix(accent, bg, 0.3),
            )),
        )
        .with(
            ThemeToken::Border,
            rgb(parsed(&appearance.border.inactive, mix(fg, bg, 0.36))),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unthemed_runtime_keeps_the_terminal_colors() {
        assert_eq!(
            theme_colors(&RuntimeAppearance::default()),
            ThemeColors::default()
        );
    }

    #[test]
    fn a_theme_resolves_every_token_it_defines() {
        let appearance = RuntimeAppearance {
            foreground: "#e0e0e0".to_owned(),
            background: "#101010".to_owned(),
            cursor: "#ff0000".to_owned(),
            ..RuntimeAppearance::default()
        };
        let colors = theme_colors(&appearance);
        assert_eq!(
            colors.get(ThemeToken::Accent),
            RenderColor::Rgb { r: 255, g: 0, b: 0 }
        );
        assert_eq!(
            colors.get(ThemeToken::Background),
            RenderColor::Rgb {
                r: 0x10,
                g: 0x10,
                b: 0x10
            }
        );
        assert!(
            ThemeToken::ALL
                .iter()
                .all(|token| !matches!(colors.get(*token), RenderColor::Token(_)))
        );
    }
}
