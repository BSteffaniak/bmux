//! The panel's colors, and text cut to cells.

use bmux_appearance::RuntimeAppearance;
use bmux_color::{Rgb, ensure_contrast, mix};
use bmux_plugin::{RenderColor, RenderStyle};
use bmux_presentation_scene::render_text_width_u16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub bg: Rgb,
    pub hover: Rgb,
    pub selected: Rgb,
    pub line: Rgb,
    pub fg: Rgb,
    pub muted: Rgb,
    pub accent: Rgb,
    pub good: Rgb,
    pub bad: Rgb,
}

impl Default for Palette {
    fn default() -> Self {
        Self::from_colors(
            Rgb::new(0xe4, 0xe7, 0xf2),
            Rgb::new(0x13, 0x15, 0x1f),
            Rgb::new(0x9a, 0xa5, 0xff),
        )
    }
}

impl Palette {
    /// The theme's colors; the panel's own when there is no theme.
    pub fn from_appearance(appearance: &RuntimeAppearance) -> Self {
        let none = RuntimeAppearance::default();
        if appearance.foreground == none.foreground && appearance.background == none.background {
            return Self::default();
        }
        let color = |text: &str| Rgb::from_hex(text).ok();
        let (Some(fg), Some(bg)) = (color(&appearance.foreground), color(&appearance.background))
        else {
            return Self::default();
        };
        Self::from_colors(fg, bg, color(&appearance.cursor).unwrap_or(fg))
    }

    fn from_colors(fg: Rgb, bg: Rgb, accent: Rgb) -> Self {
        let accent = ensure_contrast(accent, bg, 3.5);
        let selected = mix(accent, bg, 0.18);
        let readable = |color: Rgb| ensure_contrast(color, selected, 4.5);
        Self {
            bg,
            hover: mix(fg, bg, 0.09),
            selected,
            line: mix(fg, bg, 0.25),
            fg,
            muted: readable(mix(fg, bg, 0.66)),
            accent,
            good: readable(Rgb::new(0x6f, 0xdc, 0x9f)),
            bad: readable(Rgb::new(0xff, 0x82, 0x95)),
        }
    }
}

pub const fn paint(color: Rgb) -> RenderColor {
    RenderColor::Rgb {
        r: color.r,
        g: color.g,
        b: color.b,
    }
}

pub const fn on(fg: Rgb, bg: Rgb) -> RenderStyle {
    RenderStyle::new()
        .foreground(paint(fg))
        .background(paint(bg))
}

pub fn width(text: &str) -> u16 {
    render_text_width_u16(text)
}

/// `text` in at most `cells`, ending in an ellipsis when something is cut.
pub fn fit(text: &str, cells: u16) -> String {
    if width(text) <= cells {
        return text.to_owned();
    }
    let mut cut = String::new();
    let mut used = 1;
    for grapheme in bmux_unicode_segmentation::graphemes(text) {
        used += width(grapheme);
        if used > cells {
            break;
        }
        cut.push_str(grapheme);
    }
    cut.truncate(cut.trim_end().len());
    if cells > 0 {
        cut.push('\u{2026}');
    }
    cut
}
