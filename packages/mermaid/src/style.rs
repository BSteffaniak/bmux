//! Inline styles from `style`, `classDef`, and `linkStyle` statements.

use std::collections::BTreeMap;

/// An sRGB colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rgb {
    /// Red.
    pub r: u8,
    /// Green.
    pub g: u8,
    /// Blue.
    pub b: u8,
}

impl Rgb {
    /// Create a colour.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// `#rrggbb`.
    #[must_use]
    pub fn hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Parse `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(r,g,b)`, `rgba(...)`, `hsl(h,s%,l%)` or a
    /// CSS named colour.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_lowercase();
        if let Some(hex) = text.strip_prefix('#') {
            let digits: Vec<u8> = hex
                .chars()
                .map(|c| c.to_digit(16).and_then(|d| u8::try_from(d).ok()))
                .collect::<Option<_>>()?;
            return match digits.len() {
                3 | 4 => Some(Self::new(digits[0] * 17, digits[1] * 17, digits[2] * 17)),
                6 | 8 => Some(Self::new(
                    digits[0] * 16 + digits[1],
                    digits[2] * 16 + digits[3],
                    digits[4] * 16 + digits[5],
                )),
                _ => None,
            };
        }
        if let Some(args) = text
            .strip_prefix("rgba(")
            .or_else(|| text.strip_prefix("rgb("))
            .and_then(|rest| rest.strip_suffix(')'))
        {
            let parts: Vec<u8> = args
                .split([',', ' ', '/'])
                .filter(|part| !part.trim().is_empty())
                .take(3)
                .map(|part| part.trim().parse::<f64>().ok().map(clamp_u8))
                .collect::<Option<_>>()?;
            return (parts.len() == 3).then(|| Self::new(parts[0], parts[1], parts[2]));
        }
        if let Some(args) = text
            .strip_prefix("hsla(")
            .or_else(|| text.strip_prefix("hsl("))
            .and_then(|rest| rest.strip_suffix(')'))
        {
            let parts: Vec<f64> = args
                .split([',', ' ', '/'])
                .filter(|part| !part.trim().is_empty())
                .take(3)
                .map(|part| {
                    part.trim()
                        .trim_end_matches(['%', 'g', 'd', 'e'])
                        .parse()
                        .ok()
                })
                .collect::<Option<_>>()?;
            if parts.len() == 3 {
                return Some(hsl(parts[0], parts[1] / 100.0, parts[2] / 100.0));
            }
            return None;
        }
        named_color(&text)
    }

    /// Relative luminance in 0..=1 (approximate, for contrast decisions).
    #[must_use]
    pub fn luminance(self) -> f64 {
        0.0722f64.mul_add(
            f64::from(self.b),
            0.7152f64.mul_add(f64::from(self.g), 0.2126 * f64::from(self.r)),
        ) / 255.0
    }

    /// Mix toward `other` by `amount` (0 = self, 1 = other).
    #[must_use]
    pub fn mix(self, other: Self, amount: f64) -> Self {
        let lerp =
            |a: u8, b: u8| clamp_u8((f64::from(b) - f64::from(a)).mul_add(amount, f64::from(a)));
        Self::new(
            lerp(self.r, other.r),
            lerp(self.g, other.g),
            lerp(self.b, other.b),
        )
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to 0..=255 first.
const fn clamp_u8(value: f64) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

/// Convert HSL (hue in degrees, saturation / lightness in 0..=1) to RGB.
#[must_use]
#[allow(clippy::many_single_char_names)] // The standard HSL formulation.
pub fn hsl(hue: f64, saturation: f64, lightness: f64) -> Rgb {
    let hue = hue.rem_euclid(360.0) / 60.0;
    let s = saturation.clamp(0.0, 1.0);
    let l = lightness.clamp(0.0, 1.0);
    let chroma = (1.0 - (2.0f64.mul_add(l, -1.0)).abs()) * s;
    let x = chroma * (1.0 - ((hue % 2.0) - 1.0).abs());
    let (r, g, b) = match hue {
        h if h < 1.0 => (chroma, x, 0.0),
        h if h < 2.0 => (x, chroma, 0.0),
        h if h < 3.0 => (0.0, chroma, x),
        h if h < 4.0 => (0.0, x, chroma),
        h if h < 5.0 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = l - chroma / 2.0;
    Rgb::new(
        clamp_u8((r + m) * 255.0),
        clamp_u8((g + m) * 255.0),
        clamp_u8((b + m) * 255.0),
    )
}

fn named_color(name: &str) -> Option<Rgb> {
    let (r, g, b) = match name {
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        "red" => (255, 0, 0),
        "green" => (0, 128, 0),
        "lime" => (0, 255, 0),
        "blue" => (0, 0, 255),
        "yellow" => (255, 255, 0),
        "cyan" | "aqua" => (0, 255, 255),
        "magenta" | "fuchsia" => (255, 0, 255),
        "gray" | "grey" => (128, 128, 128),
        "lightgray" | "lightgrey" => (211, 211, 211),
        "darkgray" | "darkgrey" => (169, 169, 169),
        "silver" => (192, 192, 192),
        "maroon" => (128, 0, 0),
        "olive" => (128, 128, 0),
        "navy" => (0, 0, 128),
        "purple" => (128, 0, 128),
        "teal" => (0, 128, 128),
        "orange" => (255, 165, 0),
        "pink" => (255, 192, 203),
        "brown" => (165, 42, 42),
        "gold" => (255, 215, 0),
        "violet" => (238, 130, 238),
        "indigo" => (75, 0, 130),
        "coral" => (255, 127, 80),
        "salmon" => (250, 128, 114),
        "khaki" => (240, 230, 140),
        "lightblue" => (173, 216, 230),
        "lightgreen" => (144, 238, 144),
        "darkgreen" => (0, 100, 0),
        "darkblue" => (0, 0, 139),
        "darkred" => (139, 0, 0),
        "lavender" => (230, 230, 250),
        "beige" => (245, 245, 220),
        "tan" => (210, 180, 140),
        "crimson" => (220, 20, 60),
        "tomato" => (255, 99, 71),
        "skyblue" => (135, 206, 235),
        "steelblue" => (70, 130, 180),
        "orchid" => (218, 112, 214),
        "plum" => (221, 160, 221),
        "turquoise" => (64, 224, 208),
        "chocolate" => (210, 105, 30),
        "ivory" => (255, 255, 240),
        "whitesmoke" => (245, 245, 245),
        "gainsboro" => (220, 220, 220),
        "lightyellow" => (255, 255, 224),
        "lightpink" => (255, 182, 193),
        "lightcoral" => (240, 128, 128),
        "aliceblue" => (240, 248, 255),
        "honeydew" => (240, 255, 240),
        "mintcream" => (245, 255, 250),
        _ => return None,
    };
    Some(Rgb::new(r, g, b))
}

/// A set of style properties (CSS-like, as Mermaid writes them).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Style {
    /// Properties by name (`fill`, `stroke`, `stroke-width`, `color`, ...), values sanitized.
    pub props: BTreeMap<String, String>,
}

impl Style {
    /// Parse `fill:#f9f,stroke:#333,stroke-width:4px` (commas or semicolons separate).
    /// Escaped commas (`\,`) are kept inside values.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut style = Self::default();
        let mut parts = Vec::new();
        let mut current = String::new();
        let mut depth = 0usize;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' if chars.peek() == Some(&',') => {
                    current.push(',');
                    chars.next();
                }
                '(' => {
                    depth += 1;
                    current.push(ch);
                }
                ')' => {
                    depth = depth.saturating_sub(1);
                    current.push(ch);
                }
                ',' | ';' if depth == 0 => parts.push(std::mem::take(&mut current)),
                _ => current.push(ch),
            }
        }
        parts.push(current);
        for part in parts {
            if let Some((key, value)) = part.split_once(':') {
                let key = key.trim().to_ascii_lowercase();
                let value = value.trim();
                if let Some(value) = sanitize_css_value(value)
                    && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                    && !key.is_empty()
                {
                    style.props.insert(key, value);
                }
            }
        }
        style
    }

    /// Overlay `other` onto `self`.
    pub fn extend(&mut self, other: &Self) {
        for (key, value) in &other.props {
            self.props.insert(key.clone(), value.clone());
        }
    }

    /// A property value.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.props.get(key).map(String::as_str)
    }

    /// `fill` as a colour.
    #[must_use]
    pub fn fill(&self) -> Option<Rgb> {
        self.get("fill").and_then(Rgb::parse)
    }

    /// `stroke` as a colour.
    #[must_use]
    pub fn stroke(&self) -> Option<Rgb> {
        self.get("stroke").and_then(Rgb::parse)
    }

    /// `color` as a colour.
    #[must_use]
    pub fn color(&self) -> Option<Rgb> {
        self.get("color").and_then(Rgb::parse)
    }

    /// Whether the style has no properties.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.props.is_empty()
    }

    /// Render as an inline CSS declaration list.
    #[must_use]
    pub fn to_css(&self) -> String {
        self.props
            .iter()
            .map(|(key, value)| format!("{key}:{value}"))
            .collect::<Vec<_>>()
            .join(";")
    }
}

/// Reject CSS values that could escape an attribute or load resources.
fn sanitize_css_value(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if value.is_empty()
        || value.len() > 200
        || value.contains(['<', '>', '"', '\'', '{', '}', ';', '\\', '`'])
        || lower.contains("url(")
        || lower.contains("expression")
        || lower.contains("javascript")
        || lower.contains("@import")
        || value.chars().any(char::is_control)
    {
        return None;
    }
    Some(value.trim_end_matches("!important").trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_styles_and_colors() {
        let style = Style::parse("fill:#f9f,stroke:#333,stroke-width:4px,color:rgb(1\\,2\\,3)");
        assert_eq!(style.fill(), Some(Rgb::new(255, 153, 255)));
        assert_eq!(style.get("stroke-width"), Some("4px"));
        assert_eq!(style.color(), Some(Rgb::new(1, 2, 3)));
        let hostile = Style::parse("fill:url(javascript:x),stroke:red\"><script>");
        assert!(hostile.is_empty());
        assert_eq!(Rgb::parse("hsl(0, 100%, 50%)"), Some(Rgb::new(255, 0, 0)));
    }
}
