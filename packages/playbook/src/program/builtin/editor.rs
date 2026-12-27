//! `editor`: a full-screen text editor. It opens and saves nothing: its text
//! is the playbook's.
//!
//! Data: `text`, `file` (the name shown, `untitled`). Ctrl-S saves, which shows
//! as a message; Ctrl-Q quits.

use super::scroll_to;
use crate::drive::keys::{Key, KeyPress};
use crate::program::canvas::{Canvas, Style};
use crate::program::input::{Event, MouseButton, MouseKind};
use crate::program::model::{Cx, Modes, View};

/// Columns before the text: line number and a space.
const GUTTER: usize = 5;

#[derive(Debug)]
pub struct Editor {
    /// Lines as characters a cursor moves over; never empty.
    lines: Vec<Vec<String>>,
    row: usize,
    col: usize,
    top: usize,
    left: usize,
    modified: bool,
    message: String,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            lines: vec![Vec::new()],
            row: 0,
            col: 0,
            top: 0,
            left: 0,
            modified: false,
            message: String::new(),
        }
    }
}

fn width(line: &[String]) -> usize {
    line.iter()
        .map(|grapheme| bmux_cell_geometry::grapheme_width(grapheme))
        .sum()
}

impl Editor {
    fn load(&mut self, cx: &Cx) {
        *self = Self::default();
        self.insert(cx.text("text").unwrap_or_default());
        (self.row, self.col, self.modified) = (0, 0, false);
    }

    fn insert(&mut self, text: &str) {
        for (index, part) in text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .split('\n')
            .enumerate()
        {
            if index > 0 {
                let rest = self.lines[self.row].split_off(self.col);
                self.row += 1;
                self.col = 0;
                self.lines.insert(self.row, rest);
            }
            // The line is cut into characters anew: what was typed may join.
            let line = &self.lines[self.row];
            let before = line[..self.col].concat() + part;
            let after = line[self.col..].concat();
            let split = |text: &str| {
                bmux_cell_geometry::graphemes(text)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            let mut line = split(&before);
            self.col = line.len();
            line.extend(split(&after));
            self.lines[self.row] = line;
        }
        self.modified = true;
    }

    fn delete_before(&mut self) {
        if self.col > 0 {
            self.col -= 1;
            self.lines[self.row].remove(self.col);
        } else if self.row > 0 {
            let line = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.lines[self.row].len();
            self.lines[self.row].extend(line);
        } else {
            return;
        }
        self.modified = true;
    }

    fn step(&mut self, forward: bool) -> bool {
        if forward {
            if self.col < self.lines[self.row].len() {
                self.col += 1;
            } else if self.row + 1 < self.lines.len() {
                (self.row, self.col) = (self.row + 1, 0);
            } else {
                return false;
            }
        } else if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.lines[self.row].len();
        } else {
            return false;
        }
        true
    }

    fn go_to_row(&mut self, row: usize) {
        let column = width(&self.lines[self.row][..self.col]);
        self.row = row.min(self.lines.len() - 1);
        self.go_to_column(column);
    }

    /// The character at a column of the current line, or its end.
    fn go_to_column(&mut self, column: usize) {
        let line = &self.lines[self.row];
        let mut at = 0;
        self.col = line
            .iter()
            .position(|grapheme| {
                at += bmux_cell_geometry::grapheme_width(grapheme);
                at > column
            })
            .unwrap_or(line.len());
    }

    fn control(&mut self, c: char, cx: &mut Cx) {
        match c {
            'q' => cx.exit(0),
            's' => {
                let bytes = self
                    .lines
                    .iter()
                    .map(|line| line.concat().len() + 1)
                    .sum::<usize>();
                self.modified = false;
                self.message = format!("Saved {bytes} bytes");
            }
            // How a newline comes in that was not typed.
            'j' => self.insert("\n"),
            _ => {}
        }
    }

    fn key(&mut self, KeyPress { key, mods }: KeyPress, cx: &mut Cx) {
        let page = cx.rows.saturating_sub(2).max(1);
        match key {
            Key::Char(c) if mods.ctrl => self.control(c, cx),
            Key::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            Key::Space => self.insert(" "),
            Key::Tab => self.insert("    "),
            Key::Enter => self.insert("\n"),
            Key::Backspace => self.delete_before(),
            Key::Delete => {
                if self.step(true) {
                    self.delete_before();
                }
            }
            Key::Left => {
                self.step(false);
            }
            Key::Right => {
                self.step(true);
            }
            Key::Up => self.go_to_row(self.row.saturating_sub(1)),
            Key::Down => self.go_to_row(self.row + 1),
            Key::PageUp => self.go_to_row(self.row.saturating_sub(page)),
            Key::PageDown => self.go_to_row(self.row + page),
            Key::Home => self.col = 0,
            Key::End => self.col = self.lines[self.row].len(),
            Key::Escape | Key::Insert | Key::F(_) | Key::Keypad(_) => {}
        }
    }
}

