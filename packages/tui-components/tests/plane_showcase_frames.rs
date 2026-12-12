//! Frame snapshots of the `plane_showcase` example's key states: the whole plane framed, labels
//! (charts summarised as sparklines), reflowed widgets, thumbnails through a stand-in renderer,
//! a live table, and the same table after a click into it and a key.

mod frame_snapshot_support;

#[path = "../examples/plane_showcase/scene.rs"]
mod scene;

use std::time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::picture::{Picture, PictureReplayError, ReplayPath};
use bmux_tui::projection::Projection;
use bmux_tui_components::plane::{DetailLevel, ItemId, PlaneCamera, ThumbnailRenderer};

use scene::Showcase;

const AREA: Rect = Rect::new(0, 0, 100, 30);

/// Paint the showcase and check its frame against `tests/frame_snapshots/{name}.snap`.
fn check(showcase: &mut Showcase, name: &str) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), AREA);
    frame_snapshot_support::check(name, &frame);
}

/// Paint the showcase once (to lay it out) without checking anything.
fn paint(showcase: &mut Showcase) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), AREA);
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyStroke::simple(code))
}

/// Draws a picture at the projection's offset, unscaled: a stand-in for the resampler.
struct Unscaled;

impl ThumbnailRenderer for Unscaled {
    fn supports(&self, _projection: &Projection) -> bool {
        true
    }

    fn draw(
        &self,
        cx: &mut PaintCx<'_, '_>,
        picture: &Picture,
        projection: &Projection,
    ) -> Result<ReplayPath, PictureReplayError> {
        let [x, y] = projection.apply([0.0, 0.0]);
        // Offsets are whole screen cells.
        #[allow(clippy::cast_possible_truncation)]
        Ok(cx.draw_picture(picture, x as i32, y as i64))
    }
}

/// Centre the camera on `item` at `zoom`.
fn look_at(showcase: &mut Showcase, item: u64, zoom: f64) {
    let rect = showcase
        .board
        .plane
        .index
        .rect(ItemId(item))
        .expect("indexed");
    let (x, y) = rect.center();
    showcase.state.set_camera(PlaneCamera::new(x, y, zoom));
}

#[test]
fn showcase_overview() {
    let mut showcase = Showcase::new();
    check(&mut showcase, "plane_showcase_overview");
    assert!(showcase.painted.framed);
    assert_eq!(showcase.painted.live.len(), 0);
}

#[test]
fn showcase_labels_and_sparklines() {
    let mut showcase = Showcase::new();
    paint(&mut showcase);
    look_at(&mut showcase, 4, 0.3);
    check(&mut showcase, "plane_showcase_labels");
    assert_eq!(showcase.painted.live.len(), 0);
}

#[test]
fn showcase_reflowed() {
    let mut showcase = Showcase::new();
    paint(&mut showcase);
    look_at(&mut showcase, 4, 0.75);
    check(&mut showcase, "plane_showcase_reflowed");
    assert!(!showcase.painted.live.is_empty());
    assert!(
        showcase
            .painted
            .live
            .iter()
            .all(|l| l.level == DetailLevel::Reflowed)
    );
}

#[test]
fn showcase_thumbnails_through_a_renderer() {
    let mut showcase = Showcase::new();
    showcase.thumbnails = &Unscaled;
    paint(&mut showcase);
    look_at(&mut showcase, 4, 0.5);
    check(&mut showcase, "plane_showcase_thumbnails");
}

