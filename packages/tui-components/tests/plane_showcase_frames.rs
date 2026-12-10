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
