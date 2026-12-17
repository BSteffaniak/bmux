//! Frame snapshots of the `plane_studio` example: a hovered card's resize handles, a resize in
//! progress with its live preview, a panel lifted mid-flight and snapped open, kept exact across
//! a terminal resize and landed back in its slot; plus hits and live input following what is
//! drawn throughout.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

// The scenes here check frames only, not replays.
#[allow(dead_code)]
mod frame_snapshot_support;

#[path = "../examples/plane_studio/scene.rs"]
mod scene;
// The scene uses part of the shared support.
#[allow(dead_code)]
#[path = "../examples/showcase_support/mod.rs"]
mod support;

use std::time::{Duration, Instant};

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::plane::{ItemId, PlaneCamera, PlaneInputContext, ResizeHandle, WorldRect};

use scene::{NOTES, Studio};

const AREA: Rect = Rect::new(0, 0, 100, 30);
const MS: Duration = Duration::from_millis(1);

/// Paint the studio into `area`; returns the hit regions.
fn paint_in(studio: &mut Studio, area: Rect, name: Option<&str>) -> Vec<(String, Rect)> {
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    studio.render(&mut PaintCx::new(&mut frame), area);
    if let Some(name) = name {
        frame_snapshot_support::check(name, &frame);
    }
    frame
        .hits()
        .regions()
        .iter()
        .map(|r| (r.id.as_str().to_owned(), r.area))
        .collect()
}

fn paint(studio: &mut Studio, name: Option<&str>) -> Vec<(String, Rect)> {
    paint_in(studio, AREA, name)
}

/// The studio at zoom 1 with the whole board in view (world (46, 9.5) in the middle).
fn studio(t0: Instant) -> Studio {
    let mut studio = Studio::new(t0);
    paint(&mut studio, None);
    studio.state.set_camera(PlaneCamera::new(46.0, 9.5, 1.0));
    paint(&mut studio, None);
    studio
}

fn mouse(studio: &mut Studio, kind: MouseEventKind, at: Point, now: Instant) {
    let event = Event::Mouse(MouseEvent::new(kind, at));
    let _ = studio.handle(&event, now);
}

fn key(studio: &mut Studio, code: KeyCode, now: Instant) {
    let _ = studio.handle(&Event::Key(KeyStroke::simple(code)), now);
}

/// The screen cell at the middle of world rectangle `rect`.
fn middle(studio: &Studio, rect: WorldRect) -> Point {
    let (x, y) = rect.center();
    let (sx, sy) = studio.state.to_screen(x, y);
    // Test geometry is on screen.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Point::new(sx.floor() as u16, sy.floor() as u16)
}

/// The cells of `item`'s `handle`.
fn handle_cell(studio: &Studio, item: ItemId, handle: ResizeHandle) -> Point {
    let context = PlaneInputContext::new(&studio.index).expanded(&studio.painted.expanded);
    let handles = studio
        .editor
        .handles(&studio.state, &context, item)
        .expect("a card has handles");
    let rect = handles
        .handles
        .iter()
        .find(|(h, _)| *h == handle)
        .map(|(_, r)| *r)
        .expect("the handle is drawn");
    Point::new(rect.x, rect.y)
}

/// Run animation frames from `now` until everything has arrived; returns the last instant.
fn settle(studio: &mut Studio, mut now: Instant) -> Instant {
    for _ in 0..400 {
        now += 16 * MS;
        if studio.frame(now).is_none() {
            return now;
        }
    }
    panic!("the motion did not arrive");
}

#[test]
fn a_hovered_card_shows_resize_handles_where_they_are_hit() {
    let t0 = Instant::now();
    let mut s = studio(t0);
    let card = s.board.rect(ItemId(2)).unwrap();
    let at = middle(&s, card);
    mouse(&mut s, MouseEventKind::Move, at, t0);
    let hits = paint(&mut s, Some("plane_studio_handles"));
    let context = PlaneInputContext::new(&s.index).expanded(&s.painted.expanded);
    let handles = s.editor.handles(&s.state, &context, ItemId(2)).unwrap();
    let drawn: Vec<(String, Rect)> = hits
        .into_iter()
        .filter(|(id, _)| id.starts_with("plane.handle."))
        .collect();
    let expected: Vec<(String, Rect)> = handles
        .handles
        .iter()
        .map(|(h, r)| (format!("plane.handle.{}.2", h.name()), *r))
        .collect();
    assert_eq!(drawn, expected);
    // Zoomed far out the card is a point: no handles.
    s.state.set_camera(PlaneCamera::new(46.0, 9.5, 0.08));
    let hits = paint(&mut s, None);
    assert!(hits.iter().all(|(id, _)| !id.starts_with("plane.handle.")));
}

