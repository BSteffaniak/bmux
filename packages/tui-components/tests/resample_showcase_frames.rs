//! Frame snapshots of the `resample_showcase` example's key states: the table at the identity
//! projection (drawn exactly), at half scale, rotated 30 degrees and tilted in perspective, and
//! a click through the rotation that selects the same row as the same click untransformed.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod frame_snapshot_support;

#[path = "../examples/resample_showcase/scene.rs"]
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
use bmux_tui::picture::ReplayPath;
use bmux_tui::projection::ProjectionClass;

use scene::{Resample, Sample};

const AREA: Rect = Rect::new(0, 0, 100, 30);

/// Paint the showcase and check its frame against `tests/frame_snapshots/{name}.snap`.
fn check(showcase: &mut Resample, name: &str) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), AREA);
    frame_snapshot_support::check(name, &frame);
}

/// Paint the showcase once without checking anything.
fn paint(showcase: &mut Resample) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), AREA);
}

const fn key(code: KeyCode) -> Event {
    Event::Key(KeyStroke::simple(code))
}

/// A click (press and release) at `point`.
fn click(showcase: &mut Resample, point: Point) {
    let now = Instant::now();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let _ = showcase.handle(&Event::Mouse(MouseEvent::new(kind, point)), now);
    }
}

const fn drawn(showcase: &Resample) -> (ProjectionClass, ReplayPath) {
    let painted = showcase.painted.expect("drawn");
    (painted.mapping.projection().class(), painted.path)
}

#[test]
fn identity_draws_the_picture_exactly() {
    let mut showcase = Resample::new();
    check(&mut showcase, "resample_showcase_identity");
    assert_eq!(
        drawn(&showcase),
        (ProjectionClass::IntegerTranslate, ReplayPath::Cells)
    );
}

#[test]
fn half_scale_minifies() {
    let mut showcase = Resample::new();
    showcase.scale = 0.5;
    check(&mut showcase, "resample_showcase_half_scale");
    assert_eq!(
        drawn(&showcase),
        (ProjectionClass::UniformScale, ReplayPath::Resampled)
    );
}

/// Shift+letter as the runtime reports it: the uppercase letter it types, with Shift held.
const fn shifted(letter: char) -> Event {
    Event::Key(KeyStroke::with_modifiers(
        KeyCode::Char(letter),
        bmux_keyboard::Modifiers {
            shift: true,
            ..bmux_keyboard::Modifiers::NONE
        },
    ))
}

#[test]
fn shifted_letters_step_backwards() {
    let mut showcase = Resample::new();
    let now = Instant::now();
    let _ = showcase.handle(&shifted('J'), now);
    let _ = showcase.handle(&shifted('K'), now);
    let _ = showcase.handle(&shifted('R'), now);
    assert_eq!((showcase.skew_x, showcase.skew_y), (-1, -1));
    assert!((showcase.degrees - 345.0).abs() < 1e-9);
}

#[test]
fn rotation_resamples_and_replays() {
    let mut showcase = Resample::new();
    // Two 15 degree steps.
    let now = Instant::now();
    for _ in 0..2 {
        let _ = showcase.handle(&key(KeyCode::Char('r')), now);
    }
    assert!((showcase.degrees - 30.0).abs() < 1e-9);
    check(&mut showcase, "resample_showcase_rotated");
    assert_eq!(
        drawn(&showcase),
        (ProjectionClass::Affine, ReplayPath::Resampled)
    );
    frame_snapshot_support::check_replay(
        "resample_showcase_rotated",
        AREA.width,
        AREA.height,
        |cx| showcase.render(cx, AREA),
    );
}

#[test]
fn perspective_tilt_is_projective() {
    let mut showcase = Resample::new();
    let _ = showcase.handle(&key(KeyCode::Char('p')), Instant::now());
    check(&mut showcase, "resample_showcase_perspective");
    assert_eq!(
        drawn(&showcase),
        (ProjectionClass::Projective, ReplayPath::Resampled)
    );
}

#[test]
fn every_sample_and_glyph_summary_draws() {
    let mut showcase = Resample::new();
    showcase.scale = 0.4;
    let now = Instant::now();
    for _ in 0..4 {
        for _ in 0..scene::GLYPHS.len() {
            paint(&mut showcase);
            assert_eq!(drawn(&showcase).1, ReplayPath::Resampled);
            let _ = showcase.handle(&key(KeyCode::Char('g')), now);
        }
        let _ = showcase.handle(&key(KeyCode::Tab), now);
    }
    assert_eq!(showcase.sample, Sample::Table);
    let _ = showcase.handle(&key(KeyCode::Char('0')), now);
    paint(&mut showcase);
    assert_eq!(drawn(&showcase).1, ReplayPath::Cells);
}

