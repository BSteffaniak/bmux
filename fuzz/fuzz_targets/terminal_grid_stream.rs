//! PTY output through `TerminalGridStream` and `TerminalProtocolTracker`, in
//! chunks and with resizes the input chooses.
//!
//! Input: `[columns, rows, schedule, output...]`; `schedule` seeds the chunk
//! sizes and resizes.
#![no_main]

use bmux_terminal_grid::{GridLimits, TerminalGridStream, TerminalProtocolTracker};
use bmux_test_support::rng::XorShift64;
use libfuzzer_sys::fuzz_target;

const LIMITS: GridLimits = GridLimits {
    scrollback_rows: 128,
};
const MAX_COLUMNS: u8 = 120;
const MAX_ROWS: u8 = 40;
const MAX_CHUNK: usize = 64;
/// About one chunk in this many is followed by a resize.
const RESIZE_ONE_IN: u64 = 8;
/// The unfinished line above the screen is retained besides the limit.
const OPEN_HISTORY_LINES: usize = 1;

fn dimension(value: u8, max: u8) -> u16 {
    u16::from(value % max) + 1
}

fuzz_target!(|data: &[u8]| {
    let [columns, rows, schedule, output @ ..] = data else {
        return;
    };
    let mut rng = XorShift64::new(u64::from(*schedule));
    let mut stream = TerminalGridStream::new(
        dimension(*columns, MAX_COLUMNS),
        dimension(*rows, MAX_ROWS),
        LIMITS,
    )
    .expect("nonzero size");
    let mut tracker = TerminalProtocolTracker::new();

    let mut rest = output;
    while !rest.is_empty() {
        let (chunk, tail) = rest.split_at(rng.range(1, MAX_CHUNK + 1).min(rest.len()));
        stream.process(chunk);
        tracker.process(chunk);
        if rng.chance(1, RESIZE_ONE_IN) {
            let (columns, rows) = (rng.next_u8(), rng.next_u8());
            stream
                .resize(dimension(columns, MAX_COLUMNS), dimension(rows, MAX_ROWS))
                .expect("nonzero resize");
        }
        let grid = stream.grid();
        let cursor = grid.cursor();
        assert!(cursor.col <= grid.width() && cursor.row < grid.height());
        assert!(grid.history_line_count() <= LIMITS.scrollback_rows + OPEN_HISTORY_LINES);
        assert_eq!(grid.protocol_state(), tracker.protocol_state());
        rest = tail;
    }

    // Snapshots must hydrate. (They do not yet round-trip exactly: see the
    // ignored hydration test in packages/terminal-grid/tests/fuzz_grid_ansi.rs.)
    let snapshot = stream.snapshot(0, stream.grid().main_row_count());
    TerminalGridStream::from_snapshot(&snapshot, LIMITS).expect("snapshot hydrates");
});
