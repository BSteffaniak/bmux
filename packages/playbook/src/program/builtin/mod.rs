//! The programs bmux brings along for playbooks.

mod editor;
mod log;
mod pager;
mod processes;
mod progress;
mod prompt;
mod showcase;

use super::model::{Cx, FullScreen, Model};
use super::step::WallClock;

/// The program of this name (one of `BUILTIN_PROGRAMS`).
pub fn model(name: &str) -> Option<Box<dyn Model>> {
    Some(match name {
        "editor" => Box::new(FullScreen::new(editor::Editor::default())),
        "log" => Box::new(log::Log::default()),
        "pager" => Box::new(FullScreen::new(pager::Pager::default())),
        "processes" => Box::new(FullScreen::new(processes::Processes::default())),
        "progress" => Box::new(progress::Progress::default()),
        "prompt" => Box::new(prompt::Prompt::default()),
        "showcase" => Box::new(FullScreen::new(showcase::Showcase::default())),
        _ => return None,
    })
}

/// `HH:MM:SS` on the program's clock.
fn time_of_day(cx: &Cx) -> String {
    let clock = WallClock::at(cx.now);
    format!("{:02}:{:02}:{:02}", clock.hour, clock.minute, clock.second)
}

/// As much of `text` as fits into `width` columns.
fn clip(text: &str, width: usize) -> &str {
    let (mut used, mut end) = (0, 0);
    for grapheme in bmux_cell_geometry::graphemes(text) {
        used += bmux_cell_geometry::grapheme_width(grapheme);
        if used > width {
            break;
        }
        end += grapheme.len();
    }
    &text[..end]
}

/// The first row to show so that `selected` is on a page of `height` rows that
/// showed `top` before.
fn scroll_to(top: usize, selected: usize, height: usize) -> usize {
    let height = height.max(1);
    if selected < top {
        selected
    } else {
        top.max((selected + 1).saturating_sub(height))
    }
}

#[cfg(test)]
use tests::Bench;

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::drive::keys::parse_key;
    use crate::program::input::{Decoded, Decoder, Event};
    use crate::program::machine::Machine;
    use crate::program::model::End;
    use crate::program::step::{BUILTIN_PROGRAMS, DEFAULT_CLOCK_MS, ProgramSignal};

    /// A program on a terminal of its own.
    pub struct Bench {
        pub machine: Machine,
        grid: bmux_terminal_grid::TerminalGridStream,
        rows: u16,
        pub written: Vec<u8>,
    }

    impl Bench {
        pub fn new(name: &str, (cols, rows): (u16, u16), data: &[(&str, &str)]) -> Self {
            Self::of(model(name).unwrap(), (cols, rows), data)
        }

        pub fn of(model: Box<dyn Model>, (cols, rows): (u16, u16), data: &[(&str, &str)]) -> Self {
            let mut machine = Machine::new(model, DEFAULT_CLOCK_MS, 1, values(data));
            machine.resize(cols, rows);
            machine.start();
            let limits = bmux_terminal_grid::GridLimits::default();
            let mut bench = Self {
                machine,
                grid: bmux_terminal_grid::TerminalGridStream::new(cols, rows, limits).unwrap(),
                rows,
                written: Vec::new(),
            };
            bench.show();
            bench
        }

        fn show(&mut self) {
            let output = self.machine.take_output();
            self.grid.process(&output);
            self.written.extend(output);
        }

        pub fn keys(&mut self, keys: &str) -> &mut Self {
            for key in keys.split_whitespace() {
                self.machine.input(Event::Key(parse_key(key).unwrap()));
            }
            self.show();
            self
        }

        pub fn send(&mut self, bytes: &str) -> &mut Self {
            let mut decoder = Decoder::default();
            decoder.push(bytes.as_bytes());
            for decoded in decoder.take(true) {
                if let Decoded::Event(event) = decoded {
                    self.machine.input(event);
                }
            }
            self.show();
            self
        }

        pub fn advance(&mut self, ms: u64) -> &mut Self {
            self.machine.advance(ms);
            self.show();
            self
        }

        pub fn data(&mut self, data: &[(&str, &str)]) -> &mut Self {
            self.machine.set_data(values(data));
            self.show();
            self
        }

        pub fn resize(&mut self, cols: u16, rows: u16) -> &mut Self {
            self.grid.resize(cols, rows).unwrap();
            self.rows = rows;
            self.machine.resize(cols, rows);
            self.show();
            self
        }

        pub fn text(&self) -> String {
            crate::terminal_input::terminal_grid_to_text(self.grid.grid(), usize::from(self.rows))
                .trim_end()
                .to_owned()
        }

        pub fn cursor(&self) -> (usize, usize) {
            let cursor = self.grid.grid().cursor();
            (cursor.row, cursor.col)
        }
    }

    pub fn values(data: &[(&str, &str)]) -> BTreeMap<String, String> {
        data.iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// Keys, text, mouse, time and sizes that every program must survive.
    fn exercise(name: &str) -> Bench {
        let mut bench = Bench::new(name, (80, 24), &[]);
        bench.advance(1500).keys("down down pgdn up a / b enter");
        bench.send("\x1b[<0;5;8M\x1b[<0;5;8m\x1b[<65;5;8M\x1b[200~wide 漢字\npaste\x1b[201~");
        for (cols, rows) in [(20, 5), (1, 1), (200, 60), (10, 2), (80, 24)] {
            bench.resize(cols, rows).advance(700).keys("down x end");
        }
        bench
    }

    #[test]
    fn every_listed_program_exists_and_writes_the_same_bytes_twice() {
        for name in BUILTIN_PROGRAMS {
            let first = exercise(name);
            assert!(!first.written.is_empty(), "{name}");
            assert_eq!(first.written, exercise(name).written, "{name}");
        }
        assert!(model("htop").is_none());
    }

    #[test]
    fn a_signal_ends_every_program_and_gives_the_screen_back() {
        for name in BUILTIN_PROGRAMS {
            let mut bench = Bench::new(name, (80, 24), &[]);
            bench.machine.signal(ProgramSignal::Term);
            assert_eq!(
                bench.machine.end(),
                Some(End::Signal(ProgramSignal::Term)),
                "{name}"
            );
            bench.show();
            let snapshot = bench.grid.snapshot(0, 24);
            assert_ne!(snapshot.mode, "alternate", "{name}");
            assert!(snapshot.cursor.visible, "{name}");
        }
    }

    #[test]
    fn scrolling_keeps_the_selection_on_the_page() {
        assert_eq!(scroll_to(0, 4, 5), 0);
        assert_eq!(scroll_to(0, 5, 5), 1);
        assert_eq!(scroll_to(3, 1, 5), 1);
        assert_eq!(scroll_to(0, 9, 0), 9);
        assert_eq!(clip("漢字ab", 3), "漢");
    }
}
