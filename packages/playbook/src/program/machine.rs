//! A program with its clock and its output: everything about it that is the
//! same in every run. Nothing here waits, reads a clock or knows a terminal.

use std::collections::{BTreeMap, VecDeque};

use super::input::Event;
use super::model::{Cx, End, Model};
use super::step::ProgramSignal;

/// A part of the way through time ends after so much output, or so many things
/// that happened.
const PART_BYTES: usize = 64 * 1024;
const PART_EVENTS: usize = 1024;
/// Where a program's clock stops, so that a wait never overflows it.
const LAST_MOMENT: u64 = u64::MAX / 2;

/// Output of a slow program: a piece of so many bytes every so many
/// milliseconds.
#[derive(Debug, Clone, Copy)]
struct Slow {
    ms: u64,
    bytes: usize,
}

pub struct Machine {
    model: Box<dyn Model>,
    cx: Cx,
    started: bool,
    slow: Option<Slow>,
    /// Output that is not due yet, and when it is.
    held: VecDeque<(u64, Vec<u8>)>,
    ready: Vec<u8>,
    left: bool,
}

impl Machine {
    pub fn new(
        model: Box<dyn Model>,
        clock_ms: u64,
        seed: u64,
        data: BTreeMap<String, String>,
    ) -> Self {
        Self {
            model,
            cx: Cx::new(clock_ms, seed, data),
            started: false,
            slow: None,
            held: VecDeque::new(),
            ready: Vec::new(),
            left: false,
        }
    }

    /// The output that is due, once.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.ready)
    }

    /// How the program ended, if it did.
    pub const fn end(&self) -> Option<End> {
        self.cx.end
    }

    /// When the program has something to do next, on its clock.
    pub fn next_due(&self) -> Option<u64> {
        let output = self.held.front().map(|(due, _)| *due);
        match (self.cx.wake, output) {
            (Some(wake), Some(output)) => Some(wake.min(output)),
            (wake, output) => wake.or(output),
        }
    }

    /// Show the first screen, unless it was shown.
    pub fn start(&mut self) {
        if !self.started {
            self.started = true;
            self.call(|model, cx| model.start(cx));
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let size = (usize::from(cols), usize::from(rows));
        if size == (self.cx.cols, self.cx.rows) {
            return;
        }
        (self.cx.cols, self.cx.rows) = size;
        self.call(|model, cx| model.resized(cx));
    }

    pub fn input(&mut self, event: Event) {
        self.call(|model, cx| model.input(event, cx));
    }

    pub fn signal(&mut self, signal: ProgramSignal) {
        self.call(|model, cx| model.signal(signal, cx));
    }

    /// Change values; an empty one takes a value away.
    pub fn set_data(&mut self, values: BTreeMap<String, String>) {
        let changed = values.keys().cloned().collect::<Vec<_>>();
        for (key, value) in values {
            if value.is_empty() {
                self.cx.data.remove(&key);
            } else {
                self.cx.data.insert(key, value);
            }
        }
        self.call(|model, cx| model.data_changed(&changed, cx));
    }

    pub fn exit(&mut self, code: i32) {
        self.call(|_, cx| cx.exit(code));
    }

    /// Write slowly from now on; 0 ms is at once again.
    pub fn set_slow(&mut self, ms: u64, bytes: usize) {
        self.slow = (ms > 0).then_some(Slow { ms, bytes });
        if self.slow.is_none() {
            self.release_all();
        }
    }

    /// The time on the program's clock.
    pub const fn now(&self) -> u64 {
        self.cx.now
    }

    /// Let `ms` pass, however much happens.
    #[cfg(test)]
    pub fn advance(&mut self, ms: u64) {
        let until = self.cx.now.saturating_add(ms);
        while !self.advance_part(until) {}
    }

    /// Let time pass until `until`, in the order in which things become due.
    /// False when only a part of it passed: take the output and go on.
    pub fn advance_part(&mut self, until: u64) -> bool {
        let until = until.min(LAST_MOMENT);
        let (before, mut events) = (self.ready.len(), 0);
        while self.cx.end.is_none()
            && let Some(due) = self.next_due().filter(|due| *due <= until)
        {
            if events == PART_EVENTS || self.ready.len() - before >= PART_BYTES {
                return false;
            }
            events += 1;
            self.cx.now = self.cx.now.max(due);
            if self.held.front().is_some_and(|(at, _)| *at <= due) {
                if let Some((_, piece)) = self.held.pop_front() {
                    self.ready.extend(piece);
                }
            } else {
                self.cx.wake = None;
                self.call(|model, cx| model.tick(cx));
                // A program that never lets time pass would never return.
                self.cx.wake = self.cx.wake.map(|wake| wake.max(self.cx.now + 1));
            }
        }
        self.cx.now = self.cx.now.max(until);
        true
    }

    fn call(&mut self, call: impl FnOnce(&mut dyn Model, &mut Cx)) {
        // Before its start a program is only given its surroundings.
        if !self.started || self.left {
            return;
        }
        call(self.model.as_mut(), &mut self.cx);
        if self.cx.end.is_some() {
            self.left = true;
            self.model.leave(&mut self.cx);
        }
        let output = self.cx.take_output();
        match self.slow {
            Some(slow) => {
                let mut due = self.held.back().map_or(self.cx.now, |(due, _)| *due);
                for piece in pieces(&output, slow.bytes) {
                    due = due.saturating_add(slow.ms);
                    self.held.push_back((due, piece.to_vec()));
                }
            }
            None => self.ready.extend(output),
        }
        if self.left {
            // What it wrote goes out before a program is gone, however slow.
            self.release_all();
        }
    }

    fn release_all(&mut self) {
        for (_, piece) in self.held.drain(..) {
            self.ready.extend(piece);
        }
    }
}

