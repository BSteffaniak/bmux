//! Frame snapshots of the `plane_large` example: thousands of generated items fitted with the
//! overview, a zoomed-in region with cards, pills and points, and a live table at zoom 1; plus
//! click, box and keyboard selection through the same layout the paint used.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod frame_snapshot_support;

#[path = "../examples/plane_large/scene.rs"]
mod scene;
// The scene uses part of the shared support.
#[allow(dead_code)]
#[path = "../examples/showcase_support/mod.rs"]
mod support;

use std::time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::plane::{DetailLevel, ItemId, PlaneCamera};

use scene::{Kind, LargePlane};

const AREA: Rect = Rect::new(0, 0, 120, 36);

fn check(plane: &mut LargePlane, name: &str) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    plane.render(&mut PaintCx::new(&mut frame), AREA);
    frame_snapshot_support::check(name, &frame);
}

fn paint(plane: &mut LargePlane) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    plane.render(&mut PaintCx::new(&mut frame), AREA);
}

fn key(plane: &mut LargePlane, code: KeyCode) {
    let _ = plane.handle(&Event::Key(KeyStroke::simple(code)), Instant::now());
}

fn look_at(plane: &mut LargePlane, item: ItemId, zoom: f64) {
    let rect = plane.board.plane.index.rect(item).expect("indexed");
    let (x, y) = rect.center();
    plane.state.set_camera(PlaneCamera::new(x, y, zoom));
}

/// The first item of `kind` from id `from` on.
fn first(plane: &LargePlane, kind: Kind, from: u64) -> ItemId {
    plane
        .board
        .plane
        .index
        .iter()
        .map(|(id, _)| id)
        .find(|id| id.0 >= from && plane.board.kind(*id) == Some(kind))
        .expect("generated")
}

#[test]
fn the_whole_plane_is_fitted_with_the_overview() {
    let started = Instant::now();
    let mut plane = LargePlane::new();
    let arranged = started.elapsed();
    assert_eq!(plane.board.plane.index.len(), 2400);
    assert!(plane.board.plane.routes().len() > 2000);
    // Six zones of three sub-zones each.
    assert_eq!(plane.board.plane.regions.len(), 6 + 6 * 3);
    check(&mut plane, "plane_large_fitted");
    assert!(plane.painted.framed);
    // Fitted, every item is visible.
    assert_eq!(plane.visible.items, 2400);
    let painting = Instant::now();
    paint(&mut plane);
    eprintln!(
        "generated and arranged 2400 items in {arranged:?}; a fitted frame painted in {:?}",
        painting.elapsed()
    );
}

#[test]
fn zoomed_in_shows_cards_pills_and_points() {
    let mut plane = LargePlane::new();
    paint(&mut plane);
    let card = first(&plane, Kind::Card, 1000);
    look_at(&mut plane, card, 0.7);
    check(&mut plane, "plane_large_zoomed");
    assert!(plane.painted.overview.is_some());
    frame_snapshot_support::check_replay("plane_large_zoomed", AREA.width, AREA.height, |cx| {
        plane.render(cx, AREA);
    });
    let visible = plane.visible;
    assert!(visible.items > 0 && visible.items < 400, "{visible:?}");
    // The grid query examined a small part of the plane.
    assert!(visible.query.examined < 1200, "{visible:?}");
    let levels: std::collections::BTreeSet<_> = plane
        .state
        .visible(&plane.board.plane.index)
        .into_iter()
        .filter_map(|id| plane.board.plane.index.rect(id))
        .map(|rect| format!("{:?}", plane.state.detail_level(&rect)))
        .collect();
    assert!(levels.len() >= 2, "{levels:?}");
}

#[test]
fn a_live_table_at_zoom_one_takes_clicks() {
    let mut plane = LargePlane::new();
    paint(&mut plane);
    let table = first(&plane, Kind::Table, 0);
    look_at(&mut plane, table, 1.0);
    check(&mut plane, "plane_large_live");
    let live = plane
        .painted
        .live
        .iter()
        .find(|l| l.id == table)
        .expect("live");
    assert_eq!(live.level, DetailLevel::Live);
    let point = Point::new(live.clip.x + 2, live.clip.y + 4);
    let now = Instant::now();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let _ = plane.handle(&Event::Mouse(MouseEvent::new(kind, point)), now);
    }
    assert_eq!(plane.live.focused(), Some(table));
    assert_eq!(plane.board.primary, Some(table));
    key(&mut plane, KeyCode::Escape);
    assert_eq!(plane.live.focused(), None);
}