#[test]
fn a_click_through_the_rotation_reaches_the_same_row() {
    // A body cell of the table: column 8, row 7 of the picture.
    let target = Point::new(8, 7);

    let mut plain = Resample::new();
    paint(&mut plain);
    let at = plain
        .painted
        .and_then(|p| p.mapping.to_terminal(target))
        .expect("shown");
    click(&mut plain, at);
    let expected = plain.selected_row().expect("selected");
    assert_ne!(expected, 0, "the click moved the selection");

    let mut rotated = Resample::new();
    rotated.degrees = 30.0;
    paint(&mut rotated);
    let at = rotated
        .painted
        .and_then(|p| p.mapping.to_terminal(target))
        .expect("shown");
    click(&mut rotated, at);
    assert_eq!(rotated.highlight, Some(target));
    assert_eq!(rotated.selected_row(), Some(expected));
    check(&mut rotated, "resample_showcase_rotated_click");
    // A drag pans instead of clicking.
    let now = Instant::now();
    let from = Point::new(10, 10);
    let to = Point::new(14, 12);
    for (kind, point) in [
        (MouseEventKind::Down(MouseButton::Left), from),
        (MouseEventKind::Drag(MouseButton::Left), to),
        (MouseEventKind::Up(MouseButton::Left), to),
    ] {
        let _ = rotated.handle(&Event::Mouse(MouseEvent::new(kind, point)), now);
    }
    assert_eq!(rotated.pan, (4, 2));
    assert_eq!(rotated.selected_row(), Some(expected));
}

#[test]
fn space_spins_until_pressed_again() {
    let mut showcase = Resample::new();
    let now = Instant::now();
    let handled = showcase.handle(&key(KeyCode::Char(' ')), now);
    let next = handled.next_frame.expect("animating");
    assert!(showcase.frame(next).is_some());
    assert!((showcase.degrees - 3.0).abs() < 1e-9);
    let handled = showcase.handle(&key(KeyCode::Char(' ')), next);
    assert_eq!(handled.next_frame, None);
    assert_eq!(showcase.frame(next), None);
    assert!(showcase.handle(&key(KeyCode::Char('q')), now).quit);
}

/// Every help entry of `keys` appears in `snapshot`, as `key action`.
fn assert_help_shown(snapshot: &str, keys: &support::Keys<'_>) {
    for (key, action) in keys {
        assert!(
            snapshot.contains(&format!("{key} {action}")),
            "help entry {key:?} {action:?} missing:\n{snapshot}"
        );
    }
}

#[test]
fn the_help_wraps_to_fit_80_columns() {
    const NARROW: Rect = Rect::new(0, 0, 80, 24);
    // One line is too narrow at 80 columns: the help wraps onto a second row, every key shown.
    assert_eq!(support::key_rows(NARROW.width, scene::KEYS), 2);
    let mut showcase = Resample::new();
    let mut buffer = Buffer::empty(NARROW);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), NARROW);
    let snapshot = bmux_tui::snapshot::frame_snapshot(&frame);
    assert_help_shown(&snapshot, scene::KEYS);
    for (label, _) in scene::HUD.iter().filter(|(label, _)| !label.is_empty()) {
        assert!(
            snapshot.contains(&format!("{label} ")),
            "HUD entry {label:?} missing:\n{snapshot}"
        );
    }
    frame_snapshot_support::check("resample_showcase_80_columns", &frame);
    // At the snapshots' 100 columns every key shows too (the help used to be cut at `c colo`).
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), AREA);
    assert_help_shown(&bmux_tui::snapshot::frame_snapshot(&frame), scene::KEYS);
}

#[test]
fn the_help_wraps_between_entries_and_drops_the_last_ones() {
    let keys: &support::Keys<'_> = &[("a", "one"), ("b", "two"), ("c", "three")];
    // " a one  b two" is 13 columns; "  c three" would need 9 more.
    assert_eq!(support::key_lines(13, keys), vec![vec![0, 1], vec![2]]);
    assert_eq!(support::key_lines(22, keys), vec![vec![0, 1, 2]]);
    assert_eq!(support::key_lines(4, keys), vec![vec![0], vec![1], vec![2]]);
    assert_eq!(support::key_rows(4, keys), support::MAX_KEY_ROWS);
    assert_eq!(support::key_rows(80, &[]), 1);
    // The HUD wraps the same way, each entry at its widest value; without a label, the value
    // alone.
    let hud: &support::Hud<'_> = &[("a", "100"), ("", "b"), ("c", "1")];
    assert_eq!(support::hud_lines(10, hud), vec![vec![0, 1], vec![2]]);
    assert_eq!(support::hud_rows(10, hud), 2);
    assert_eq!(support::hud_rows(80, &[]), 1);
    // Two rows of 13 columns hold all three entries; one row drops the third.
    let area = Rect::new(0, 0, 13, 2);
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    support::keys(&mut PaintCx::new(&mut frame), area, keys);
    let snapshot = bmux_tui::snapshot::frame_snapshot(&frame);
    assert!(snapshot.contains(" a one  b two|"), "{snapshot}");
    assert!(snapshot.contains(" c three     |"), "{snapshot}");
    let short = Rect::new(0, 0, 13, 1);
    let mut buffer = Buffer::empty(short);
    let mut frame = Frame::new(&mut buffer);
    support::keys(&mut PaintCx::new(&mut frame), short, keys);
    let snapshot = bmux_tui::snapshot::frame_snapshot(&frame);
    assert!(!snapshot.contains("three"), "{snapshot}");
}