#[test]
fn dragging_a_corner_resizes_with_a_live_preview() {
    let t0 = Instant::now();
    let mut s = studio(t0);
    let card = s.board.rect(ItemId(1)).unwrap();
    let at = middle(&s, card);
    mouse(&mut s, MouseEventKind::Move, at, t0);
    paint(&mut s, None);
    let corner = handle_cell(&s, ItemId(1), ResizeHandle::BottomRight);
    mouse(
        &mut s,
        MouseEventKind::Down(MouseButton::Left),
        corner,
        t0 + MS,
    );
    let dragged = Point::new(corner.x + 6, corner.y + 2);
    mouse(
        &mut s,
        MouseEventKind::Drag(MouseButton::Left),
        dragged,
        t0 + 2 * MS,
    );
    let grown = WorldRect::new(card.x, card.y, card.width + 6.0, card.height + 2.0);
    assert_eq!(s.board.rect(ItemId(1)), Some(grown), "the preview");
    assert_eq!(s.board.committed(ItemId(1)), Some(card));
    paint(&mut s, Some("plane_studio_resizing"));
    // The handles follow the preview.
    assert_eq!(
        handle_cell(&s, ItemId(1), ResizeHandle::BottomRight),
        dragged
    );
    mouse(
        &mut s,
        MouseEventKind::Up(MouseButton::Left),
        dragged,
        t0 + 3 * MS,
    );
    assert_eq!(s.board.committed(ItemId(1)), Some(grown));
    assert_eq!(s.board.preview, None);
}

#[test]
fn a_snapped_panel_lifts_out_of_its_slot_and_takes_input_mid_flight() {
    let t0 = Instant::now();
    let mut s = studio(t0);
    let slot = s.board.rect(NOTES).unwrap();
    // Select the notes, then snap them open.
    let at = middle(&s, slot);
    mouse(&mut s, MouseEventKind::Down(MouseButton::Left), at, t0);
    mouse(&mut s, MouseEventKind::Up(MouseButton::Left), at, t0 + MS);
    assert_eq!(s.board.selected, Some(NOTES));
    let start = t0 + 10 * MS;
    key(&mut s, KeyCode::Enter, start);
    assert_eq!(s.lift.item(), Some(NOTES));
    // Mid-flight: drawn between its slot and the screen, over everything, laid out at the
    // size it is drawn, its slot still in the index.
    let mid = start + 96 * MS;
    let mut now = start;
    while now < mid {
        now += 16 * MS;
        s.frame(now);
    }
    let drawn = s.lift.rect(now).unwrap();
    assert!(drawn.width > slot.width && drawn.width < f64::from(AREA.width));
    assert_eq!(s.index.rect(NOTES), Some(slot));
    paint(&mut s, Some("plane_studio_lift_midflight"));
    let live = s.painted.live.last().expect("the notes are live");
    assert_eq!(live.id, NOTES);
    let cells = live.clip;
    // A click inside the drawn content hands it the notes, mid-flight.
    let inside = Point::new(cells.x + 2, cells.y + 1);
    mouse(&mut s, MouseEventKind::Down(MouseButton::Left), inside, now);
    mouse(&mut s, MouseEventKind::Up(MouseButton::Left), inside, now);
    assert_eq!(s.live.focused(), Some(NOTES));
    // The controller hits the lifted panel where it is drawn.
    let context = PlaneInputContext::new(&s.index)
        .expanded(&s.painted.expanded)
        .lifted(s.lift.item());
    assert_eq!(
        s.controller.item_at(&s.state, &context, inside.x, inside.y),
        Some(NOTES)
    );
    key(&mut s, KeyCode::Escape, now);
    assert_eq!(s.live.focused(), None);
    // Arrived: the panel fills the plane's viewport exactly, the camera locked on it.
    let now = settle(&mut s, now);
    assert!(s.state.is_lock_engaged());
    paint(&mut s, Some("plane_studio_snapped"));
    let viewport = Studio::viewport(AREA);
    let live = s.painted.live.last().unwrap();
    assert_eq!(live.id, NOTES);
    assert_eq!(
        live.clip,
        Rect::new(1, 1, viewport.width - 2, viewport.height - 2),
        "the content fills the viewport inside its frame"
    );
    // A smaller terminal: re-derived and re-placed exactly, with no motion.
    let small = Rect::new(0, 0, 80, 24);
    let _ = s.handle(&Event::Resize(Size::new(80, 24)), now);
    assert!(!s.lift.is_animating(now));
    assert!(s.state.is_lock_engaged());
    paint_in(&mut s, small, Some("plane_studio_snapped_resized"));
    let live = s.painted.live.last().unwrap();
    assert_eq!(live.clip, Rect::new(1, 1, 78, 21));
    // Esc lands it back in its slot.
    let _ = s.handle(&Event::Resize(Size::new(AREA.width, AREA.height)), now);
    key(&mut s, KeyCode::Escape, now);
    assert!(s.lift.is_landing());
    let now = settle(&mut s, now);
    assert_eq!(s.lift.item(), None);
    assert_eq!(s.lift.lifted(now), None);
    assert_eq!(s.board.rect(NOTES), Some(slot), "the slot never moved");
}
