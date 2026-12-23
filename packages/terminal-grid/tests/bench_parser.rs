//! Terminal parser throughput into a 200 x 60 grid, for `scripts/bench-kernels.sh`.
//!
//! `BMUX_BENCH_ONLY=NAME` (part of a stream's name) measures the matching streams only.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::fmt::Write as _;
use std::hint::black_box;

use bmux_bench::instructions::{CycleCounter, InstructionCounter};
use bmux_cpu_dispatch::testing::{report_header, report_throughput};
use bmux_terminal_grid::{GridLimits, TerminalGridStream, TerminalProtocolTracker};

const BYTES: usize = 4 << 20;
/// One PTY read.
const READ: usize = 4096;
const LIMITS: GridLimits = GridLimits {
    scrollback_rows: 1000,
};

/// `line` over and over, ended by newlines, about [`BYTES`] long.
fn stream(line: &str) -> Vec<u8> {
    repeated(&format!("{line}\r\n"))
}

/// `text` over and over, about [`BYTES`] long.
fn repeated(text: &str) -> Vec<u8> {
    text.repeat(BYTES / text.len()).into_bytes()
}

/// `line` on each row of the screen in turn, placed by cursor addressing: nothing scrolls.
fn repaint(line: &str) -> Vec<u8> {
    let mut frame = String::new();
    for row in 1..=60 {
        write!(frame, "\x1b[{row};1H{line}\x1b[K").unwrap();
    }
    repeated(&frame)
}

/// What a full-screen program writes when little of its screen changed: short runs, each after a
/// cursor move and a new style.
fn sparse_updates() -> Vec<u8> {
    let mut frame = String::from("\x1b[?2026h");
    for index in 0..240 {
        let (row, col, color) = (index % 60 + 1, index * 37 % 190 + 1, index % 256);
        write!(
            frame,
            "\x1b[{row};{col}H\x1b[38;5;{color};1m{index:03}\x1b[0m"
        )
        .unwrap();
    }
    frame.push_str("\x1b[?2026l");
    repeated(&frame)
}

/// A stream's name, its bytes and what reads them.
type Work = (&'static str, Vec<u8>, fn(&[u8]));

fn grid(bytes: &[u8]) {
    let mut grid = TerminalGridStream::new(200, 60, LIMITS).unwrap();
    for chunk in bytes.chunks(READ) {
        grid.process(black_box(chunk));
    }
    black_box(&grid);
}

/// The attach client's protocol tracker: it follows modes and skips text.
fn tracker(bytes: &[u8]) {
    let mut tracker = TerminalProtocolTracker::new();
    for chunk in bytes.chunks(READ) {
        black_box(tracker.process(black_box(chunk)));
    }
}

/// Instructions and cycles per byte of `work`, the fewest of several runs, where the platform
/// counts them. Load on the machine changes the instructions hardly and the cycles little.
#[allow(clippy::cast_precision_loss)] // Rates for people.
fn per_byte(bytes: usize, work: impl Fn()) -> Option<(f64, f64)> {
    let (instructions, cycles) = (InstructionCounter::new()?, CycleCounter::new()?);
    let fewest = (0..15).fold((u64::MAX, u64::MAX), |fewest, _| {
        let before = (instructions.read(), cycles.read());
        work();
        let after = (instructions.read(), cycles.read());
        (
            fewest.0.min(after.0 - before.0),
            fewest.1.min(after.1 - before.1),
        )
    });
    Some((
        fewest.0 as f64 / bytes as f64,
        fewest.1 as f64 / bytes as f64,
    ))
}

#[test]
#[ignore = "benchmark"]
fn bench_kernels() {
    let words = "the quick brown fox jumps over the lazy dog 0123456789 ".repeat(4);
    let colored =
        "\x1b[38;5;110mlet\x1b[0m \x1b[1mvalue\x1b[22m = \x1b[38;2;200;120;40m42\x1b[0m; "
            .repeat(6);
    let boxes = "│ ├── ─┼─ └┘ ".repeat(14);
    let cjk = "端末の描画性能を測定する".repeat(8);
    let accents = "déjà vu à l'été, naïve façade ".repeat(6);
    let work: [Work; 13] = [
        ("ASCII text", stream(&words[..190]), grid),
        (
            "ASCII text, short lines",
            stream("ok 0123 a::b::c passed"),
            grid,
        ),
        ("ASCII text with a style per word", stream(&colored), grid),
        ("box drawing", stream(&boxes), grid),
        ("CJK text", stream(&cjk), grid),
        ("Latin text with accents", stream(&accents), grid),
        (
            "emoji and combining marks",
            stream(&"ok 👩‍💻 e\u{301}a\u{308} 🇳🇱 ❤️ 👍🏽 done ".repeat(6)),
            grid,
        ),
        ("ASCII text repainted", repaint(&words[..190]), grid),
        ("box drawing repainted", repaint(&boxes), grid),
        ("CJK text repainted", repaint(&cjk), grid),
        ("cursor moves and styles", sparse_updates(), grid),
        ("ASCII text", stream(&words[..190]), tracker),
        ("cursor moves and styles", sparse_updates(), tracker),
    ];
    let only = std::env::var("BMUX_BENCH_ONLY").unwrap_or_default();
    let work: Vec<_> = work
        .iter()
        .enumerate()
        .map(|(index, (name, bytes, run))| {
            let reader = if index < 11 { "grid" } else { "tracker" };
            (format!("VT parser and {reader}, {name}"), bytes, run)
        })
        .filter(|(name, ..)| name.contains(&only))
        .collect();
    report_header();
    for (name, bytes, run) in &work {
        report_throughput(name, bytes.len(), || run(bytes));
    }
    println!("\n| stream | instructions per byte | cycles per byte |\n| --- | ---: | ---: |");
    for (name, bytes, run) in &work {
        if let Some((instructions, cycles)) = per_byte(bytes.len(), || run(bytes)) {
            println!("| {name} | {instructions:.2} | {cycles:.2} |");
        }
    }
}
