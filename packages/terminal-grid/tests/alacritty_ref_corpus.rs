//! Replay corpus of real-world PTY recordings vendored from Alacritty's
//! `alacritty_terminal/tests/ref/` suite (Apache-2.0).
//!
//! Replays every recorded PTY session (`vim`, `tmux`, `vttest`, `zsh`, `fish`,
//! `htop`, colored underlines, zero-width/CJK, etc.) at its recorded terminal
//! geometry through `TerminalGridStream`:
//! - Whole-chunk vs 7-byte fragmented streaming equivalence
//! - Cursor/bounds invariants, snapshot hydration, and repaint generation
//! - Mid-replay resize/reflow stress

use bmux_terminal_grid::{
    GridLimits, TerminalGridStream, TerminalProtocolTracker, full_screen_repaint_bytes,
    visible_text,
};
use serde::Deserialize;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Deserialize)]
struct AlacrittySize {
    columns: u16,
    screen_lines: u16,
}

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("corpus")
        .join("alacritty-ref")
}

#[test]
fn alacritty_ref_recordings_replay_consistently_and_preserve_invariants() {
    let dir = corpus_dir();
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("read alacritty-ref corpus directory")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            path.is_dir().then_some(path)
        })
        .collect();
    entries.sort();
    assert!(
        entries.len() >= 40,
        "expected >=40 vendored Alacritty ref recordings, found {}",
        entries.len()
    );

    let limits = GridLimits {
        scrollback_rows: 2_000,
    };

    for case_dir in entries {
        let name = case_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        let size_raw = fs::read_to_string(case_dir.join("size.json"))
            .unwrap_or_else(|e| panic!("{name}: read size.json: {e}"));
        let size: AlacrittySize = serde_json::from_str(&size_raw)
            .unwrap_or_else(|e| panic!("{name}: parse size.json: {e}"));
        let recording = fs::read(case_dir.join("alacritty.recording"))
            .unwrap_or_else(|e| panic!("{name}: read alacritty.recording: {e}"));

        let cols = size.columns.max(1);
        let rows = size.screen_lines.max(1);

        let mut whole = TerminalGridStream::new(cols, rows, limits).expect("valid size");
        let mut tracker = TerminalProtocolTracker::new();
        whole.process(&recording);
        let _ = tracker.process(&recording);

        let mut fragmented = TerminalGridStream::new(cols, rows, limits).expect("valid size");
        for chunk in recording.chunks(7) {
            fragmented.process(chunk);
        }

        let whole_grid = whole.grid_mut();
        let frag_grid = fragmented.grid_mut();

        let height = whole_grid.height();
        assert_eq!(
            visible_text(whole_grid, 0, height),
            visible_text(frag_grid, 0, height),
            "{name}: 7-byte fragmentation diverged from whole-chunk replay"
        );
        assert_eq!(
            whole_grid.cursor(),
            frag_grid.cursor(),
            "{name}: cursor diverged under fragmentation"
        );
        assert!(
            whole_grid.cursor().col <= whole_grid.width()
                && whole_grid.cursor().row < whole_grid.height(),
            "{name}: cursor {:?} out of bounds {}x{}",
            whole_grid.cursor(),
            whole_grid.width(),
            whole_grid.height()
        );

        let _ = full_screen_repaint_bytes(whole_grid);
        let snap = whole.snapshot(0, height);
        let _hydrated = TerminalGridStream::from_snapshot(&snap, limits)
            .unwrap_or_else(|e| panic!("{name}: snapshot hydration failed: {e}"));

        // Exercise reflow on every real-world recording.
        whole
            .resize(cols.saturating_sub(15).max(10), rows)
            .expect("narrow resize");
        whole.resize(cols, rows).expect("restore resize");
    }
}
