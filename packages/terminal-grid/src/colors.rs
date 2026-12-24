//! Colors a program sets for its terminal: the default foreground and background (`OSC 10`,
//! `OSC 11`) and palette entries (`OSC 4`), reset by `OSC 110`, `OSC 111` and `OSC 104`.
//!
//! Cells keep naming what they are drawn in (the default color, a palette index); a frontend
//! resolves them with [`ProgramColors::resolve`] as it paints, so changing a color recolors
//! what is already on the screen, as in other terminals. The cursor's color (`OSC 12`) is part
//! of [`crate::CursorAppearance`].

use bmux_terminal_protocol::ColorSlot;
use serde::{Deserialize, Serialize};

use crate::style::{Color, Style};

/// The colors a program set, over the terminal's own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramColors {
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
    /// Palette entries by index, in order.
    palette: Vec<(u8, [u8; 3])>,
}

impl ProgramColors {
    /// Whether the program set none.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.foreground.is_none() && self.background.is_none() && self.palette.is_empty()
    }

    /// The color the program set for `slot`, if any. The cursor's is not kept here.
    #[must_use]
    pub fn get(&self, slot: ColorSlot) -> Option<[u8; 3]> {
        match slot {
            ColorSlot::Foreground => self.foreground,
            ColorSlot::Background => self.background,
            ColorSlot::Cursor => None,
            ColorSlot::Palette(index) => self
                .palette
                .binary_search_by_key(&index, |(index, _)| *index)
                .ok()
                .map(|at| self.palette[at].1),
        }
    }

    /// `style` with the colors the program set in place of the default colors and palette
    /// entries it names.
    #[must_use]
    pub fn resolve(&self, mut style: Style) -> Style {
        let rgb = |[r, g, b]: [u8; 3]| Color::Rgb { r, g, b };
        let resolve = |color: Option<Color>, default: Option<[u8; 3]>| match color {
            None => default.map(rgb),
            Some(Color::Indexed(index)) => self
                .get(ColorSlot::Palette(index))
                .map_or(color, |set| Some(rgb(set))),
            Some(Color::Rgb { .. }) => color,
        };
        style.fg = resolve(style.fg, self.foreground);
        style.bg = resolve(style.bg, self.background);
        // An underline without a color of its own is drawn in the foreground.
        style.underline_color = resolve(style.underline_color, None);
        style
    }

    /// Set `slot` to `color`, or back to the terminal's own with `None`.
    pub(crate) fn set(&mut self, slot: ColorSlot, color: Option<[u8; 3]>) {
        match slot {
            ColorSlot::Foreground => self.foreground = color,
            ColorSlot::Background => self.background = color,
            ColorSlot::Cursor => {}
            ColorSlot::Palette(index) => {
                let at = self
                    .palette
                    .binary_search_by_key(&index, |(index, _)| *index);
                match (at, color) {
                    (Ok(at), Some(color)) => self.palette[at].1 = color,
                    (Ok(at), None) => {
                        self.palette.remove(at);
                    }
                    (Err(at), Some(color)) => self.palette.insert(at, (index, color)),
                    (Err(_), None) => {}
                }
            }
        }
    }

    /// Every palette entry back to the terminal's own.
    pub(crate) fn reset_palette(&mut self) {
        self.palette.clear();
    }

    /// The colors as received from elsewhere (a frame, a snapshot): entries in order, one per
    /// index, `None` when none is set.
    pub(crate) fn received(mut self) -> Option<std::sync::Arc<Self>> {
        self.palette.sort_by_key(|(index, _)| *index);
        self.palette.dedup_by_key(|(index, _)| *index);
        (!self.is_default()).then(|| std::sync::Arc::new(self))
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.palette.capacity() * std::mem::size_of::<(u8, [u8; 3])>()
    }
}

/// An X11 color specification as `OSC 4`, `10`, `11` and `12` take it: `#rgb`, `#rrggbb`,
/// `#rrrgggbbb`, `#rrrrggggbbbb`, or `rgb:r/g/b` with 1 to 4 hex digits per component, each
/// scaled to 8 bits. Color names are not known.
#[must_use]
pub fn parse_color_spec(spec: &[u8]) -> Option<[u8; 3]> {
    let spec = std::str::from_utf8(spec).ok()?.trim();
    let scale = |digits: &str| -> Option<u8> {
        if digits.is_empty()
            || digits.len() > 4
            || !digits.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let value = u32::from_str_radix(digits, 16).ok()?;
        let max = (1_u32 << (4 * digits.len())) - 1;
        u8::try_from((value * 255 + max / 2) / max).ok()
    };
    if let Some(hex) = spec.strip_prefix('#') {
        if hex.is_empty() || hex.len() % 3 != 0 || hex.len() > 12 {
            return None;
        }
        let width = hex.len() / 3;
        return Some([
            scale(hex.get(..width)?)?,
            scale(hex.get(width..2 * width)?)?,
            scale(hex.get(2 * width..)?)?,
        ]);
    }
    let rest = spec
        .strip_prefix("rgb:")
        .or_else(|| spec.strip_prefix("RGB:"))?;
    let mut parts = rest.split('/');
    let color = [
        scale(parts.next()?)?,
        scale(parts.next()?)?,
        scale(parts.next()?)?,
    ];
    parts.next().is_none().then_some(color)
}
