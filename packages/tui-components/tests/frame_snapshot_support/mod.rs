//! Full-frame snapshots of component scenes, committed under `tests/frame_snapshots/`.
//!
//! Each scene's snapshot ([`bmux_tui::snapshot::frame_snapshot`]) records every cell and every
//! metadata channel its paint produced. Tests fail on any difference; run them with
//! `BMUX_UPDATE_FRAME_SNAPSHOTS=1` to rewrite the files after an intended change.

use std::path::Path;

use bmux_tui::frame::Frame;
use bmux_tui::snapshot::{check_snapshot, frame_snapshot};

/// Check `frame` against `tests/frame_snapshots/{name}.snap`.
pub fn check(name: &str, frame: &Frame<'_>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/frame_snapshots")
        .join(format!("{name}.snap"));
    check_snapshot(&path, &frame_snapshot(frame));
}
