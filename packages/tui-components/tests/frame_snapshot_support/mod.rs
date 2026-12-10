//! Full-frame snapshots of component scenes, committed under `tests/frame_snapshots/`.
//!
//! Each scene's snapshot ([`bmux_tui::snapshot::frame_snapshot`]) records every cell, every
//! metadata channel, and the write tracking its paint produced. Tests fail on any difference;
//! run them with `BMUX_UPDATE_FRAME_SNAPSHOTS=1` to rewrite the files after an intended change.

use std::path::Path;

use bmux_tui::frame::Frame;
use bmux_tui::snapshot::{check_snapshot, frame_snapshot};

/// Check `frame` against `tests/frame_snapshots/{name}.snap`.
pub fn check(name: &str, frame: &Frame<'_>) {
    check_text(name, &frame_snapshot(frame));
}

/// Check `snapshot` against `tests/frame_snapshots/{name}.snap`.
pub fn check_text(name: &str, snapshot: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/frame_snapshots")
        .join(format!("{name}.snap"));
    check_snapshot(&path, snapshot);
}
