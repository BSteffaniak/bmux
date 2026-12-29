//! The colors cells are drawn in where they name no RGB color, and how the cursor is drawn.

use bmux_tui::{
    frame::{CursorShape, CursorStyle},
    presentation::PreparedPresentation,
    style::Color,
};

/// The xterm-like default 16 colors.
pub const DEFAULT_ANSI: [[u8; 3]; 16] = [
    [0, 0, 0],
    [205, 49, 49],
    [13, 188, 121],
    [229, 229, 16],
    [36, 114, 200],
    [188, 63, 188],
    [17, 168, 205],
    [229, 229, 229],
    [102, 102, 102],
    [241, 76, 76],
    [35, 209, 139],
    [245, 245, 67],
    [59, 142, 234],
    [214, 112, 214],
    [41, 184, 219],
    [255, 255, 255],
];

/// A terminal palette: the default foreground and background, the cursor's colors, and the 16
/// ANSI colors (the 256-color cube and gray ramp derive from no palette).
///
/// The defaults are the colors BMUX reports to programs that ask (`OSC 10`/`OSC 11` under the
/// `bmux` protocol profile), so what programs detect (a dark background) is what is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalPalette {
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    /// The cursor's color when the program sets none (`OSC 12`); the foreground when `None`.
    pub cursor: Option<[u8; 3]>,
    /// The text under a block cursor; the background when `None`.
    pub cursor_text: Option<[u8; 3]>,
    pub ansi: [[u8; 3]; 16],
}

impl Default for TerminalPalette {
    fn default() -> Self {
        Self {
            foreground: [0xbf, 0xbf, 0xbf],
            background: [0x1a, 0x1a, 0x1a],
            cursor: None,
            cursor_text: None,
            ansi: DEFAULT_ANSI,
        }
    }
}

impl TerminalPalette {
    /// This palette with `colors` in place of its own where they name one. A cursor color of
    /// its own stays.
    #[must_use]
    pub fn with_defaults(mut self, colors: Option<&bmux_tui::capabilities::DefaultColors>) -> Self {
        let Some(colors) = colors else {
            return self;
        };
        self.foreground = colors.foreground.unwrap_or(self.foreground);
        self.background = colors.background.unwrap_or(self.background);
        self.cursor = self.cursor.or(colors.cursor);
        for (own, color) in self.ansi.iter_mut().zip(colors.ansi) {
            *own = color.unwrap_or(*own);
        }
        self
    }

    /// The RGB `color` is drawn in, `default` standing for [`Color::Default`].
    #[must_use]
    pub fn rgb(&self, color: Color, default: [u8; 3]) -> [u8; 3] {
        let ansi = &self.ansi;
        match color {
            Color::Default => default,
            Color::Rgb(r, g, b) => [r, g, b],
            Color::Indexed(i) => match i {
                0..=15 => ansi[usize::from(i)],
                16..=231 => {
                    let i = i - 16;
                    let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
                    [level(i / 36), level(i / 6 % 6), level(i % 6)]
                }
                _ => [8 + 10 * (i - 232); 3],
            },
            Color::Black => ansi[0],
            Color::Red => ansi[1],
            Color::Green => ansi[2],
            Color::Yellow => ansi[3],
            Color::Blue => ansi[4],
            Color::Magenta => ansi[5],
            Color::Cyan => ansi[6],
            Color::White => ansi[7],
            Color::BrightBlack => ansi[8],
            Color::BrightRed => ansi[9],
            Color::BrightGreen => ansi[10],
            Color::BrightYellow => ansi[11],
            Color::BrightBlue => ansi[12],
            Color::BrightMagenta => ansi[13],
            Color::BrightCyan => ansi[14],
            Color::BrightWhite => ansi[15],
        }
    }
}

/// The cursor shape drawn when the program asks for none (`DECSCUSR 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DefaultCursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

/// How the cursor is drawn where the program leaves it to the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorOptions {
    pub shape: DefaultCursorShape,
    /// Whether the default cursor blinks.
    pub blinking: bool,
}

impl CursorOptions {
    /// Whether the cursor of `prepared` blinks in a window with or without focus: visible,
    /// focused, and blinking by its program's request or, where that leaves the cursor to the
    /// terminal, by these options.
    #[must_use]
    pub fn blinks(self, prepared: &PreparedPresentation, focused: bool) -> bool {
        focused
            && prepared
                .cursor()
                .is_some_and(|cursor| cursor.visible && self.style_blinks(cursor.style))
    }

    /// Whether a cursor of `style` blinks.
    pub(crate) fn style_blinks(self, style: CursorStyle) -> bool {
        if style.shape == CursorShape::Default {
            self.blinking
        } else {
            style.blinking
        }
    }
}

impl Default for CursorOptions {
    fn default() -> Self {
        Self {
            shape: DefaultCursorShape::Block,
            blinking: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_colors_use_the_palette_for_the_first_sixteen() {
        let mut palette = TerminalPalette::default();
        palette.ansi[1] = [1, 2, 3];
        assert_eq!(palette.rgb(Color::Indexed(1), [0; 3]), [1, 2, 3]);
        assert_eq!(palette.rgb(Color::Red, [0; 3]), [1, 2, 3]);
        assert_eq!(palette.rgb(Color::Indexed(16), [9; 3]), [0, 0, 0]);
        assert_eq!(palette.rgb(Color::Indexed(231), [9; 3]), [255; 3]);
        assert_eq!(palette.rgb(Color::Indexed(232), [9; 3]), [8; 3]);
        assert_eq!(palette.rgb(Color::Default, [9; 3]), [9; 3]);
    }
}
