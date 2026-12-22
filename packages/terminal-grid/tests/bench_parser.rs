//! Terminal parser throughput into a 200 x 60 grid, for `scripts/bench-kernels.sh`.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::hint::black_box;

use bmux_cpu_dispatch::testing::{report_header, report_throughput};
use bmux_terminal_grid::{GridLimits, TerminalGridStream};

const BYTES: usize = 4 << 20;
/// One PTY read.
const READ: usize = 4096;

/// `line` over and over, ended by newlines, about [`BYTES`] long.
fn stream(line: &str) -> Vec<u8> {
    format!("{line}\r\n")
        .repeat(BYTES / (line.len() + 2))
        .into_bytes()
}

#[test]
#[ignore = "benchmark"]
fn bench_kernels() {
    let limits = GridLimits {
        scrollback_rows: 1000,
    };
    let words = "the quick brown fox jumps over the lazy dog 0123456789 ".repeat(4);
    let colored =
        "\x1b[38;5;110mlet\x1b[0m \x1b[1mvalue\x1b[22m = \x1b[38;2;200;120;40m42\x1b[0m; "
            .repeat(6);
    report_header();
    for (name, bytes) in [
        ("ASCII text", stream(&words[..190])),
        ("ASCII text with a style per word", stream(&colored)),
        ("box drawing", stream(&"│ ├── ─┼─ └┘ ".repeat(14))),
        ("CJK text", stream(&"端末の描画性能を測定する".repeat(8))),
        (
            "Latin text with accents",
            stream(&"déjà vu à l'été, naïve façade ".repeat(6)),
        ),
    ] {
        report_throughput(&format!("VT parser and grid, {name}"), bytes.len(), || {
            let mut grid = TerminalGridStream::new(200, 60, limits).unwrap();
            for chunk in bytes.chunks(READ) {
                grid.process(black_box(chunk));
            }
            black_box(&grid);
        });
    }
}
