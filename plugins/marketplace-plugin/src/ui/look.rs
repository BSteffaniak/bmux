//! How the screen looks: its colors, and text cut and wrapped to cells.

use bmux_appearance::RuntimeAppearance;
use bmux_color::{Oklch, Rgb, ensure_contrast, mix};
use bmux_plugin::{RenderColor, RenderStyle};
use bmux_presentation_scene::render_text_width_u16;

/// The screen's colors. It paints its whole area, so they fit each other
/// whatever the terminal's own are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub bg: Rgb,
    /// Fields, the details and quiet buttons.
    pub raised: Rgb,
    pub hover: Rgb,
    /// The row under the cursor.
    pub selected: Rgb,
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
    dark: bool,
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
    /// The theme's colors; the screen's own when there is no theme.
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

    pub fn from_colors(fg: Rgb, bg: Rgb, accent: Rgb) -> Self {
        let dark = bg.relative_luminance() < 0.3;
        let accent = ensure_contrast(accent, bg, 3.5);
        let raised = mix(fg, bg, 0.055);
        let readable = |color: Rgb, ratio| ensure_contrast(color, raised, ratio);
        Self {
            bg,
            raised,
            hover: mix(fg, bg, 0.09),
            selected: mix(accent, bg, 0.2),
            line: mix(fg, bg, 0.2),
            fg,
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

    /// The same, stepped back behind a dialog.
    pub fn faded(&self) -> Self {
        let fade = |color| mix(color, self.bg, 0.4);
        Self {
            bg: self.bg,
            raised: fade(self.raised),
            hover: fade(self.hover),
            selected: fade(self.selected),
            line: fade(self.line),
            fg: fade(self.fg),
            muted: fade(self.muted),
            faint: fade(self.faint),
            accent: fade(self.accent),
            on_accent: self.bg,
            good: fade(self.good),
            warn: fade(self.warn),
            bad: fade(self.bad),
            dark: self.dark,
            faded: true,
        }
    }

    /// The tile of what is named `id`, always the same one, and the text on it.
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

/// `text` in lines of at most `cells`, broken between words where possible.
pub fn wrap(text: &str, cells: u16) -> Vec<String> {
    let cells = cells.max(1);
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            if !line.is_empty() && width(&line) + 1 + width(word) > cells {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            for grapheme in bmux_unicode_segmentation::graphemes(word) {
                if width(&line) + width(grapheme) > cells {
                    lines.push(std::mem::take(&mut line));
                }
                line.push_str(grapheme);
            }
        }
        lines.push(line);
    }
    lines
}

/// The one or two letters on a plugin's tile.
pub fn monogram(name: &str) -> String {
    let mut words = name
        .split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty());
    let first = words.next().unwrap_or("?");
    let mut letters = first.chars();
    let start = letters.next().unwrap_or('?');
    let second = words
        .next()
        .and_then(|word| word.chars().next())
        .or_else(|| letters.next());
    let letters = std::iter::once(start)
        .chain(second)
        .flat_map(char::to_uppercase)
        .collect::<String>();
    // A wide letter fills a tile alone.
    let mut shown = String::new();
    for letter in bmux_unicode_segmentation::graphemes(&letters) {
        if width(&shown) + width(letter) <= 2 {
            shown.push_str(letter);
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_cut_and_wrapped_by_cells() {
        assert_eq!(fit("Sidebar", 7), "Sidebar");
        assert_eq!(fit("Sidebar", 5), "Side\u{2026}");
        assert_eq!(fit("\u{4f60}\u{597d}\u{5417}", 4), "\u{4f60}\u{2026}");
        assert_eq!(fit("Sidebar", 0), "");
        assert_eq!(wrap("a few words here", 7), ["a few", "words", "here"]);
        assert_eq!(wrap("https://example", 6), ["https:", "//exam", "ple"]);
    }

    #[test]
    fn tiles_carry_two_letters() {
        for (name, letters) in [
            ("Sidebar", "SI"),
            ("Command Palette", "CP"),
            ("x", "X"),
            ("", "?"),
            ("\u{4f60}\u{597d}", "\u{4f60}"),
        ] {
            assert_eq!(monogram(name), letters);
        }
    }

    #[test]
    fn text_is_readable_in_any_theme() {
        let color = |hex| Rgb::from_hex(hex).unwrap();
        for (fg, bg, accent) in [
            ("#e4e7f2", "#13151f", "#9aa5ff"),
            ("#1f2328", "#ffffff", "#0969da"),
            ("#586e75", "#fdf6e3", "#eee8d5"),
            ("#00ff00", "#000000", "#00ff00"),
        ] {
            let look = Palette::from_colors(color(fg), color(bg), color(accent));
            for (text, ratio) in [
                (look.muted, 4.4),
                (look.faint, 2.9),
                (look.good, 4.4),
                (look.warn, 4.4),
                (look.bad, 4.4),
            ] {
                assert!(text.contrast_ratio(look.raised) >= ratio, "{fg} on {bg}");
            }
            assert!(look.on_accent.contrast_ratio(look.accent) >= 4.4);
            let (tile, letters) = look.tile("bmux.sidebar");
            assert!(letters.contrast_ratio(tile) >= 4.0);
        }
    }
}
