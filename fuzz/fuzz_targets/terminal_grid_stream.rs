#![no_main]

use bmux_terminal_grid::{GridLimits, TerminalGridStream, TerminalProtocolTracker};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    let cols = u16::from(data[0] % 120) + 1;
    let rows = u16::from(data[1] % 40) + 1;
    let payload = &data[2..];

    let Ok(mut stream) = TerminalGridStream::new(
        cols,
        rows,
        GridLimits {
            scrollback_rows: 128,
        },
    ) else {
        return;
    };
    let mut tracker = TerminalProtocolTracker::new();
    stream.process(payload);
    let _ = tracker.process(payload);
});
