//! Differential oracle for bmux's viewport recovery against `@xterm/headless`.
//!
//! For every scenario in `tools/oracle-vectors/screen.toml`, xterm.js fed the
//! scenario's bytes is the reference. The candidates are the production
//! recovery paths: `full_screen_repaint_bytes` of the live grid (the baseline
//! recordings and display captures write), and the same repaint after a
//! `GridSnapshot` -> `TerminalGridStream::from_snapshot` round trip. The tail
//! is then fed to both terminals, so the recovered cursor and styles must
//! keep later output landing in the same place.

use bmux_terminal_grid::{GridLimits, TerminalGridStream, full_screen_repaint_bytes};
use bmux_test_support::oracle::{Backend, Scenario, load_scenarios};
use bmux_test_support::xterm_oracle::{self, OracleVector, Unrestored};

/// What a repaint does not carry: it is a picture of the viewport, so it
/// neither switches the host to the alternate buffer nor sets any mode.
const REPAINT_UNRESTORED: [Unrestored; 2] = [Unrestored::Modes, Unrestored::BufferType];

fn live_stream(scenario: &Scenario, limits: GridLimits) -> TerminalGridStream {
    let mut stream =
        TerminalGridStream::new(scenario.cols, scenario.rows, limits).expect("valid dimensions");
    for chunk in scenario.input_chunks() {
        stream.process(chunk);
    }
    if let Some(size) = scenario.resize {
        stream.resize(size.cols, size.rows).expect("valid resize");
    }
    stream
}

#[test]
#[ignore = "needs node + npm ci in tools/xterm-oracle; run with --run-ignored only"]
fn viewport_repaint_and_snapshot_hydration_recover_what_xterm_shows() {
    let limits = GridLimits::default();
    let mut vectors = Vec::new();
    for scenario in load_scenarios::<Scenario>("screen.toml") {
        let stream = live_stream(&scenario, limits);
        let snapshot = stream.snapshot(0, usize::from(scenario.final_size().rows));
        let hydrated =
            TerminalGridStream::from_snapshot(&snapshot, limits).expect("hydrate from snapshot");
        for (path, grid) in [
            ("repaint", stream.grid()),
            ("snapshot_repaint", hydrated.grid()),
        ] {
            vectors.push(OracleVector {
                name: format!("{}_{path}", scenario.name),
                cols: scenario.cols,
                rows: scenario.rows,
                scrollback: limits.scrollback_rows,
                initial: scenario.input.0.clone(),
                resize: scenario.resize.map(|size| [size.cols, size.rows]),
                keyframe: full_screen_repaint_bytes(grid),
                tail: scenario.tail.0.clone(),
                unrestored: REPAINT_UNRESTORED.to_vec(),
                expected_divergence: scenario
                    .expected_divergence(Backend::Xterm)
                    .map(str::to_owned),
            });
        }
    }
    xterm_oracle::run(&vectors);
}
