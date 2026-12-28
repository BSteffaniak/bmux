//! A panel's colors.

use bmux_appearance::RuntimeAppearance;
use bmux_color::{Oklch, Rgb, darken, ensure_contrast, mix};

/// The colors of a panel. It paints its whole area, so they fit each other whatever the
/// terminal's own are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Palette {
    /// The ground everything is on.
    pub bg: Rgb,
    /// A side region, one step behind the ground.
    pub shade: Rgb,
    /// Fields, details and quiet surfaces, one step before it.
    pub raised: Rgb,
    pub hover: Rgb,
    /// The row under the cursor.
    pub selected: Rgb,
    /// Tracks, rules and quiet buttons.
    pub line: Rgb,
    pub fg: Rgb,
    pub muted: Rgb,
    pub faint: Rgb,
    pub accent: Rgb,
    /// Text on an accent.
    pub on_accent: Rgb,
    pub good: Rgb,
    pub warn: Rgb,
    pub bad: Rgb,
    /// Whether the ground is dark.
    pub dark: bool,
    faded: bool,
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
    #[must_use]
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

    #[must_use]
    pub fn from_colors(fg: Rgb, bg: Rgb, accent: Rgb) -> Self {
        let dark = bg.relative_luminance() < 0.3;
        let accent = ensure_contrast(accent, bg, 3.5);
        let raised = mix(fg, bg, 0.055);
        let readable = |color: Rgb, ratio| ensure_contrast(color, raised, ratio);
        // Black cannot step back any further; there the side region steps forward a little.
        let shade = if bg.relative_luminance() < 0.002 {
            mix(fg, bg, 0.03)
        } else if dark {
            darken(bg, 0.18)
        } else {
            mix(fg, bg, 0.035)
        };
        Self {
            bg,
            shade,
            raised,
            hover: mix(fg, bg, 0.09),
            selected: mix(accent, bg, 0.2),
            line: mix(fg, bg, 0.2),
            fg: readable(fg, 7.0),
            muted: readable(mix(fg, bg, 0.66), 4.5),
            faint: readable(mix(fg, bg, 0.45), 3.0),
            accent,
            on_accent: ensure_contrast(bg, accent, 4.5),
            good: readable(Rgb::new(0x6f, 0xdc, 0x9f), 4.5),
            warn: readable(Rgb::new(0xf4, 0xbf, 0x6a), 4.5),
            bad: readable(Rgb::new(0xff, 0x82, 0x95), 4.5),
            dark,
            faded: false,
        }
    }

    /// Every color changed by `change`.
    fn map(&self, change: impl Fn(Rgb, fn(&Self) -> Rgb) -> Rgb) -> Self {
        let each = |of: fn(&Self) -> Rgb| change(of(self), of);
        Self {
            bg: each(|palette| palette.bg),
            shade: each(|palette| palette.shade),
            raised: each(|palette| palette.raised),
            hover: each(|palette| palette.hover),
            selected: each(|palette| palette.selected),
            line: each(|palette| palette.line),
            fg: each(|palette| palette.fg),
            muted: each(|palette| palette.muted),
            faint: each(|palette| palette.faint),
            accent: each(|palette| palette.accent),
            on_accent: each(|palette| palette.on_accent),
            good: each(|palette| palette.good),
            warn: each(|palette| palette.warn),
            bad: each(|palette| palette.bad),
            ..*self
        }
    }

    /// The same, stepped back behind a dialog.
    #[must_use]
    pub fn faded(&self) -> Self {
        Self {
            bg: self.bg,
            on_accent: self.bg,
            faded: true,
            ..self.map(|color, _| mix(color, self.bg, 0.4))
        }
    }

    /// The palette `part` of the way (from 0 to 1) to `other`, for a fade between themes.
    #[must_use]
    pub fn toward(&self, other: &Self, part: f64) -> Self {
        if part >= 1.0 {
            return *other;
        }
        Self {
            dark: other.dark,
            ..self.map(|color, of| mix(of(other), color, part))
        }
    }

    /// The tile of what is named `id`, always the same one, and the text on it.
    #[must_use]
    pub fn tile(&self, id: &str) -> (Rgb, Rgb) {
        // FNV-1a: the color must not change between runs.
        let hash = id.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
        let hue = f64::from((hash >> 8) % 24) * 15.0;
        let (light, text) = if self.dark { (0.74, 0.2) } else { (0.56, 0.99) };
        let tile = Oklch::new(light, 0.125, hue).to_rgb();
        let text = Oklch::new(text, 0.03, hue).to_rgb();
        if self.faded {
            (mix(tile, self.bg, 0.4), text)
        } else {
            (tile, text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_readable_in_any_theme() {
        let color = |hex| Rgb::from_hex(hex).unwrap();
        for (fg, bg, accent) in [
            ("#e4e7f2", "#13151f", "#9aa5ff"),
            ("#1f2328", "#ffffff", "#0969da"),
            ("#586e75", "#fdf6e3", "#eee8d5"),
            ("#00ff00", "#000000", "#00ff00"),
            ("#777777", "#808080", "#7f7f7f"),
        ] {
            let look = Palette::from_colors(color(fg), color(bg), color(accent));
            for (text, ratio) in [
                (look.muted, 4.4),
                (look.faint, 2.9),
                (look.good, 4.4),
                (look.warn, 4.4),
                (look.bad, 4.4),
            ] {
                let most = Rgb::WHITE
                    .contrast_ratio(look.raised)
                    .max(Rgb::BLACK.contrast_ratio(look.raised));
                let wanted = f64::min(ratio, most - 0.1);
                assert!(text.contrast_ratio(look.raised) >= wanted, "{fg} on {bg}");
            }
            assert!(look.on_accent.contrast_ratio(look.accent) >= 4.4);
            let (tile, letters) = look.tile("bmux.sidebar");
            assert!(letters.contrast_ratio(tile) >= 4.0);
        }
    }

    #[test]
    fn a_fade_starts_and_ends_at_the_palettes() {
        let from = Palette::default();
        let to = Palette::from_colors(Rgb::BLACK, Rgb::WHITE, Rgb::new(9, 105, 218));
        assert_eq!(from.toward(&to, 1.0), to);
        assert_eq!(from.toward(&to, 0.0).bg, from.bg);
        let half = from.toward(&to, 0.5).bg.relative_luminance();
        assert!(from.bg.relative_luminance() < half && half < to.bg.relative_luminance());
    }
}
