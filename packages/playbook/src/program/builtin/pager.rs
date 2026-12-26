//! `pager`: shows a long text a page at a time, as less does.
//!
//! Data: `text`, or else `lines` numbered lines (200); `name` for the last row.

use std::fmt::Write as _;

use crate::drive::keys::Key;
use crate::program::canvas::{Canvas, Style};
use crate::program::input::{Event, MouseKind};
use crate::program::model::{Cx, Modes, View};

const DEFAULT_LINES: u64 = 200;
const WORDS: [&str; 12] = [
    "amber", "bridge", "cedar", "delta", "ember", "forest", "garnet", "harbor", "island", "jasper",
    "kernel", "lantern",
];

#[derive(Debug, Default)]
pub struct Pager {
    lines: Vec<String>,
    top: usize,
    search: String,
    typing: Option<String>,
    message: Option<&'static str>,
}

impl Pager {
    fn load(&mut self, cx: &mut Cx) {
        self.lines = if let Some(text) = cx.text("text") {
            text.lines().map(str::to_owned).collect()
        } else {
            (1..=cx.number("lines", DEFAULT_LINES).min(1_000_000))
                .map(|number| {
                    let mut line = format!("{number:>4}");
                    for _ in 0..3 + cx.rng.below(4) {
                        // Writing to a string cannot fail.
                        let _ = write!(line, " {}", cx.rng.pick(&WORDS));
                    }
                    line
                })
                .collect()
        };
    }

    fn scroll(&mut self, top: usize, cx: &Cx) {
        let page = cx.rows.saturating_sub(1);
        self.top = top.min(self.lines.len().saturating_sub(page));
    }

    /// Go to the next line below the top that holds the text looked for.
    fn find(&mut self, from: usize, cx: &Cx) {
        let found = self
            .lines
            .iter()
            .enumerate()
            .skip(from)
            .find(|(_, line)| line.contains(&self.search));
        match found.map(|(index, _)| index) {
            Some(index) => self.scroll(index, cx),
            None => self.message = Some("Pattern not found"),
        }
    }

    fn type_search(&mut self, mut typed: String, key: Key, cx: &Cx) {
        match key {
            Key::Char(c) => typed.push(c),
            Key::Space => typed.push(' '),
            Key::Backspace => {
                typed.pop();
            }
            Key::Escape => return,
            Key::Enter => {
                self.search = typed;
                self.find(self.top, cx);
                return;
            }
            _ => {}
        }
        self.typing = Some(typed);
    }
}

impl View for Pager {
    fn modes(&self) -> Modes {
        Modes {
            mouse: true,
            paste: false,
        }
    }

    fn start(&mut self, cx: &mut Cx) {
        self.load(cx);
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        self.message = None;
        let page = cx.rows.saturating_sub(1).max(1);
        match event {
            Event::Key(press) => {
                if let Some(typed) = self.typing.take() {
                    self.type_search(typed, press.key, cx);
                    return;
                }
                match press.key {
                    Key::Char('c') if press.mods.ctrl => cx.exit(0),
                    Key::Char('q') => cx.exit(0),
                    Key::Down | Key::Enter | Key::Char('j') => self.scroll(self.top + 1, cx),
                    Key::Up | Key::Char('k') => self.scroll(self.top.saturating_sub(1), cx),
                    Key::Space | Key::PageDown | Key::Char('f') => self.scroll(self.top + page, cx),
                    Key::PageUp | Key::Char('b') => self.scroll(self.top.saturating_sub(page), cx),
                    Key::Home | Key::Char('g') => self.scroll(0, cx),
                    Key::End | Key::Char('G') => self.scroll(usize::MAX, cx),
                    Key::Char('/') => self.typing = Some(String::new()),
                    Key::Char('n') if !self.search.is_empty() => self.find(self.top + 1, cx),
                    _ => {}
                }
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseKind::WheelUp => self.scroll(self.top.saturating_sub(3), cx),
                MouseKind::WheelDown => self.scroll(self.top + 3, cx),
                _ => {}
            },
            Event::Paste(_) => {}
        }
    }

    fn data_changed(&mut self, changed: &[String], cx: &mut Cx) {
        if changed.iter().any(|key| key == "text" || key == "lines") {
            self.load(cx);
        }
        self.scroll(self.top, cx);
    }

    fn draw(&mut self, cx: &Cx, canvas: &mut Canvas) {
        self.scroll(self.top, cx);
        let page = canvas.rows().saturating_sub(1);
        for row in 0..page {
            let Some(line) = self.lines.get(self.top + row) else {
                canvas.put(row, 0, "~", Style::PLAIN.fg(4).bold());
                continue;
            };
            canvas.put(row, 0, line, Style::PLAIN);
            if self.search.is_empty() {
                continue;
            }
            for (at, found) in line.match_indices(&self.search) {
                let col = bmux_cell_geometry::display_width(&line[..at]);
                canvas.put(row, col, found, Style::PLAIN.inverse());
            }
        }
        if let Some(typed) = &self.typing {
            let end = canvas.put(page, 0, "/", Style::PLAIN);
            let end = canvas.put(page, end, typed, Style::PLAIN);
            canvas.cursor = Some((page, end.min(canvas.cols().saturating_sub(1))));
            return;
        }
        let last = (self.top + page).min(self.lines.len());
        let status = self.message.map_or_else(
            || {
                let percent = (last * 100).checked_div(self.lines.len()).unwrap_or(100);
                format!(
                    "{} lines {}-{last}/{} {percent}%",
                    cx.text("name").unwrap_or("pager"),
                    self.top + 1,
                    self.lines.len(),
                )
            },
            str::to_owned,
        );
        canvas.put(page, 0, &status, Style::PLAIN.inverse());
    }
}

#[cfg(test)]
mod tests {
    use super::super::Bench;

    #[test]
    fn it_scrolls_and_searches() {
        let text = "one\ntwo\nthree\nfour\nfive\nsix\nseven 漢 x";
        let mut bench = Bench::new("pager", (30, 4), &[("text", text), ("name", "numbers")]);
        assert_eq!(bench.text(), "one\ntwo\nthree\nnumbers lines 1-3/7 42%");
        bench.keys("space");
        assert_eq!(bench.text(), "four\nfive\nsix\nnumbers lines 4-6/7 85%");
        bench.keys("G");
        assert_eq!(
            bench.text(),
            "five\nsix\nseven 漢 x\nnumbers lines 5-7/7 100%"
        );
        bench.keys("g / f o");
        assert_eq!(bench.text(), "one\ntwo\nthree\n/fo");
        assert_eq!(bench.cursor(), (3, 3));
        bench.keys("enter");
        assert!(bench.text().starts_with("four\n"));
        bench.keys("n");
        assert!(bench.text().ends_with("\nPattern not found"));
        bench.keys("g").resize(30, 9);
        assert_eq!(
            bench.text(),
            "one\ntwo\nthree\nfour\nfive\nsix\nseven 漢 x\n~\nnumbers lines 1-7/7 100%"
        );
    }
}
