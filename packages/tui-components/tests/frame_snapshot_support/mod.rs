//! Full-frame snapshots of component scenes, committed under `tests/frame_snapshots/`.
//!
//! Each scene's snapshot ([`bmux_tui::snapshot::frame_snapshot`]) records every cell, every
//! metadata channel, and the write tracking its paint produced. Tests fail on any difference;
//! run them with `BMUX_UPDATE_FRAME_SNAPSHOTS=1` to rewrite the files after an intended change.
//!
//! Every scene is also checked against its picture ([`check_replay`]): recorded once and drawn
//! at several offsets, clips and backgrounds, the replay must snapshot exactly as the paint.
//! And every scene is painted through a frame's picture cache for several frames
//! ([`check_cached`]): each frame, whatever the cache drew, must snapshot exactly as the paint,
//! and no component's revision may be caught incomplete.

use std::path::Path;

use bmux_tui::frame::Frame;
use bmux_tui::geometry::Size;
use bmux_tui::paint::PaintCx;
use bmux_tui::snapshot::{
    check_picture_cache, check_picture_replay, check_snapshot, frame_snapshot,
};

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

/// Check that the scene `paint` paints in a `width`x`height` area replays from a picture
/// exactly as it paints ([`check_picture_replay`]).
pub fn check_replay(
    name: &str,
    width: u16,
    height: u16,
    mut paint: impl FnMut(&mut PaintCx<'_, '_>),
) {
    check_cached(name, width, height, &mut paint);
    check_picture_replay(name, Size::new(width, height), paint);
}

/// Check that the scene `paint` paints the same frame, cells, metadata and write tracking, on
/// every one of several frames painted with a picture cache ([`check_picture_cache`]).
pub fn check_cached(name: &str, width: u16, height: u16, paint: impl FnMut(&mut PaintCx<'_, '_>)) {
    check_picture_cache(name, Size::new(width, height), paint);
}