/// Cut output into pieces of about `size` bytes, never within a character or an
/// escape sequence: a terminal must not see one cut short when time stops.
fn pieces(output: &[u8], size: usize) -> Vec<&[u8]> {
    let (mut pieces, mut start, mut at) = (Vec::new(), 0, 0);
    while at < output.len() {
        at += unit(&output[at..]);
        if at - start >= size || at == output.len() {
            pieces.push(&output[start..at]);
            start = at;
        }
    }
    pieces
}

/// The length of the character or escape sequence that `bytes` starts with.
fn unit(bytes: &[u8]) -> usize {
    let after = |found: Option<usize>| found.map_or(bytes.len(), |at| at + 1);
    match bytes {
        [0x1b, b'[', rest @ ..] => {
            2 + rest
                .iter()
                .position(|byte| (0x40..=0x7e).contains(byte))
                .map_or(rest.len(), |at| at + 1)
        }
        // Strings (OSC, DCS, APC) end with ST, which ends with a backslash.
        [0x1b, b']' | b'P' | b'_', ..] => after(
            bytes
                .windows(2)
                .position(|pair| pair == b"\x1b\\")
                .map(|at| at + 1),
        ),
        [0x1b, ..] => bytes.len().min(2),
        _ => after(bytes.iter().skip(1).position(|byte| byte & 0xc0 != 0x80)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes what happens to it.
    struct Diary;

    impl Model for Diary {
        fn start(&mut self, cx: &mut Cx) {
            cx.wake = Some(cx.now + 100);
            cx.write("start ");
        }
        fn input(&mut self, _event: Event, cx: &mut Cx) {
            cx.write("input ");
        }
        fn resized(&mut self, cx: &mut Cx) {
            let text = format!("{}x{} ", cx.cols, cx.rows);
            cx.write(&text);
        }
        fn tick(&mut self, cx: &mut Cx) {
            let text = format!("tick{} ", cx.now);
            cx.write(&text);
            cx.wake = Some(cx.now + 100);
        }
        fn data_changed(&mut self, changed: &[String], cx: &mut Cx) {
            cx.write(&changed.join(","));
        }
        fn leave(&mut self, cx: &mut Cx) {
            cx.write("leave");
        }
    }

    fn machine() -> Machine {
        let mut machine = Machine::new(Box::new(Diary), 0, 0, BTreeMap::new());
        machine.resize(8, 2);
        machine.start();
        assert_eq!(machine.take_output(), b"start ");
        machine
    }

    #[test]
    fn time_passes_in_steps_or_at_once_alike() {
        let mut at_once = machine();
        at_once.advance(350);
        let mut in_steps = machine();
        for _ in 0..35 {
            in_steps.advance(10);
        }
        let output = at_once.take_output();
        assert_eq!(output, b"tick100 tick200 tick300 ");
        assert_eq!(in_steps.take_output(), output);
    }

    #[test]
    fn a_long_time_passes_in_parts_of_bounded_output() {
        let mut machine = machine();
        let (mut parts, mut output) = (0, Vec::new());
        while !machine.advance_part(1_000_000) {
            let part = machine.take_output();
            assert!(part.len() < PART_BYTES + 100, "{}", part.len());
            output.extend(part);
            parts += 1;
        }
        output.extend(machine.take_output());
        assert!(parts > 1, "{parts}");
        let mut at_once = self::machine();
        at_once.advance(1_000_000);
        assert_eq!(output, at_once.take_output());
        // A clock at its end still takes waits.
        machine.cx.wake = None;
        assert!(machine.advance_part(u64::MAX));
        assert_eq!(machine.now(), LAST_MOMENT);
    }

    #[test]
    fn slow_output_comes_as_time_passes_and_all_of_it_before_the_end() {
        let mut machine = machine();
        machine.set_slow(10, 2);
        machine.resize(9, 3);
        assert_eq!(machine.take_output(), b"");
        machine.advance(10);
        assert_eq!(machine.take_output(), b"9x");
        machine.advance(10);
        assert_eq!(machine.take_output(), b"3 ");
        machine.resize(10, 3);
        machine.exit(4);
        assert_eq!(machine.take_output(), b"10x3 leave");
        assert_eq!(machine.end(), Some(End::Exit(4)));
        machine.advance(1000);
        assert_eq!(machine.take_output(), b"");
    }

    #[test]
    fn being_fast_again_releases_what_was_held() {
        let mut machine = machine();
        machine.set_slow(10, 1);
        machine.set_data([("a".to_owned(), "1".to_owned())].into());
        machine.set_slow(0, 1);
        assert_eq!(machine.take_output(), b"a");
    }

    #[test]
    fn pieces_never_cut_characters_or_sequences() {
        let output = "a漢\x1b[1;31mb\x1b]0;title\x1b\\c\x1b_Ga=T;AAAA\x1b\\\x1b7d".as_bytes();
        let cut = pieces(output, 1);
        let texts = cut
            .iter()
            .map(|piece| std::str::from_utf8(piece).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            texts,
            [
                "a",
                "漢",
                "\x1b[1;31m",
                "b",
                "\x1b]0;title\x1b\\",
                "c",
                "\x1b_Ga=T;AAAA\x1b\\",
                "\x1b7",
                "d"
            ]
        );
        assert_eq!(pieces(output, 7).concat(), output);
    }
}
