//! Frame snapshots of the `plane_nested` example: panels nested fourteen levels deep drawn
//! through a frame stack, a click that flies into a child (re-rooting mid-flight) and locks, a
//! dive to the deepest level, resizes while locked and while flying, and Esc to the parent.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

// The tests use part of the snapshot support.
#[allow(dead_code)]
mod frame_snapshot_support;

#[path = "../examples/plane_nested/scene.rs"]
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
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::plane::FrameId;

use scene::{BOUNDS, DEEPEST, LEVELS, Nested, panel, viewport_shaped};

const AREA: Rect = Rect::new(0, 0, 120, 36);
const STEP: Duration = Duration::from_millis(16);

struct Run {
    nested: Nested,
    now: Instant,
    area: Rect,
}

impl Run {
    fn new() -> Self {
        let now = Instant::now();
        let mut run = Self {
            nested: Nested::new(now),
            now,
            area: AREA,
        };
        run.paint();
        run
    }

    fn paint(&mut self) {
        let mut buffer = Buffer::empty(self.area);
        let mut frame = Frame::new(&mut buffer);
        self.nested.render(&mut PaintCx::new(&mut frame), self.area);
    }

    fn check(&mut self, name: &str) {
        let mut buffer = Buffer::empty(self.area);
        let mut frame = Frame::new(&mut buffer);
        self.nested.render(&mut PaintCx::new(&mut frame), self.area);
        frame_snapshot_support::check(name, &frame);
    }

    fn key(&mut self, code: KeyCode) {
        let _ = self
            .nested
            .handle(&Event::Key(KeyStroke::simple(code)), self.now);
    }

    fn click(&mut self, point: Point) {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let _ = self
                .nested
                .handle(&Event::Mouse(MouseEvent::new(kind, point)), self.now);
        }
    }

    /// `frames` animation frames, each painted.
    fn frames(&mut self, frames: usize) {
        for _ in 0..frames {
            self.now += STEP;
            let _ = self.nested.frame(self.now);
            self.paint();
        }
    }

    /// Frames until the camera and the morphs have arrived.
    fn settle(&mut self) {
        // Past the morph, then until the camera arrives (every flight here does within two
        // seconds).
        self.frames(24);
        for _ in 0..100 {
            if !self.nested.state.is_animating() {
                return;
            }
            self.frames(1);
        }
        panic!("the camera did not arrive");
    }

    /// The screen cell at the centre of `frame`'s panel.
    fn centre_of(&self, frame: FrameId) -> Point {
        let rect = self
            .nested
            .stack
            .rect_in_anchor(frame, &BOUNDS)
            .expect("known");
        let (x, y) = self
            .nested
            .state
            .to_screen(rect.center().0, rect.center().1);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Point::new(x as u16, y as u16)
    }

    /// The locked panel fills the plane's viewport exactly, to a millionth of a cell.
    fn assert_filled(&self, frame: FrameId) {
        let nested = &self.nested;
        assert_eq!(nested.locked, Some(frame));
        assert!(nested.state.is_lock_engaged());
        let viewport = nested.state.viewport();
        let shaped = viewport_shaped(viewport);
        let rect = nested.stack.rect_in_anchor(frame, &shaped).expect("known");
        let (left, top) = nested.state.to_screen(rect.x, rect.y);
        let (right, bottom) = nested.state.to_screen(rect.right(), rect.bottom());
        for (got, want) in [
            (left, viewport.x),
            (top, viewport.y),
            (right, viewport.right()),
            (bottom, viewport.bottom()),
        ] {
            assert!((got - f64::from(want)).abs() < 1e-6, "{got} vs {want}");
        }
    }
}

#[test]
fn the_root_fills_the_plane() {
    let mut run = Run::new();
    run.assert_filled(panel(0, 0));
    assert_eq!(run.nested.stack.anchor(), panel(0, 0));
    // The window holds the root and its descendants down to sub-cell panels, no more.
    let window = run.nested.window.len();
    assert!((4..=20).contains(&window), "{window}");
    run.check("plane_nested_root");
}

