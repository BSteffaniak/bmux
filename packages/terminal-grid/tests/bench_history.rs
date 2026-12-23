//! What a pane's full history costs: memory, and the time of what reads or reflows it.
//!
//! `cargo test --release -p bmux_terminal_grid --test bench_history -- --ignored --nocapture`

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::hint::black_box;
use std::time::Instant;

use bmux_terminal_grid::{GridLimits, GridSnapshot, TerminalGridStream, content_text};

const WIDTH: u16 = 190;
const HEIGHT: u16 = 50;

/// The best of several runs of `work`, in milliseconds, each on what `setup` makes.
fn best<S, T>(mut setup: impl FnMut() -> S, mut work: impl FnMut(&mut S) -> T) -> f64 {
    (0..15)
        .map(|_| {
            let mut state = setup();
            let start = Instant::now();
            black_box(work(&mut state));
            start.elapsed().as_secs_f64() * 1000.0
        })
        .fold(f64::INFINITY, f64::min)
}

fn filled(line: &str) -> TerminalGridStream {
    let limits = GridLimits::default();
    let mut stream = TerminalGridStream::new(WIDTH, HEIGHT, limits).unwrap();
    for index in 0..limits.scrollback_rows + 200 {
        stream.process(format!("{index:06} {line}\r\n").as_bytes());
    }
    stream
}

#[allow(clippy::cast_precision_loss)] // Sizes for people.
#[test]
#[ignore = "benchmark"]
fn bench_history() {
    let words = "the quick brown fox jumps over the lazy dog ".repeat(5);
    let colored = "\x1b[32mok\x1b[0m \x1b[1mname\x1b[0m=value ".repeat(12);
    let every_cell = ["\x1b[31mx", "\x1b[32mx", "\x1b[33mx"].concat().repeat(61);
    let lines = [
        ("ASCII", words[..183].to_owned()),
        ("coloured", colored),
        (
            "CJK",
            "端末の描画性能を測定する".repeat(8)[..91 * 3].to_owned(),
        ),
        ("a style in every cell", format!("{every_cell}\x1b[0m")),
        ("a combining mark", format!("{}e\u{301}", &words[..182])),
    ];
    for (name, line) in lines {
        let stream = filled(&line);
        let grid = stream.grid();
        let copy = || grid.clone();
        println!("{name}: {} lines of history", grid.history_line_count());
        let report = |what: &str, ms: f64| println!("  {what:42} {ms:9.3} ms");
        println!(
            "  {:42} {:9.2} MiB",
            "held",
            grid.retained_capacity_bytes().unwrap() as f64 / f64::from(1 << 20)
        );
        report(
            "attach: snapshot of the screen",
            best(
                || (),
                |()| GridSnapshot::try_from_grid(grid, 0, usize::from(HEIGHT), 8 << 20).unwrap(),
            ),
        );
        let top = grid.max_scrollback_offset();
        report(
            "one window scrolled to the top",
            best(
                || (),
                |()| GridSnapshot::try_from_grid(grid, top, usize::from(HEIGHT), 8 << 20).unwrap(),
            ),
        );
        report(
            "resize to 120 columns",
            best(copy, |grid| grid.resize(120, HEIGHT).unwrap()),
        );
        report(
            "enter copy mode: capture",
            best(|| (), |()| grid.try_clone_charged(&mut (48 << 20)).unwrap()),
        );
        report(
            "read every line of a capture",
            best(
                || (),
                |()| {
                    let mut found = 0;
                    for line in 0..grid.history_line_count() {
                        let slice = grid
                            .history_slice(grid.revision(), line, 0, 4096, 1 << 20)
                            .unwrap();
                        found += usize::from(slice.cells.iter().any(|cell| cell.text() == "@"));
                    }
                    found
                },
            ),
        );
        report("text of everything", best(|| (), |()| content_text(grid)));
    }
}
