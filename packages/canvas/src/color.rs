//! CSS colours for styles and shadows: parsing through `bmux_css` and the canvas
//! serialization (`#rrggbb` when opaque, `rgba(r, g, b, a)` otherwise).

use bmux_css::syntax::{Cursor, parse_component_values, preprocess};
use bmux_css::values::color::{AbsoluteColor, Color as CssColor, ColorContext};

/// A straight-alpha sRGB colour with 8-bit channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgba {
    /// Red.
    pub r: u8,
    /// Green.
    pub g: u8,
    /// Blue.
    pub b: u8,
    /// Alpha (0 transparent, 255 opaque).
    pub a: u8,
}

impl Rgba {
    /// Opaque black, the initial fill, stroke and text colour.
    pub const BLACK: Self = Self::new(0, 0, 0, 255);
    /// Transparent black, the initial shadow colour.
    pub const TRANSPARENT: Self = Self::new(0, 0, 0, 0);

    /// A colour from its channels.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parse a CSS `<color>`. `currentcolor` resolves to `current` (black for canvases
    /// outside a document); system colours use their light-scheme values.
    #[must_use]
    pub fn parse_with(text: &str, current: Self) -> Option<Self> {
        Self::parse_legacy(text, current).map(|(c, _)| c)
    }

    /// Parse like [`Rgba::parse_with`], also telling whether the colour used a legacy sRGB
    /// syntax (named, hex, `rgb()`, `hsl()`, `hwb()`); gradients with other colours
    /// interpolate in Oklab.
    #[must_use]
    pub fn parse_legacy(text: &str, current: Self) -> Option<(Self, bool)> {
        let source = preprocess(text);
        let values = parse_component_values(&source);
        let mut cursor = Cursor::new(&values);
        cursor.skip_whitespace();
        let color = CssColor::parse(&mut cursor).ok()?;
        cursor.skip_whitespace();
        if !cursor.is_exhausted() {
            return None;
        }
        let context = ColorContext {
            current_color: AbsoluteColor::from_rgba8(
                current.r,
                current.g,
                current.b,
                f64::from(current.a) / 255.0,
            ),
            dark: false,
        };
        let resolved = color.resolve(&context);
        let [r, g, b, a] = resolved.to_rgba8();
        Some((Self::new(r, g, b, a), resolved.legacy))
    }

    /// Parse a CSS `<color>` with `currentcolor` as black.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::parse_with(text, Self::BLACK)
    }

    /// The premultiplied RGBA bytes.
    #[must_use]
    pub fn premultiplied(self) -> [u8; 4] {
        bmux_raster::path::composite::premultiply([self.r, self.g, self.b, self.a])
    }

    /// The colour with its alpha scaled by `alpha` (0..=1).
    #[must_use]
    pub fn with_alpha_scaled(self, alpha: f64) -> Self {
        let a = (f64::from(self.a) * alpha.clamp(0.0, 1.0)).round();
        // Clamped to 0..=255.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Self {
            a: a.clamp(0.0, 255.0) as u8,
            ..self
        }
    }

    /// The canvas serialization of a colour (HTML "serialization of a color").
    #[must_use]
    pub fn serialize(self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!(
                "rgba({}, {}, {}, {})",
                self.r,
                self.g,
                self.b,
                serialize_alpha(self.a)
            )
        }
    }
}

/// The shortest decimal (at most three places) that maps back to the same 8-bit alpha, as
/// browsers serialize alpha.
fn serialize_alpha(alpha: u8) -> String {
    if alpha == 0 {
        return "0".into();
    }
    let value = f64::from(alpha) / 255.0;
    for places in 1..=3 {
        let scale = 10f64.powi(places);
        let rounded = (value * scale).round() / scale;
        if ((rounded * 255.0).round() - f64::from(alpha)).abs() < 0.5 {
            return trim_number(&format!("{rounded:.3}"));
        }
    }
    trim_number(&format!("{value:.3}"))
}

fn trim_number(text: &str) -> String {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_serializes_css_colours() {
        assert_eq!(Rgba::parse("#0f0"), Some(Rgba::new(0, 255, 0, 255)));
        assert_eq!(Rgba::parse(" red "), Some(Rgba::new(255, 0, 0, 255)));
        assert_eq!(
            Rgba::parse("rgba(0, 0, 255, 0.5)"),
            Some(Rgba::new(0, 0, 255, 128))
        );
        assert_eq!(Rgba::parse("hsl(120, 100%, 50%)").unwrap().g, 255);
        assert_eq!(Rgba::parse("currentColor"), Some(Rgba::BLACK));
        assert_eq!(Rgba::parse("red blue"), None);
        assert_eq!(Rgba::parse("nonsense"), None);
        assert_eq!(Rgba::new(255, 0, 0, 255).serialize(), "#ff0000");
        assert_eq!(Rgba::new(1, 2, 3, 128).serialize(), "rgba(1, 2, 3, 0.5)");
        assert_eq!(Rgba::new(1, 2, 3, 77).serialize(), "rgba(1, 2, 3, 0.3)");
        assert_eq!(Rgba::new(1, 2, 3, 0).serialize(), "rgba(1, 2, 3, 0)");
    }
}
