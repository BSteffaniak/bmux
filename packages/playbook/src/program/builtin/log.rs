//! `log`: a stream of log lines on the main screen, as `tail -f` shows one.
//!
//! Data: `interval` between lines in ms (100), `count` of lines after which it
//! exits (0 for never), `line` to write a line of the playbook's now. Space
//! pauses, `q` quits and Ctrl-C interrupts.

use super::time_of_day;
use crate::drive::keys::Key;
use crate::program::input::Event;
use crate::program::model::{Cx, End, Model};
use crate::program::step::ProgramSignal;

const DEFAULT_INTERVAL_MS: u64 = 100;

const PARTS: [&str; 5] = ["http", "db", "cache", "worker", "auth"];
const MESSAGES: [&str; 8] = [
    "request finished",
    "connection accepted",
    "job queued",
    "cache miss",
    "session refreshed",
    "retry scheduled",
    "batch written",
    "slow query",
];

#[derive(Debug, Default)]
pub struct Log {
    written: u64,
    paused: bool,
}

impl Log {
    fn line(&mut self, cx: &mut Cx, text: Option<&str>) {
        let made_up;
        let (level, text) = if let Some(text) = text {
            ("\x1b[36mNOTE \x1b[0m", text)
        } else {
            let level = match cx.rng.below(10) {
                0 => "\x1b[31mERROR\x1b[0m",
                1 | 2 => "\x1b[33mWARN \x1b[0m",
                _ => "\x1b[32mINFO \x1b[0m",
            };
            made_up = format!(
                "{}: {} id={} ms={}",
                cx.rng.pick(&PARTS),
                cx.rng.pick(&MESSAGES),
                cx.rng.below(10_000),
                cx.rng.below(900),
            );
            (level, made_up.as_str())
        };
        let line = format!(
            "{}.{:03} {level} {text}\r\n",
            time_of_day(cx),
            cx.now % 1000
        );
        cx.write(&line);
        self.written += 1;
    }

    /// Exit once `count` lines are there, wherever they came from.
    fn end_if_complete(&self, cx: &mut Cx) {
        let count = cx.number("count", 0);
        if count > 0 && self.written >= count {
            cx.exit(0);
        }
    }

    fn schedule(&self, cx: &mut Cx) {
        let interval = cx.number("interval", DEFAULT_INTERVAL_MS).max(1);
        cx.wake = (!self.paused).then_some(cx.now + interval);
    }
}

impl Model for Log {
    fn start(&mut self, cx: &mut Cx) {
        cx.write("\x1b[H\x1b[2J");
        self.schedule(cx);
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        let Event::Key(press) = event else {
            return;
        };
        match press.key {
            Key::Char('c') if press.mods.ctrl => cx.end = Some(End::Signal(ProgramSignal::Int)),
            Key::Char('q') => cx.exit(0),
            Key::Space => {
                self.paused = !self.paused;
                self.schedule(cx);
            }
            _ => {}
        }
    }

    fn resized(&mut self, _cx: &mut Cx) {}

    fn tick(&mut self, cx: &mut Cx) {
        self.line(cx, None);
        self.schedule(cx);
        self.end_if_complete(cx);
    }

    fn data_changed(&mut self, changed: &[String], cx: &mut Cx) {
        if changed.iter().any(|key| key == "line")
            && let Some(line) = cx.text("line").map(str::to_owned)
        {
            self.line(cx, Some(&line));
        }
        if changed.iter().any(|key| key == "interval") {
            self.schedule(cx);
        }
        if changed.iter().any(|key| key == "line" || key == "count") {
            self.end_if_complete(cx);
        }
    }

    fn leave(&mut self, _cx: &mut Cx) {}
}

#[cfg(test)]
mod tests {
    use super::super::Bench;
    use crate::program::model::End;

    #[test]
    fn lines_come_with_time_stop_when_paused_and_end_after_the_count() {
        let mut bench = Bench::new("log", (70, 8), &[("interval", "250"), ("count", "4")]);
        assert_eq!(bench.text(), "");
        bench.advance(500).data(&[("line", "deploy 漢")]);
        let text = bench.text();
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].starts_with("12:00:00.250 "), "{text}");
        assert_eq!(lines[2], "12:00:00.500 NOTE  deploy 漢");
        bench.keys("space").advance(5000);
        assert_eq!(bench.text(), text);
        bench.keys("space").advance(250);
        assert_eq!(bench.machine.end(), Some(End::Exit(0)));
    }

    #[test]
    fn lines_of_the_playbook_count_too() {
        let mut bench = Bench::new("log", (70, 8), &[("count", "2")]);
        bench.advance(100).data(&[("line", "x")]);
        assert_eq!(bench.machine.end(), Some(End::Exit(0)));
        assert_eq!(bench.text().lines().count(), 2);

        // A count that is reached already ends it as well.
        let mut bench = Bench::new("log", (70, 8), &[]);
        bench.advance(300).data(&[("count", "2")]);
        assert_eq!(bench.machine.end(), Some(End::Exit(0)));
    }
}
