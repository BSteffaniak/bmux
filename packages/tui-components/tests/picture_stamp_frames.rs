//! Frame snapshots of the `picture_stamp` example: stamps of one picture at whole-cell offsets,
//! partly off screen and under a clip window, drawn exactly as painting the component at each
//! place; a stamp moved by keys and by a drag; and more stamps.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod frame_snapshot_support;

#[path = "../examples/picture_stamp/scene.rs"]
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
use bmux_tui::snapshot::frame_snapshot;

use scene::{Mode, Stamps};

const AREA: Rect = Rect::new(0, 0, 100, 30);

fn stamps() -> Stamps {
    let mut stamps = Stamps::new();
    stamps.measure = false;
    stamps
}

/// The frame's full snapshot (cells, metadata and write tracking).
fn snapshot(stamps: &mut Stamps) -> String {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    stamps.render(&mut PaintCx::new(&mut frame), AREA);
    frame_snapshot(&frame)
}

fn check(stamps: &mut Stamps, name: &str) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    stamps.render(&mut PaintCx::new(&mut frame), AREA);
    frame_snapshot_support::check(name, &frame);
}

fn key(stamps: &mut Stamps, code: KeyCode) {
    let _ = stamps.handle(&Event::Key(KeyStroke::simple(code)), Instant::now());
}

#[test]
fn stamps_replay_exactly_as_the_component_paints() {
    let mut stamps = stamps();
    let replayed = snapshot(&mut stamps);
    // Some stamps are drawn through cells, some are clipped away entirely.
    assert!(stamps.paths.0 >= 8, "{:?}", stamps.paths);
    assert!(stamps.paths.1 >= 1, "{:?}", stamps.paths);
    key(&mut stamps, KeyCode::Char('m'));
    assert_eq!(stamps.mode, Mode::Paint);
    let painted = snapshot(&mut stamps);
    // Cells, styles and every metadata channel; only the HUD rows differ.
    assert_eq!(without_hud(&replayed), without_hud(&painted));
    key(&mut stamps, KeyCode::Char('m'));
    check(&mut stamps, "picture_stamp_initial");
    frame_snapshot_support::check_replay("picture_stamp_initial", AREA.width, AREA.height, |cx| {
        stamps.render(cx, AREA);
    });
}

/// A snapshot without the HUD rows' text and style runs (whose numbers differ by mode).
fn without_hud(snapshot: &str) -> Vec<&str> {
    let keys = support::key_rows(AREA.width, scene::KEYS);
    let hud = support::hud_rows(AREA.width, scene::HUD);
    let rows: Vec<String> = (AREA.height - keys - hud..AREA.height - keys)
        .flat_map(|row| [format!("{row:>3}|"), format!("{row:>3} ")])
        .collect();
    snapshot
        .lines()
        .filter(|line| !rows.iter().any(|row| line.starts_with(row.as_str())))
        .collect()
}

#[test]
fn a_stamp_moves_by_keys_and_by_drag() {
    let mut stamps = stamps();
    let _ = snapshot(&mut stamps);
    key(&mut stamps, KeyCode::Tab);
    assert_eq!(stamps.active, 1);
    let start = stamps.positions[1];
    key(&mut stamps, KeyCode::Right);
    key(&mut stamps, KeyCode::Down);
    assert_eq!(stamps.positions[1], (start.0 + 2, start.1 + 1));
    // Drag stamp 1 by its title row, eight columns right and three rows down.
    let (x, y) = stamps.positions[1];
    let from = Point::new(
        u16::try_from(x + 3).expect("on screen"),
        u16::try_from(y).expect("on screen"),
    );
    assert_eq!(stamps.stamp_at(from), Some(1));
    let to = Point::new(from.x + 8, from.y + 3);
    let now = Instant::now();
    for (kind, point) in [
        (MouseEventKind::Down(MouseButton::Left), from),
        (MouseEventKind::Drag(MouseButton::Left), to),
        (MouseEventKind::Up(MouseButton::Left), to),
    ] {
        let _ = stamps.handle(&Event::Mouse(MouseEvent::new(kind, point)), now);
    }
    assert_eq!(stamps.positions[1], (x + 8, y + 3));
    check(&mut stamps, "picture_stamp_moved");
}

#[test]
fn more_stamps_and_timing() {
    let mut stamps = stamps();
    for _ in 0..5 {
        key(&mut stamps, KeyCode::Char('+'));
    }
    assert_eq!(stamps.count, 32);
    check(&mut stamps, "picture_stamp_many");
    for _ in 0..20 {
        key(&mut stamps, KeyCode::Char('-'));
    }
    assert_eq!(stamps.count, 1);
    assert_eq!(stamps.active, 0);
    let timing = stamps.time(AREA).expect("recorded");
    assert!(timing.replay > std::time::Duration::ZERO);
    assert!(
        stamps
            .handle(
                &Event::Key(KeyStroke::simple(KeyCode::Escape)),
                Instant::now()
            )
            .quit
    );
}

#[test]
fn the_help_fits_80_columns() {
    const NARROW: Rect = Rect::new(0, 0, 80, 24);
    let mut stamps = stamps();
    let mut buffer = Buffer::empty(NARROW);
    let mut frame = Frame::new(&mut buffer);
    stamps.render(&mut PaintCx::new(&mut frame), NARROW);
    let snapshot = frame_snapshot(&frame);
    for (key, action) in scene::KEYS {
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
}
