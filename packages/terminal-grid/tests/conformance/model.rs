//! The case model every corpus adapter produces and the runner executes.

use bmux_terminal_grid::{Color, Style};
use std::path::PathBuf;

/// Terminal geometry in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

/// One conformance case: a fresh terminal driven through `steps`.
#[derive(Debug)]
pub struct Case {
    /// Unique within its corpus; expectations name cases by it.
    pub id: String,
    pub size: Size,
    /// Rows of scrollback the terminal retains.
    pub scrollback: usize,
    pub steps: Vec<Step>,
}

#[derive(Debug)]
pub enum Step {
    /// Terminal output, fed as one chunk (the runner also fragments it).
    Feed(Vec<u8>),
    Resize(Size),
    /// Replace the terminal with a fresh one of its current size.
    Reset,
    Expect(Expect),
    /// Compare the runner's full rendering of the terminal (`golden.rs`) with a file.
    Golden(Golden),
}

/// A file holding `preamble` and then the rendering the terminal must have here. Blessing
/// rewrites it rather than recording an expected failure.
#[derive(Debug)]
pub struct Golden {
    pub file: PathBuf,
    pub preamble: String,
    pub expected: String,
}

/// A labelled check of the terminal's state at this point.
#[derive(Debug)]
pub struct Expect {
    /// Unique within its case; expectations name assertions by it.
    pub label: String,
    /// Where it came from, for failure messages (a section heading, a source line).
    pub context: String,
    pub assertion: Assertion,
}

/// A rectangle of viewport cells: rows `top..bottom`, columns `left..right` (`None`: the
/// terminal's width).
#[derive(Debug, Clone, Copy)]
pub struct Region {
    pub top: usize,
    pub bottom: usize,
    pub left: usize,
    pub right: Option<usize>,
}

/// A row of the active screen, or of the main screen's scrollback counted up from the screen
/// (`History(1)` is the row just above the top screen row).
#[derive(Debug, Clone, Copy)]
pub enum RowRef {
    Screen(usize),
    History(usize),
}

#[derive(Debug)]
pub enum Assertion {
    /// The cursor's viewport position.
    Cursor { row: usize, col: usize },
    /// The region's text, rows joined by `\n`. Blank cells count only before later text in
    /// their row (libvterm's `vterm_screen_get_chars`); the right half of a wide character
    /// contributes nothing.
    Text { region: Region, text: String },
    /// One viewport cell.
    Cell {
        row: usize,
        col: usize,
        cell: CellExpect,
    },
    /// Fields of the pen: the style the next printed character takes.
    Pen(StyleExpect),
    /// Whether the viewport row continues the row above it (the row above soft-wrapped).
    Continuation { row: usize, continues: bool },
    /// Whether the viewport row is blank from `col` to its end.
    EndOfLine { row: usize, col: usize, blank: bool },
    /// Every cell of a row, and whether it soft-wraps into the next.
    Row {
        row: RowRef,
        cells: Vec<CellExpect>,
        wrapped: bool,
    },
}

/// What occupies a cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Glyph {
    /// A grapheme (a blank cell holds a space).
    Text(String),
    /// The right half of the wide character to its left.
    WideSpacer,
}

/// Expected cell contents; `None` fields are not checked.
#[derive(Debug, Clone, Default)]
pub struct CellExpect {
    pub glyph: Option<Glyph>,
    pub width: Option<u8>,
    pub style: StyleExpect,
}

/// A colour as an expectation states it.
#[derive(Clone, Copy)]
pub enum ColorExpect {
    /// Exactly this colour (`None`: the terminal default).
    Exact(Option<Color>),
    /// Whatever colour `palette` resolves to this RGB value.
    Resolved {
        rgb: (u8, u8, u8),
        palette: &'static Palette,
    },
}

impl std::fmt::Debug for ColorExpect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(color) => write!(f, "{color:?}"),
            Self::Resolved { rgb: (r, g, b), .. } => {
                write!(f, "rgb({r},{g},{b}) in the corpus palette")
            }
        }
    }
}

/// How a terminal maps colours to RGB, for corpora that state colours only as RGB.
pub struct Palette {
    pub default_fg: (u8, u8, u8),
    pub default_bg: (u8, u8, u8),
    pub resolve_indexed: fn(u8) -> (u8, u8, u8),
}

impl Palette {
    pub fn resolve(&self, color: Option<Color>, default: (u8, u8, u8)) -> (u8, u8, u8) {
        match color {
            None => default,
            Some(Color::Indexed(index)) => (self.resolve_indexed)(index),
            Some(Color::Rgb { r, g, b }) => (r, g, b),
        }
    }
}

/// Expected style fields; `None` fields are not checked.
#[derive(Debug, Clone, Default)]
pub struct StyleExpect {
    pub fg: Option<ColorExpect>,
    pub bg: Option<ColorExpect>,
    pub bold: Option<bool>,
    pub dim: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub inverse: Option<bool>,
    pub strike: Option<bool>,
    pub hidden: Option<bool>,
}

impl StyleExpect {
    /// The fields of `actual` that differ from this expectation, described.
    pub fn mismatches(&self, actual: Style) -> Vec<String> {
        let mut out = Vec::new();
        let flags = [
            ("bold", self.bold, actual.bold),
            ("dim", self.dim, actual.dim),
            ("italic", self.italic, actual.italic),
            ("underline", self.underline, actual.underline),
            ("inverse", self.inverse, actual.inverse),
            ("strike", self.strike, actual.strike),
            ("hidden", self.hidden, actual.hidden),
        ];
        for (name, expected, actual) in flags {
            if let Some(expected) = expected
                && expected != actual
            {
                out.push(format!("{name}: expected {expected}, got {actual}"));
            }
        }
        let colors = [
            ("fg", self.fg, actual.fg, Layer::Foreground),
            ("bg", self.bg, actual.bg, Layer::Background),
        ];
        for (name, expected, actual, layer) in colors {
            if let Some(expected) = expected
                && !expected.matches(actual, layer)
            {
                out.push(format!("{name}: expected {expected:?}, got {actual:?}"));
            }
        }
        out
    }
}

#[derive(Clone, Copy)]
enum Layer {
    Foreground,
    Background,
}

impl ColorExpect {
    fn matches(self, actual: Option<Color>, layer: Layer) -> bool {
        match self {
            Self::Exact(expected) => expected == actual,
            Self::Resolved { rgb, palette } => {
                let default = match layer {
                    Layer::Foreground => palette.default_fg,
                    Layer::Background => palette.default_bg,
                };
                palette.resolve(actual, default) == rgb
            }
        }
    }
}

/// Directives an adapter understands but cannot check against the grid, and why.
#[derive(Debug)]
pub struct Unsupported {
    pub directives: &'static [&'static str],
    pub reason: &'static str,
}