#[test]
fn clicks_and_boxes_select() {
    let mut plane = LargePlane::new();
    paint(&mut plane);
    let card = first(&plane, Kind::Card, 0);
    look_at(&mut plane, card, 0.7);
    paint(&mut plane);
    // A click on the card selects it.
    let rect = plane.board.plane.index.rect(card).expect("indexed");
    let (x, y) = plane.state.to_screen(rect.x + 2.0, rect.y + 1.0);
    // Screen cells of a visible item.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let at = Point::new(x as u16, y as u16);
    let now = Instant::now();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let _ = plane.handle(&Event::Mouse(MouseEvent::new(kind, at)), now);
    }
    assert_eq!(plane.board.primary, Some(card));
    // Box mode: a plain drag over the middle of the viewport, in the middle of the plane,
    // selects what it touches.
    look_at(&mut plane, ItemId(1200), 0.7);
    paint(&mut plane);
    key(&mut plane, KeyCode::Char('b'));
    let from = Point::new(30, 8);
    let to = Point::new(80, 24);
    for (kind, point) in [
        (MouseEventKind::Down(MouseButton::Left), from),
        (MouseEventKind::Drag(MouseButton::Left), Point::new(50, 16)),
        (MouseEventKind::Drag(MouseButton::Left), to),
    ] {
        let _ = plane.handle(&Event::Mouse(MouseEvent::new(kind, point)), now);
    }
    check(&mut plane, "plane_large_box");
    let _ = plane.handle(
        &Event::Mouse(MouseEvent::new(MouseEventKind::Up(MouseButton::Left), to)),
        now,
    );
    assert!(plane.board.selected.len() > 1, "{:?}", plane.board.selected);
    paint(&mut plane);
    // Tab moves to a visible item; f fits again.
    key(&mut plane, KeyCode::Tab);
    assert_eq!(plane.board.selected.len(), 1);
    key(&mut plane, KeyCode::Char('f'));
    plane.settle();
    paint(&mut plane);
    assert_eq!(plane.visible.items, 2400);
    assert!(
        plane
            .handle(&Event::Key(KeyStroke::simple(KeyCode::Char('q'))), now)
            .quit
    );
}

#[test]
fn the_help_fits_80_columns() {
    const NARROW: Rect = Rect::new(0, 0, 80, 24);
    for (focused, box_mode) in [(false, false), (false, true), (true, false)] {
        let keys = LargePlane::help(focused, box_mode);
        assert!(
            support::key_lines(NARROW.width, keys).len() <= usize::from(support::MAX_KEY_ROWS),
            "{keys:?}"
        );
    }
    let mut plane = LargePlane::new();
    let mut buffer = Buffer::empty(NARROW);
    let mut frame = Frame::new(&mut buffer);
    plane.render(&mut PaintCx::new(&mut frame), NARROW);
    let snapshot = bmux_tui::snapshot::frame_snapshot(&frame);
    for (key, action) in LargePlane::help(false, false) {
        assert!(
            snapshot.contains(&format!("{key} {action}")),
            "help entry {key:?} {action:?} missing:\n{snapshot}"
        );
    }
    for (label, _) in scene::HUD.iter().filter(|(label, _)| !label.is_empty()) {
        assert!(
            snapshot.contains(&format!("{label} ")),
            "HUD entry {label:?} missing:\n{snapshot}"
        );
    }
    frame_snapshot_support::check("plane_large_80_columns", &frame);
    // At the snapshots' 120 columns every key shows too (the help used to be cut at `o overvi`).
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    plane.render(&mut PaintCx::new(&mut frame), AREA);
    let snapshot = bmux_tui::snapshot::frame_snapshot(&frame);
    assert!(snapshot.contains("o overview"), "{snapshot}");
}