impl View for Editor {
    fn modes(&self) -> Modes {
        Modes {
            mouse: true,
            paste: true,
        }
    }

    fn start(&mut self, cx: &mut Cx) {
        self.load(cx);
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        self.message.clear();
        match event {
            Event::Key(press) => self.key(press, cx),
            Event::Paste(text) => self.insert(&text),
            Event::Mouse(mouse) => match mouse.kind {
                MouseKind::Down(MouseButton::Left)
                    if (1..cx.rows.saturating_sub(1)).contains(&mouse.row) =>
                {
                    self.row = (self.top + mouse.row - 1).min(self.lines.len() - 1);
                    self.go_to_column(self.left + mouse.col.saturating_sub(GUTTER));
                }
                MouseKind::WheelUp => self.go_to_row(self.row.saturating_sub(3)),
                MouseKind::WheelDown => self.go_to_row(self.row + 3),
                _ => {}
            },
        }
    }

    fn data_changed(&mut self, changed: &[String], cx: &mut Cx) {
        if changed.iter().any(|key| key == "text") {
            self.load(cx);
        }
    }

    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas) {
        let bar = Style::PLAIN.inverse();
        canvas.paint_row(0, bar);
        let name = cx.text("file").unwrap_or("untitled");
        let title = format!(" {name}{}", if self.modified { " *" } else { "" });
        canvas.put(0, 0, &title, bar);

        let height = canvas.rows().saturating_sub(2);
        self.top = scroll_to(self.top, self.row, height);
        let column = width(&self.lines[self.row][..self.col]);
        // One column is kept for the cursor behind the end of a line.
        self.left = scroll_to(self.left, column, canvas.cols().saturating_sub(GUTTER));
        for (index, line) in self.lines.iter().enumerate().skip(self.top).take(height) {
            let row = 1 + index - self.top;
            let mut at = 0;
            for grapheme in line {
                let end = at + bmux_cell_geometry::grapheme_width(grapheme);
                if at >= self.left {
                    canvas.put(row, GUTTER + at - self.left, grapheme, Style::PLAIN);
                }
                at = end;
            }
            canvas.put(row, 0, &format!("{:>4} ", index + 1), Style::PLAIN.fg(3));
        }

        let bottom = canvas.rows().saturating_sub(1);
        if bottom > 0 {
            canvas.paint_row(bottom, bar);
            let status = if self.message.is_empty() {
                " ^S Save  ^Q Quit"
            } else {
                &self.message
            };
            canvas.put(bottom, 0, status, bar);
            let position = format!("Ln {}, Col {} ", self.row + 1, column + 1);
            canvas.put_right(bottom, canvas.cols(), &position, bar);
        }
        canvas.cursor = Some((
            (1 + self.row - self.top).min(bottom),
            (GUTTER + column - self.left).min(canvas.cols().saturating_sub(1)),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::super::Bench;

    #[test]
    fn it_edits_wide_text_pastes_and_saves() {
        let data = [("text", "alpha\n漢字 x"), ("file", "notes.txt")];
        let mut bench = Bench::new("editor", (34, 6), &data);
        let shown = |lines: &[&str]| lines.join("\n");
        assert_eq!(
            bench.text(),
            shown(&[
                " notes.txt",
                "   1 alpha",
                "   2 漢字 x",
                "",
                "",
                " ^S Save  ^Q Quit     Ln 1, Col 1"
            ])
        );
        assert_eq!(bench.cursor(), (1, 5));
        bench
            .keys("down right right")
            .send("\x1b[200~A\nB\x1b[201~");
        assert_eq!(
            bench.text(),
            shown(&[
                " notes.txt *",
                "   1 alpha",
                "   2 漢字A",
                "   3 B x",
                "",
                " ^S Save  ^Q Quit     Ln 3, Col 2"
            ])
        );
        bench.keys("backspace backspace delete ctrl+s");
        assert_eq!(
            bench.text(),
            shown(&[
                " notes.txt",
                "   1 alpha",
                "   2 漢字Ax",
                "",
                "",
                "Saved 15 bytes        Ln 2, Col 6"
            ])
        );
        // On the second half of the second wide character.
        bench.send("\x1b[<0;9;3M");
        assert_eq!(bench.cursor(), (2, 7));
    }

    #[test]
    fn a_long_line_scrolls_with_the_cursor() {
        let mut bench = Bench::new("editor", (15, 4), &[("text", "0123456789abcdef")]);
        bench.keys("end");
        assert!(bench.text().contains("   1 789abcdef"), "{}", bench.text());
        assert_eq!(bench.cursor(), (1, 14));
    }
}
