//! `prompt`: a command line with editing and history on the main screen. It
//! runs nothing: it knows a few commands and the answers the playbook gives.
//!
//! Data: `prompt` (`$ `), and `answer.LINE` for what the line LINE prints.

use crate::drive::keys::{Key, KeyPress};
use crate::program::input::Event;
use crate::program::model::{Cx, Model};
use crate::program::step::{WallClock, exit_code};

const DEFAULT_PROMPT: &str = "$ ";
const HELP: &str = "echo TEXT, lines N, date, clear, help, exit [CODE]";

#[derive(Debug, Default)]
pub struct Prompt {
    line: Vec<String>,
    cursor: usize,
    history: Vec<String>,
    /// The entry of the history that is shown, from its start.
    recalled: Option<usize>,
    /// The line that was being typed when the history was opened.
    draft: String,
    /// Rows between the prompt's first row and the cursor.
    cursor_row: usize,
}

fn characters(text: &str) -> Vec<String> {
    bmux_cell_geometry::graphemes(text)
        .map(str::to_owned)
        .collect()
}

/// Where the cursor is after `text`, which starts at column 0, once the row is
/// full only when the next character comes.
fn position(text: &str, cols: usize) -> (usize, usize) {
    let cols = cols.max(1);
    let (mut row, mut col) = (0, 0);
    for grapheme in bmux_cell_geometry::graphemes(text) {
        let width = bmux_cell_geometry::grapheme_width(grapheme);
        if col + width > cols {
            (row, col) = (row + 1, 0);
        }
        col += width;
    }
    if col >= cols {
        (row + 1, 0)
    } else {
        (row, col)
    }
}

impl Prompt {
    fn prompt(cx: &Cx) -> String {
        cx.text("prompt").unwrap_or(DEFAULT_PROMPT).to_owned()
    }

    /// Draw the line anew from the prompt on; the cursor is `cursor_row` rows
    /// below the prompt's first.
    fn redraw(&mut self, cx: &mut Cx) {
        if self.cursor_row > 0 {
            let up = format!("\x1b[{}A", self.cursor_row);
            cx.write(&up);
        }
        self.cursor_row = 0;
        cx.write("\r\x1b[J");
        self.draw(cx);
    }

    fn draw(&mut self, cx: &mut Cx) {
        let prompt = Self::prompt(cx);
        let before = prompt.clone() + &self.line[..self.cursor].concat();
        let whole = prompt + &self.line.concat();
        cx.write(&whole);
        let end = position(&whole, cx.cols);
        if end.1 == 0 && !whole.is_empty() {
            // The last row is full and the cursor still on it; step over.
            cx.write(" \r");
        }
        let (row, col) = position(&before, cx.cols);
        if end.0 > row {
            let up = format!("\x1b[{}A", end.0 - row);
            cx.write(&up);
        }
        let column = format!("\x1b[{}G", col + 1);
        cx.write(&column);
        self.cursor_row = row;
    }

    fn insert(&mut self, text: &str) {
        let before = characters(&(self.line[..self.cursor].concat() + text));
        let after = characters(&self.line[self.cursor..].concat());
        self.cursor = before.len();
        self.line = before;
        self.line.extend(after);
    }

    fn show(&mut self, line: &str) {
        self.line = characters(line);
        self.cursor = self.line.len();
    }

    fn recall(&mut self, back: bool) {
        let next = match (self.recalled, back) {
            (None, true) if !self.history.is_empty() => {
                self.draft = self.line.concat();
                Some(self.history.len() - 1)
            }
            (Some(at), true) => Some(at.saturating_sub(1)),
            (Some(at), false) if at + 1 < self.history.len() => Some(at + 1),
            (Some(_), false) => {
                self.recalled = None;
                let draft = std::mem::take(&mut self.draft);
                self.show(&draft);
                return;
            }
            (None, _) => return,
        };
        self.recalled = next;
        if let Some(line) = next.and_then(|at| self.history.get(at)).cloned() {
            self.show(&line);
        }
    }

    fn word_start(&self) -> usize {
        let line = &self.line[..self.cursor];
        let word = line.iter().rposition(|c| c != " ").unwrap_or(0);
        line[..word]
            .iter()
            .rposition(|c| c == " ")
            .map_or(0, |space| space + 1)
    }

    /// Leave the line as it is and go on below it.
    fn below(&mut self, cx: &mut Cx) {
        self.cursor = self.line.len();
        self.redraw(cx);
        cx.write("\r\n");
        self.cursor_row = 0;
    }

    fn submit(&mut self, cx: &mut Cx) {
        self.below(cx);
        let line = self.line.concat();
        self.line.clear();
        self.cursor = 0;
        self.recalled = None;
        if !line.trim().is_empty() {
            if self.history.last() != Some(&line) {
                self.history.push(line.clone());
            }
            run(line.trim(), cx);
        }
        if cx.end.is_none() {
            self.draw(cx);
        }
    }

    fn control(&mut self, c: char, cx: &mut Cx) {
        match c {
            'a' => self.cursor = 0,
            'e' => self.cursor = self.line.len(),
            'k' => self.line.truncate(self.cursor),
            'u' => {
                self.line.drain(..self.cursor);
                self.cursor = 0;
            }
            'w' => {
                let start = self.word_start();
                self.line.drain(start..self.cursor);
                self.cursor = start;
            }
            'l' => {
                cx.write("\x1b[H\x1b[2J");
                self.cursor_row = 0;
            }
            'd' if self.line.is_empty() => {
                cx.write("\r\n");
                cx.exit(0);
            }
            'c' => {
                self.cursor = self.line.len();
                self.redraw(cx);
                cx.write("^C\r\n");
                self.line.clear();
                self.cursor = 0;
                self.cursor_row = 0;
                self.recalled = None;
            }
            _ => {}
        }
    }