#[test]
fn showcase_live_table_takes_clicks_and_keys() {
    let mut showcase = Showcase::new();
    let now = Instant::now();
    paint(&mut showcase);
    // Tab twice selects `orders`; Enter zooms to it at zoom 1, where it is live.
    for code in [KeyCode::Tab, KeyCode::Tab] {
        let _ = showcase.handle(&key(code), now);
    }
    assert_eq!(showcase.board.selected, Some(ItemId(2)));
    let _ = showcase.handle(&key(KeyCode::Enter), now);
    showcase.settle();
    check(&mut showcase, "plane_showcase_live");
    let live = showcase
        .painted
        .live
        .iter()
        .find(|l| l.id == ItemId(2))
        .expect("orders is live");
    assert_eq!(live.level, DetailLevel::Live);
    assert_eq!(showcase.board.table_selection(ItemId(2)), Some(0));
    // A click on the table's fourth body row (below its header) selects that row and hands the
    // table the keyboard; Down moves the selection on.
    let point = showcase.live_point(ItemId(2), 2, 4).expect("visible");
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let handled = showcase.handle(&Event::Mouse(MouseEvent::new(kind, point)), now);
        assert!(handled.redraw);
    }
    assert_eq!(showcase.live.focused(), Some(ItemId(2)));
    let clicked = showcase.board.table_selection(ItemId(2));
    assert_eq!(clicked, Some(3));
    let _ = showcase.handle(&key(KeyCode::Down), now);
    assert_eq!(showcase.board.table_selection(ItemId(2)), Some(4));
    check(&mut showcase, "plane_showcase_live_focused");
    frame_snapshot_support::check_replay(
        "plane_showcase_live_focused",
        AREA.width,
        AREA.height,
        |cx| showcase.render(cx, AREA),
    );
    // Esc hands the keys back: Down now pans the plane instead.
    let _ = showcase.handle(&key(KeyCode::Escape), now);
    assert_eq!(showcase.live.focused(), None);
    let camera = showcase.state.target();
    let _ = showcase.handle(&key(KeyCode::Down), now);
    assert_eq!(showcase.board.table_selection(ItemId(2)), Some(4));
    assert!(showcase.state.target().y > camera.y);
}

// Allocations are counted in this test binary: `thumbnail_metrics` reports them per frame.
#[global_allocator]
static ALLOCATOR: bmux_bench::allocations::CountingAllocator =
    bmux_bench::allocations::CountingAllocator;

/// The camera of a thumbnail scene's frame: its centre's column and its zoom.
type Camera = fn(u32) -> (f64, f64);

/// Zoom 0.375 (every item with content is a thumbnail or a label), panning three columns (eight
/// world units, exactly) a frame.
fn thumbnail_pan(frame: u32) -> (f64, f64) {
    (f64::from(frame % 8).mul_add(8.0, -32.0), 0.375)
}

/// Zooming between 0.35 and 0.4 a step a frame: the thumbnails' sizes change every frame.
fn thumbnail_zoom(frame: u32) -> (f64, f64) {
    (
        0.0,
        [0.35, 0.375, 0.4, 0.375][usize::try_from(frame % 4).unwrap_or(0)],
    )
}

/// The showcase laid out once, at `area`.
fn showcase_in(area: Rect) -> Showcase {
    let mut showcase = Showcase::new();
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), area);
    showcase.settle();
    showcase
}

/// Draw `frames` frames of the showcase through a terminal of `area` with `cache` (or none),
/// the camera centred on the plane offset by `camera`, measuring each frame with `measure`.
fn draw_thumbnails(
    area: Rect,
    cache: Option<bmux_tui::picture::cache::PictureCacheConfig>,
    camera: Camera,
    frames: u32,
    mut measure: impl FnMut(u32, &mut dyn FnMut()),
) -> (
    Vec<Vec<u8>>,
    Option<bmux_tui::picture::cache::PictureCacheStats>,
) {
    let mut showcase = showcase_in(area);
    let (cx0, cy0) = showcase.board.plane.index.bounds().center();
    let mut terminal = bmux_tui::terminal::Terminal::new(Vec::new(), area);
    terminal.set_picture_cache(cache);
    let mut written = Vec::new();
    for frame in 0..frames {
        let (dx, zoom) = camera(frame);
        showcase
            .state
            .set_camera(PlaneCamera::new(cx0 + dx, cy0, zoom));
        measure(frame, &mut || {
            terminal
                .draw(|cx| showcase.render(cx, area))
                .expect("drawn");
        });
        assert!(
            !showcase
                .state
                .visible(&showcase.board.plane.index)
                .is_empty(),
            "frame {frame}: items in view"
        );
        written.push(std::mem::take(terminal.writer_mut()));
    }
    (written, terminal.picture_cache_stats())
}

