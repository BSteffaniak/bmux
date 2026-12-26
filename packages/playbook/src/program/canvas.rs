//! A full-screen program's screen: styled cells, and the bytes that turn one
//! screen into the next.

use std::fmt::Write as _;

/// A colour as programs name it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Color {
    #[default]
    Default,
    /// One of the terminal's 256 colours; the first 16 are the named ones.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Independent attributes of a cell.
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub strike: bool,
}

impl Style {
    pub const PLAIN: Self = Self {
        fg: Color::Default,
        bg: Color::Default,
        bold: false,
        dim: false,
        italic: false,
        underline: false,
        inverse: false,
        strike: false,
    };

    pub const fn fg(self, color: u8) -> Self {
        Self {
            fg: Color::Indexed(color),
            ..self
        }
    }

    pub const fn bg(self, color: u8) -> Self {
        Self {
            bg: Color::Indexed(color),
            ..self
        }
    }

    pub const fn bold(self) -> Self {
        Self { bold: true, ..self }
    }

    pub const fn inverse(self) -> Self {
        Self {
            inverse: true,
            ..self
        }
    }

    /// The sequence that sets exactly this style.
    pub fn sgr(self) -> String {
        let mut sgr = "\x1b[0".to_owned();
        for (on, code) in [
            (self.bold, 1),
            (self.dim, 2),
            (self.italic, 3),
            (self.underline, 4),
            (self.inverse, 7),
            (self.strike, 9),
        ] {
            if on {
                // Writing to a string cannot fail; so below.
                let _ = write!(sgr, ";{code}");
            }
        }
        for (color, base) in [(self.fg, 30), (self.bg, 40)] {
            let _ = match color {
                Color::Default => Ok(()),
                Color::Indexed(index @ 0..=7) => write!(sgr, ";{}", base + index),
                Color::Indexed(index @ 8..=15) => write!(sgr, ";{}", base + 60 + index - 8),
                Color::Indexed(index) => write!(sgr, ";{};5;{index}", base + 8),
                Color::Rgb(r, g, b) => write!(sgr, ";{};2;{r};{g};{b}", base + 8),
            };
        }
        sgr.push('m');
        sgr
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cell {
    /// Empty where a wide character to the left reaches over.
    text: String,
    style: Style,
}

impl Cell {
    const fn blank(style: Style) -> Self {
        Self {
            text: String::new(),
            style,
        }
    }
}

/// What a cell without text and without a wide neighbour shows.
const BLANK: &str = " ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Canvas {
    cols: usize,
    rows: Vec<Vec<Cell>>,
    /// Row and column, when it is shown.
    pub cursor: Option<(usize, usize)>,
}

impl Canvas {
    pub fn new(cols: usize, rows: usize) -> Self {
        let blank = Cell {
            text: BLANK.to_owned(),
            style: Style::PLAIN,
        };
        Self {
            cols,
            rows: vec![vec![blank; cols]; rows],
            cursor: None,
        }
    }

    pub const fn cols(&self) -> usize {
        self.cols
    }

    pub const fn rows(&self) -> usize {
        self.rows.len()
    }

    /// Write `text` from `col` on, clipped at the right edge, and return the
    /// column after it. Control characters show as `?`.
    pub fn put(&mut self, row: usize, col: usize, text: &str, style: Style) -> usize {
        let cols = self.cols;
        let Some(line) = self.rows.get_mut(row) else {
            return col;
        };
        let mut at = col;
        for grapheme in bmux_cell_geometry::graphemes(text) {
            let grapheme = if grapheme.chars().any(char::is_control) {
                "?"
            } else {
                grapheme
            };
            let width = bmux_cell_geometry::grapheme_width(grapheme);
            if width == 0 {
                continue;
            }
            if at + width > cols {
                break;
            }
            // Half of a wide character that is written over shows nothing.
            for cell in &mut line[at..at + width] {
                BLANK.clone_into(&mut cell.text);
            }
            if line
                .get(at + width)
                .is_some_and(|cell| cell.text.is_empty())
            {
                BLANK.clone_into(&mut line[at + width].text);
            }
            if at > 0 && bmux_cell_geometry::grapheme_width(&line[at - 1].text) > 1 {
                BLANK.clone_into(&mut line[at - 1].text);
            }
            line[at] = Cell {
                text: grapheme.to_owned(),
                style,
            };
            for cell in &mut line[at + 1..at + width] {
                *cell = Cell::blank(style);
            }
            at += width;
        }
        at
    }

    /// `text` with its last column at `end`, exclusive.
    pub fn put_right(&mut self, row: usize, end: usize, text: &str, style: Style) {
        let width = bmux_cell_geometry::display_width(text);
        self.put(row, end.saturating_sub(width), text, style);
    }

    /// Paint a whole row's background, text included.
    pub fn paint_row(&mut self, row: usize, style: Style) {
        if let Some(line) = self.rows.get_mut(row) {
            for cell in line {
                cell.style = style;
            }
        }
    }