    fn key(&mut self, KeyPress { key, mods }: KeyPress, cx: &mut Cx) {
        match key {
            // A newline that was not typed comes in as Ctrl-J.
            Key::Enter => return self.submit(cx),
            Key::Char('j') if mods.ctrl => return self.submit(cx),
            Key::Char(c) if mods.ctrl => self.control(c, cx),
            Key::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            Key::Space => self.insert(" "),
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.line.remove(self.cursor);
            }
            Key::Delete if self.cursor < self.line.len() => {
                self.line.remove(self.cursor);
            }
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(self.line.len()),
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = self.line.len(),
            Key::Up => self.recall(true),
            Key::Down => self.recall(false),
            _ => return,
        }
        if cx.end.is_none() {
            self.redraw(cx);
        }
    }
}

fn run(line: &str, cx: &mut Cx) {
    let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
    let output = if let Some(answer) = cx.text(&format!("answer.{line}")) {
        answer.to_owned()
    } else {
        match command {
            "echo" => rest.to_owned(),
            "help" => HELP.to_owned(),
            "lines" => (1..=rest.trim().parse::<u32>().unwrap_or(0).min(100_000))
                .map(|number| format!("line {number}"))
                .collect::<Vec<_>>()
                .join("\n"),
            "date" => {
                let now = WallClock::at(cx.now);
                format!(
                    "{:04}-{:02}-{:02} {}",
                    now.year,
                    now.month,
                    now.day,
                    super::time_of_day(cx)
                )
            }
            "clear" => {
                cx.write("\x1b[H\x1b[2J");
                return;
            }
            "exit" => {
                let code = rest.trim().parse().ok().map_or(Ok(0), exit_code);
                cx.exit(code.unwrap_or(2));
                return;
            }
            unknown => format!("{unknown}: command not found"),
        }
    };
    if !output.is_empty() || command == "echo" {
        cx.write(&output.replace('\n', "\r\n"));
        cx.write("\r\n");
    }
}

impl Model for Prompt {
    fn start(&mut self, cx: &mut Cx) {
        cx.write("\x1b[H\x1b[2J\x1b[?2004h");
        self.draw(cx);
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        match event {
            Event::Key(press) => self.key(press, cx),
            Event::Paste(text) => {
                // A paste never runs; its lines stay to be looked at.
                self.insert(&text.replace("\r\n", " ").replace(['\r', '\n'], " "));
                self.redraw(cx);
            }
            Event::Mouse(_) => {}
        }
    }

    fn resized(&mut self, cx: &mut Cx) {
        // The terminal broke the line anew; the prompt starts as far above.
        let before = Self::prompt(cx) + &self.line[..self.cursor].concat();
        self.cursor_row = position(&before, cx.cols).0;
        self.redraw(cx);
    }

    fn tick(&mut self, _cx: &mut Cx) {}

    fn data_changed(&mut self, changed: &[String], cx: &mut Cx) {
        if changed.iter().any(|key| key == "prompt") {
            self.redraw(cx);
        }
    }

    fn leave(&mut self, cx: &mut Cx) {
        cx.write("\x1b[?2004l");
    }
}

#[cfg(test)]
mod tests {
    use super::super::Bench;
    use crate::program::model::End;

    #[test]
    fn it_edits_in_the_middle_across_rows_and_wide_text() {
        let mut bench = Bench::new("prompt", (10, 6), &[]);
        bench.send("echo 漢字漢字");
        assert_eq!(bench.text(), "$ echo 漢\n字漢字");
        assert_eq!(bench.cursor(), (1, 6));
        bench.keys("home right right right right right X");
        assert_eq!(bench.text(), "$ echo X漢\n字漢字");
        assert_eq!(bench.cursor(), (0, 8));
        bench.keys("ctrl+w end ctrl+w enter");
        assert_eq!(bench.text(), "$ echo\n\n$");
        assert_eq!(bench.cursor(), (2, 2));
    }

    #[test]
    fn a_row_filled_to_its_end_moves_the_cursor_below() {
        let mut bench = Bench::new("prompt", (10, 4), &[]);
        bench.send("12345678");
        assert_eq!(bench.cursor(), (1, 0));
        bench.keys("backspace");
        assert_eq!(bench.text(), "$ 1234567");
        assert_eq!(bench.cursor(), (0, 9));
    }

    #[test]
    fn commands_answers_history_and_exit() {
        let data = [("answer.make test", "ok 1\nok 2"), ("prompt", "> ")];
        let mut bench = Bench::new("prompt", (40, 12), &data);
        bench.send("make test\rdate\rnope\r").keys("up up up");
        assert_eq!(
            bench.text(),
            "> make test\nok 1\nok 2\n> date\n2025-01-01 12:00:00\n> nope\nnope: command not found\n> make test"
        );
        bench.keys("down down down").send("lines 2\r");
        assert!(bench.text().ends_with("> lines 2\nline 1\nline 2\n>"));
        bench.send("\x1b[200~a\nb\x1b[201~");
        assert!(bench.text().ends_with("> a b"));
        bench.keys("ctrl+c").send("exit 7\r");
        assert_eq!(bench.machine.end(), Some(End::Exit(7)));
    }
}