/// Thumbnails drawn from the picture cache (recorded once, the scaled drawing replayed while the
/// plane pans) write exactly what painting them every frame writes, and the example's declared
/// content revisions are honest: verifying finds no mismatch.
#[test]
fn showcase_thumbnails_draw_the_same_through_the_picture_cache() {
    use bmux_tui::picture::cache::PictureCacheConfig;

    for camera in [thumbnail_pan as Camera, thumbnail_zoom] {
        let (plain, _) = draw_thumbnails(AREA, None, camera, 12, |_, draw| draw());
        for verify in [false, true] {
            let config = PictureCacheConfig {
                verify,
                ..PictureCacheConfig::DEFAULT
            };
            let (cached, stats) = draw_thumbnails(AREA, Some(config), camera, 12, |_, draw| draw());
            assert_eq!(
                plain, cached,
                "verify {verify}: the cache changes no byte written"
            );
            let stats = stats.expect("a cache");
            assert_eq!(stats.revision_mismatches, 0, "verify {verify}: {stats:?}");
            if !verify {
                assert!(stats.hits > 0, "{stats:?}");
            }
        }
    }
}

/// What a thumbnail frame costs: `cargo test --release -p bmux_tui_components --features all
/// --test plane_showcase_frames thumbnail_metrics -- --ignored --nocapture`. 200 x 60 frames of
/// the showcase at thumbnail zoom through a terminal with the picture cache (as release builds
/// have it), panning or zooming every frame; prints the median time and the instructions,
/// allocations and allocated bytes per frame after 30 warm-up frames.
#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn thumbnail_metrics() {
    use bmux_tui::picture::cache::PictureCacheConfig;

    const FRAMES: u32 = 330;
    const WARMUP: u32 = 30;
    let area = Rect::new(0, 0, 200, 60);
    let probe = bmux_bench::metrics::Probe::new();
    for (name, camera) in [
        ("thumbnail-pan", thumbnail_pan as Camera),
        ("thumbnail-zoom", thumbnail_zoom),
    ] {
        for cached in [true, false] {
            let config = cached.then_some(PictureCacheConfig {
                verify: false,
                ..PictureCacheConfig::DEFAULT
            });
            let mut times = Vec::new();
            let (mut instructions, mut allocations, mut bytes) = (0_u64, 0_u64, 0_u64);
            let (written, _) = draw_thumbnails(area, config, camera, FRAMES, |frame, draw| {
                let started = Instant::now();
                let ((), cost) = probe.measure(&mut *draw);
                let elapsed = started.elapsed();
                if frame >= WARMUP {
                    times.push(elapsed);
                    instructions += cost.instructions.unwrap_or(0);
                    allocations += cost.allocations.count;
                    bytes += cost.allocations.bytes;
                }
            });
            times.sort_unstable();
            let frames = u64::from(FRAMES - WARMUP);
            // What the frames wrote, which an optimisation must not change.
            let digest = {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::hash::DefaultHasher::new();
                written.hash(&mut hasher);
                hasher.finish()
            };
            println!(
                "showcase/{name}{}: median {:?}, {} instructions, {} allocations, {} bytes per \
                 frame, output {digest:016x}",
                if cached { "" } else { "/no-cache" },
                times[times.len() / 2],
                instructions / frames,
                allocations / frames,
                bytes / frames,
            );
        }
    }
}

#[test]
fn the_status_fits_80_columns() {
    const NARROW: Rect = Rect::new(0, 0, 80, 24);
    let mut showcase = Showcase::new();
    // At its widest the status needs more than 80 columns: the keys take a row of their own.
    assert_eq!(showcase.status_rows(NARROW.width), 2);
    assert_eq!(showcase.status_rows(AREA.width), 1);
    let mut buffer = Buffer::empty(NARROW);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), NARROW);
    let snapshot = bmux_tui::snapshot::frame_snapshot(&frame);
    let (info, keys) = showcase.status();
    for part in [info.trim(), keys.as_str()] {
        assert!(snapshot.contains(part), "{part:?} missing:\n{snapshot}");
    }
}
