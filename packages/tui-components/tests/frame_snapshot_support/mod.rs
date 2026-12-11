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

use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui::picture::cache::{PictureCache, PictureCacheConfig};
use bmux_tui::snapshot::{check_picture_replay, check_snapshot, frame_snapshot, track_writes};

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
/// every one of several frames painted with a picture cache lent to them (drawing from it, and
/// verifying instead), and that no revision is caught incomplete.
pub fn check_cached(
    name: &str,
    width: u16,
    height: u16,
    mut paint: impl FnMut(&mut PaintCx<'_, '_>),
) {
    let area = Rect::new(0, 0, width, height);
    let snapshot = |cache: Option<&mut Box<PictureCache>>,
                    paint: &mut dyn FnMut(&mut PaintCx<'_, '_>)| {
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        track_writes(&mut frame);
        if let Some(cache) = cache {
            frame.lend_picture_cache(std::mem::take(cache));
            paint(&mut PaintCx::new(&mut frame));
            *cache = frame.take_picture_cache().expect("the cache comes back");
        } else {
            paint(&mut PaintCx::new(&mut frame));
        }
        frame_snapshot(&frame)
    };
    let expected = snapshot(None, &mut paint);
    for verify in [false, true] {
        let mut cache = Box::new(PictureCache::with_config(PictureCacheConfig {
            verify,
            ..PictureCacheConfig::DEFAULT
        }));
        for index in 0..6 {
            let cached = snapshot(Some(&mut cache), &mut paint);
            assert!(
                cached == expected,
                "{name}: frame {index} painted with a picture cache (verify {verify}) differs:\n{cached}\n--- expected\n{expected}"
            );
        }
        let stats = cache.stats();
        assert_eq!(stats.revision_mismatches, 0, "{name} (verify {verify}): {stats:?}");
    }
}