    /// The bytes that turn `before` into this screen; without one the terminal
    /// is cleared first.
    pub fn changes(&self, before: Option<&Self>) -> String {
        let before = before
            .filter(|before| before.cols == self.cols && before.rows.len() == self.rows.len());
        let blank;
        let mut out = String::new();
        let shown = if let Some(before) = before {
            before
        } else {
            out.push_str("\x1b[0m\x1b[H\x1b[2J");
            blank = Self::new(self.cols, self.rows.len());
            &blank
        };
        let mut drawn = String::new();
        for (row, (line, old)) in self.rows.iter().zip(&shown.rows).enumerate() {
            draw_line(&mut drawn, row, line, old);
        }
        if !drawn.is_empty() {
            out.push_str("\x1b[?25l");
            out.push_str(&drawn);
            out.push_str("\x1b[0m");
        }
        if !drawn.is_empty() || before.is_none() || before.is_some_and(|b| b.cursor != self.cursor)
        {
            let _ = match self.cursor {
                Some((row, col)) => write!(out, "\x1b[{};{}H\x1b[?25h", row + 1, col + 1),
                None => write!(out, "\x1b[?25l"),
            };
        }
        out
    }

    /// The screen's text, for tests and for finding things on it.
    #[cfg(test)]
    pub fn text(&self) -> String {
        self.rows
            .iter()
            .map(|line| {
                let text: String = line.iter().map(|cell| cell.text.as_str()).collect();
                text.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Redraw a line from its first changed cell to its last.
fn draw_line(out: &mut String, row: usize, line: &[Cell], old: &[Cell]) {
    let changed = |index: &usize| line[*index] != old[*index];
    let Some(first) = (0..line.len()).find(changed) else {
        return;
    };
    let last = (0..line.len()).rev().find(changed).unwrap_or(first);
    // Start at a character, never in the middle of a wide one.
    let first = (0..=first)
        .rev()
        .find(|index| !line[*index].text.is_empty())
        .unwrap_or(0);
    let _ = write!(out, "\x1b[{};{}H", row + 1, first + 1);
    let mut style = None;
    for cell in line[first..=last]
        .iter()
        .filter(|cell| !cell.text.is_empty())
    {
        if style != Some(cell.style) {
            out.push_str(&cell.style.sgr());
            style = Some(cell.style);
        }
        out.push_str(&cell.text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a terminal shows after `bytes`.
    fn shown(cols: u16, rows: u16, bytes: &str) -> (String, Vec<u32>) {
        let limits = bmux_terminal_grid::GridLimits::default();
        let mut stream = bmux_terminal_grid::TerminalGridStream::new(cols, rows, limits).unwrap();
        stream.process(bytes.as_bytes());
        let snapshot = stream.snapshot(0, usize::from(rows));
        let text = crate::terminal_input::terminal_grid_to_text(stream.grid(), usize::from(rows));
        let styles = snapshot
            .rows
            .iter()
            .flat_map(|row| row.runs.iter().map(|run| run.style.0))
            .collect();
        (text, styles)
    }

    #[test]
    fn drawing_the_changes_gives_the_same_screen_as_drawing_it_all() {
        let screens: [&[(usize, usize, &str, Style)]; 5] = [
            &[(0, 0, "hello wide 漢字 end", Style::PLAIN)],
            &[
                (0, 11, "x", Style::PLAIN.bold()),
                (3, 18, "漢", Style::PLAIN),
            ],
            &[
                (0, 12, "漢", Style::PLAIN.fg(3)),
                (1, 0, "e\u{301}👩‍👩‍👧", Style::PLAIN),
            ],
            &[
                (2, 19, "漢", Style::PLAIN),
                (2, 0, "\u{1b}[31m", Style::PLAIN),
            ],
            &[],
        ];
        let mut before: Option<Canvas> = None;
        let mut bytes = String::new();
        for puts in screens {
            let mut canvas = Canvas::new(20, 4);
            canvas.cursor = Some((puts.len(), 0));
            for (row, col, text, style) in puts {
                canvas.put(*row, *col, text, *style);
            }
            bytes.push_str(&canvas.changes(before.as_ref()));
            assert_eq!(canvas.changes(Some(&canvas)), "");
            let (text, _) = shown(20, 4, &bytes);
            assert_eq!(text.trim_end(), canvas.text().trim_end());
            assert_eq!(text, shown(20, 4, &canvas.changes(None)).0);
            before = Some(canvas);
        }
    }

    #[test]
    fn writing_over_half_a_wide_character_clears_the_rest() {
        let mut canvas = Canvas::new(6, 1);
        canvas.put(0, 0, "漢字", Style::PLAIN);
        canvas.put(0, 1, "ab", Style::PLAIN);
        assert_eq!(canvas.text(), " ab");
    }

    #[test]
    fn styles_name_every_colour_kind() {
        let style = Style {
            fg: Color::Rgb(1, 2, 3),
            bg: Color::Indexed(200),
            underline: true,
            ..Style::PLAIN
        };
        assert_eq!(style.sgr(), "\x1b[0;4;38;2;1;2;3;48;5;200m");
        assert_eq!(Style::PLAIN.fg(1).bg(12).sgr(), "\x1b[0;31;104m");
    }
}