#[test]
fn a_click_flies_into_a_child_and_locks() {
    let mut run = Run::new();
    let child = panel(1, 0);
    let point = run.centre_of(child);
    run.click(point);
    assert_eq!(run.nested.locked, Some(child));
    run.frames(6);
    run.check("plane_nested_flying");
    run.settle();
    assert_eq!(run.nested.stack.anchor(), child);
    assert!(run.nested.re_roots >= 1);
    run.assert_filled(child);
    run.check("plane_nested_level_1");
}

#[test]
fn diving_re_roots_through_every_level_and_lands_exactly() {
    let mut run = Run::new();
    run.key(KeyCode::Char('d'));
    let mut anchors = vec![run.nested.stack.anchor()];
    for _ in 0..120 {
        run.frames(1);
        let anchor = run.nested.stack.anchor();
        if anchors.last() != Some(&anchor) {
            anchors.push(anchor);
        }
    }
    assert_eq!(run.nested.stack.anchor(), DEEPEST);
    // Down the chain, never back up.
    assert!(
        anchors.windows(2).all(|pair| pair[0].0 < pair[1].0),
        "{anchors:?}"
    );
    run.assert_filled(DEEPEST);
    assert!(run.nested.window.len() < 24, "{}", run.nested.window.len());
    run.check("plane_nested_deepest");
}

#[test]
fn a_resize_while_locked_stays_exact_without_animating() {
    let mut run = Run::new();
    run.key(KeyCode::Char('d'));
    run.settle();
    for area in [
        Rect::new(0, 0, 80, 24),
        Rect::new(0, 0, 150, 50),
        Rect::new(0, 0, 41, 30),
    ] {
        run.area = area;
        run.paint();
        assert!(!run.nested.state.is_animating(), "{area:?}");
        run.assert_filled(DEEPEST);
    }
    run.area = Rect::new(0, 0, 80, 24);
    run.check("plane_nested_resized");
}

#[test]
fn a_resize_mid_flight_lands_exactly() {
    let mut run = Run::new();
    run.key(KeyCode::Char('d'));
    run.frames(8);
    assert!(run.nested.state.is_animating());
    run.area = Rect::new(0, 0, 90, 30);
    run.paint();
    run.settle();
    assert_eq!(run.nested.stack.anchor(), DEEPEST);
    run.assert_filled(DEEPEST);
}

#[test]
fn escape_flies_to_the_parent() {
    let mut run = Run::new();
    run.key(KeyCode::Char('d'));
    run.settle();
    for level in (LEVELS - 3..LEVELS).rev() {
        run.key(KeyCode::Escape);
        run.settle();
        let parent = panel(level, 0);
        // The anchor follows only as far as precision needs: the parent, or the chain panel
        // below it while that is still drawn above the exit zoom.
        let anchor = run.nested.stack.anchor();
        assert!(
            anchor == parent || anchor == panel(level + 1, 0),
            "{anchor:?}"
        );
        run.assert_filled(parent);
    }
    run.check("plane_nested_parent");
    // And back to the root.
    run.key(KeyCode::Char('r'));
    run.settle();
    let anchor = run.nested.stack.anchor();
    assert!(anchor == panel(0, 0) || anchor == panel(1, 0), "{anchor:?}");
    run.assert_filled(panel(0, 0));
}

#[test]
fn a_wheel_zoom_releases_the_lock() {
    let mut run = Run::new();
    let point = Point::new(60, 15);
    let _ = run.nested.handle(
        &Event::Mouse(MouseEvent::new(MouseEventKind::ScrollUp, point)),
        run.now,
    );
    run.paint();
    assert_eq!(run.nested.locked, None);
    assert_eq!(run.nested.state.locked(), None);
    run.settle();
    // A resize no longer moves the camera.
    let camera = run.nested.state.camera();
    run.area = Rect::new(0, 0, 100, 30);
    run.paint();
    assert_eq!(run.nested.state.camera(), camera);
}

#[test]
fn the_help_fits_80_columns() {
    let keys = scene::KEYS;
    assert!(
        support::key_lines(80, keys).len() <= usize::from(support::MAX_KEY_ROWS),
        "{keys:?}"
    );
}
