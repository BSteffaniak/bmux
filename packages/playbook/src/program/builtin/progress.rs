//! `progress`: work scrolling past above a bar that stays on the last row, as
//! package managers show it. The rows above are the terminal's scroll region.
//!
//! Data: `total` items (100), `interval` per item in ms (100), `done` to jump
//! to an item, `fail` to fail with code 1 at an item. It exits with 0 when all
//! is done.

use std::collections::VecDeque;
use std::fmt::Write as _;

use crate::drive::keys::Key;
use crate::program::input::Event;
use crate::program::model::{Cx, End, Model};
use crate::program::step::ProgramSignal;

const DEFAULT_TOTAL: u64 = 100;
const DEFAULT_INTERVAL_MS: u64 = 100;

const NAMES: [&str; 8] = [
    "libalpha",
    "libbeta",
    "gammad",
    "delta-tools",
    "epsilon",
    "zeta-core",
    "eta-data",
    "theta",
];

#[derive(Debug, Default)]
pub struct Progress {
    done: u64,
    /// The last lines, to show again after a resize.
    lines: VecDeque<String>,
}

impl Progress {
    fn total(cx: &Cx) -> u64 {
        cx.number("total", DEFAULT_TOTAL).max(1)
    }

    fn schedule(cx: &mut Cx) {
        cx.wake = Some(cx.now + cx.number("interval", DEFAULT_INTERVAL_MS).max(1));
    }

    fn bar(&self, cx: &mut Cx) {
        let total = Self::total(cx);
        let percent = self.done * 100 / total;
        let numbers = format!(" {percent:>3}% {}/{total}", self.done);
        // The last column stays free, so that the row never wraps.
        let width = cx.cols.saturating_sub(numbers.len() + 3);
        let filled = usize::try_from(self.done).unwrap_or(0) * width
            / usize::try_from(total).unwrap_or(1).max(1);
        let mut row = format!("\x1b[{};1H\x1b[0;7m", cx.rows);
        // Writing to a string cannot fail.
        let _ = write!(row, "[{:<width$}]", "#".repeat(filled));
        row.push_str("\x1b[0m");
        if width > 0 {
            row.push_str(&numbers);
        }
        row.push_str("\x1b[K");
        cx.write(&row);
        Self::to_region(cx);
    }

    /// Put the cursor where the next line scrolls in from.
    fn to_region(cx: &mut Cx) {
        let row = format!("\x1b[{};1H", cx.rows.saturating_sub(1).max(1));
        cx.write(&row);
    }

    fn redraw(&mut self, cx: &mut Cx) {
        cx.write("\x1b[r\x1b[H\x1b[2J");
        if cx.rows > 2 {
            let region = format!("\x1b[1;{}r", cx.rows - 1);
            cx.write(&region);
        }
        Self::to_region(cx);
        let shown = cx.rows.saturating_sub(1);
        let lines = self
            .lines
            .iter()
            .skip(self.lines.len().saturating_sub(shown));
        let text = lines.fold(String::new(), |text, line| text + "\r\n" + line);
        cx.write(&text);
        self.bar(cx);
    }

    fn step(&mut self, cx: &mut Cx) {
        self.done += 1;
        let line = format!(
            "Unpacking {} ({}.{}.{})",
            cx.rng.pick(&NAMES),
            cx.rng.below(9),
            cx.rng.below(20),
            cx.rng.below(100)
        );
        // Long lines would wrap, and scroll by more than one row.
        let line = super::clip(&line, cx.cols.saturating_sub(1)).to_owned();
        cx.write("\r\n");
        cx.write(&line);
        self.lines.push_back(line);
        if self.lines.len() > 1000 {
            self.lines.pop_front();
        }
        if self.done == cx.number("fail", 0) {
            cx.end = Some(End::Exit(1));
        } else if self.done >= Self::total(cx) {
            cx.exit(0);
        }
        self.bar(cx);
    }
}

impl Model for Progress {
    fn start(&mut self, cx: &mut Cx) {
        cx.write("\x1b[?25l");
        self.redraw(cx);
        Self::schedule(cx);
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        if let Event::Key(press) = event
            && press.key == Key::Char('c')
            && press.mods.ctrl
        {
            cx.end = Some(End::Signal(ProgramSignal::Int));
        }
    }

    fn resized(&mut self, cx: &mut Cx) {
        self.redraw(cx);
    }

    fn tick(&mut self, cx: &mut Cx) {
        self.step(cx);
        Self::schedule(cx);
    }

    fn data_changed(&mut self, changed: &[String], cx: &mut Cx) {
        let target = cx.number("done", 0).min(Self::total(cx));
        if changed.iter().any(|key| key == "done") {
            while self.done < target && cx.end.is_none() {
                self.step(cx);
            }
        }
        if cx.end.is_none() {
            self.bar(cx);
        }
    }

    fn leave(&mut self, cx: &mut Cx) {
        let total = Self::total(cx);
        let text = format!(
            "\x1b[r\x1b[{};1H\x1b[K{} of {total} done\r\n\x1b[?25h",
            cx.rows, self.done
        );
        cx.write(&text);
    }
}

#[cfg(test)]
mod tests {
    use super::super::Bench;
    use crate::program::model::End;

    #[test]
    fn the_bar_stays_on_the_last_row_while_lines_scroll() {
        let mut bench = Bench::new("progress", (40, 5), &[("total", "10")]);
        let last = |bench: &Bench| bench.text().lines().last().unwrap().to_owned();
        assert_eq!(last(&bench), "[                           ]   0% 0/10");
        for size in [(40, 5), (60, 9), (24, 4)] {
            bench.resize(size.0, size.1).advance(200);
            let text = bench.text();
            assert_eq!(text.lines().count(), usize::from(size.1), "{text}");
            assert_eq!(text.matches('%').count(), 1, "{text}");
            assert!(last(&bench).contains('%'), "{text}");
        }
        assert!(last(&bench).ends_with(" 60% 6/10"));
        bench.data(&[("done", "9")]);
        assert!(last(&bench).ends_with(" 90% 9/10"));
        bench.advance(100);
        assert_eq!(bench.machine.end(), Some(End::Exit(0)));
        assert!(bench.text().ends_with("10 of 10 done"), "{}", bench.text());
    }

    #[test]
    fn it_can_fail_on_the_way() {
        let mut bench = Bench::new("progress", (40, 5), &[("fail", "3")]);
        bench.advance(1000);
        assert_eq!(bench.machine.end(), Some(End::Exit(1)));
    }
}
