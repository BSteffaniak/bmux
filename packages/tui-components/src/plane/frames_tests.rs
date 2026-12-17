//! The frame stack: re-rooting with hysteresis, deep flights that land exactly, and the
//! flattened window.

use std::time::{Duration, Instant};

use bmux_tui::geometry::Rect;

use super::*;

const VIEWPORT: Rect = Rect::new(0, 0, 100, 40);
/// Every frame's extent: the viewport's aspect, so a fill maps it edge to edge.
const BOUNDS: WorldRect = WorldRect::new(0.0, 0.0, 120.0, 48.0);
/// Each level is a sixth of its parent.
const SHRINK: f64 = 6.0;
/// Levels of the deep chain below the root.
const DEPTH: u64 = 24;
/// Siblings beside each chain frame.
const SIBLINGS: u64 = 2;

/// The chain frame at `level` (the root is level 0).
const fn chain(level: u64) -> FrameId {
    FrameId(level * 10)
}

/// Where a child sits in its parent: a slot `120 / SHRINK` wide, at a place that varies with
/// `level` and `slot`.
fn placement(level: u64, slot: u64) -> WorldTransform {
    #[allow(clippy::cast_precision_loss)]
    let (x, y) = (
        (((level * 3 + slot * 5) % 6) as f64).mul_add(17.0, 7.0),
        (((level + slot * 2) % 4) as f64).mul_add(9.5, 3.0),
    );
    WorldTransform::new(1.0 / SHRINK, x, y)
}

/// A root and a chain `DEPTH` levels deep, each chain frame with `SIBLINGS` siblings.
fn stack() -> FrameStack {
    let mut stack = FrameStack::new(FrameStackConfig::DEFAULT, chain(0), BOUNDS);
    for level in 1..=DEPTH {
        let parent = chain(level - 1);
        for slot in 1..=SIBLINGS {
            assert!(stack.set_frame(
                FrameId(level * 10 + slot),
                Frame::nested(parent, placement(level, slot), BOUNDS),
            ));
        }
        assert!(stack.set_frame(
            chain(level),
            Frame::nested(parent, placement(level, 0), BOUNDS)
        ));
    }
    stack
}

fn state() -> PlaneState {
    let mut state = PlaneState::new(PlaneConfig {
        zoom: ZoomLimits {
            min: 0.01,
            max: 100.0,
        },
        ..PlaneConfig::DEFAULT
    });
    state.set_viewport(VIEWPORT);
    state.set_camera(PlaneCamera::filling(&BOUNDS, VIEWPORT));
    state
}

/// Screen points of the anchor's corners and its chain child's, before a re-root.
fn landmarks(stack: &FrameStack, state: &PlaneState) -> Vec<((f64, f64), (f64, f64))> {
    let mut points = Vec::new();
    let anchor = stack.anchor();
    let mut rects = vec![BOUNDS];
    for child in stack.children(anchor) {
        rects.push(stack.rect_in_anchor(*child, &BOUNDS).expect("known"));
    }
    for rect in rects {
        for (x, y) in [(rect.x, rect.y), (rect.right(), rect.bottom())] {
            points.push(((x, y), state.to_screen(x, y)));
        }
    }
    points
}

/// Steps the camera with the stack until it arrives, checking at every re-root that nothing
/// visibly moved. Returns the anchors passed through.
fn fly(stack: &mut FrameStack, state: &mut PlaneState) -> Vec<FrameId> {
    let mut now = Instant::now();
    let mut anchors = vec![stack.anchor()];
    for _ in 0..2000 {
        now += Duration::from_millis(16);
        let moving = state.step(now);
        let before = landmarks(stack, state);
        let camera = state.camera();
        if let Some(map) = stack.update(state) {
            // Re-rooting moves nothing on screen (the camera itself is only re-expressed).
            for ((x, y), screen) in before {
                let (mx, my) = map.apply(x, y);
                let after = state.to_screen(mx, my);
                assert!(
                    (after.0 - screen.0).abs() < 1e-6 && (after.1 - screen.1).abs() < 1e-6,
                    "{screen:?} became {after:?}"
                );
            }
            let mapped = camera.mapped(&map);
            let now_drawn = state.camera();
            assert!((mapped.zoom / now_drawn.zoom - 1.0).abs() < 1e-12);
            anchors.push(stack.anchor());
        }
        // The anchor stays at a moderate zoom whatever the depth.
        if !moving && !state.is_animating() {
            return anchors;
        }
    }
    panic!("the flight did not arrive");
}

fn assert_fills(state: &PlaneState, rect: &WorldRect) {
    let camera = state.camera();
    let fill = state.fill_camera(rect);
    assert!(
        (camera.x - fill.x).abs() < 1e-9
            && (camera.y - fill.y).abs() < 1e-9
            && (camera.zoom / fill.zoom - 1.0).abs() < 1e-12,
        "{camera:?} vs {fill:?}"
    );
    // To the cell: the rectangle's corners land on the viewport's.
    let (left, top) = state.to_screen(rect.x, rect.y);
    let (right, bottom) = state.to_screen(rect.right(), rect.bottom());
    for (got, want) in [(left, 0.0), (top, 0.0), (right, 100.0), (bottom, 40.0)] {
        assert!((got - want).abs() < 1e-6, "{got} vs {want}");
    }
}

#[test]
fn a_flight_twenty_four_levels_deep_lands_exactly() {
    let mut stack = stack();
    let mut state = state();
    assert!(stack.lock(&mut state, chain(DEPTH), BOUNDS));
    let anchors = fly(&mut stack, &mut state);
    assert_eq!(stack.anchor(), chain(DEPTH));
    assert!(state.is_lock_engaged());
    assert_fills(&state, &BOUNDS);
    // It went down the chain (several levels in one frame while the zoom races), never into a
    // sibling, never back up.
    assert!(anchors.iter().all(|id| id.0 % 10 == 0), "{anchors:?}");
    assert!(
        anchors.windows(2).all(|pair| pair[0] < pair[1]),
        "{anchors:?}"
    );
    assert!(anchors.len() > 5, "{anchors:?}");
    // A resize keeps the deep lock exact.
    state.set_viewport(Rect::new(0, 0, 50, 20));
    assert!(!state.is_animating());
    let camera = state.camera();
    assert!((camera.zoom - 50.0 / 120.0).abs() < 1e-12);
    state.set_viewport(VIEWPORT);
    assert_fills(&state, &BOUNDS);
}

#[test]
fn flying_out_and_back_in_returns_to_the_same_camera() {
    let mut stack = stack();
    let mut state = state();
    stack.lock(&mut state, chain(DEPTH), BOUNDS);
    fly(&mut stack, &mut state);
    let deep = state.camera();
    // All the way out to the root.
    stack.lock(&mut state, chain(0), BOUNDS);
    fly(&mut stack, &mut state);
    assert_eq!(stack.anchor(), chain(0));
    assert_fills(&state, &BOUNDS);
    // And back in: the same camera, to rounding.
    stack.lock(&mut state, chain(DEPTH), BOUNDS);
    fly(&mut stack, &mut state);
    assert_eq!(stack.anchor(), chain(DEPTH));
    let again = state.camera();
    assert!((deep.x - again.x).abs() < 1e-9 && (deep.y - again.y).abs() < 1e-9);
    assert!((deep.zoom / again.zoom - 1.0).abs() < 1e-12);
}

#[test]
fn zooming_to_the_parent_steps_out_one_level() {
    let mut stack = stack();
    let mut state = state();
    stack.lock(&mut state, chain(12), BOUNDS);
    fly(&mut stack, &mut state);
    assert_eq!(stack.anchor(), chain(12));
    for level in (8..12).rev() {
        stack.lock(&mut state, chain(level), BOUNDS);
        fly(&mut stack, &mut state);
        assert_eq!(stack.anchor(), chain(level));
        assert_fills(&state, &BOUNDS);
    }
}

#[test]
fn a_sibling_far_from_the_chain_is_reached_too() {
    let mut stack = stack();
    let mut state = state();
    stack.lock(&mut state, chain(6), BOUNDS);
    fly(&mut stack, &mut state);
    let cousin = FrameId(9 * 10 + 2);
    assert!(stack.lock(&mut state, cousin, BOUNDS));
    fly(&mut stack, &mut state);
    assert_eq!(stack.anchor(), cousin);
    assert_fills(&state, &BOUNDS);
}

#[test]
fn re_rooting_has_hysteresis() {
    let mut stack = stack();
    let mut state = state();
    let child = stack.frame(chain(1)).copied().expect("known");
    let (cx, cy) = child.placement.apply(60.0, 24.0);
    // Just short of entering: the child is drawn at 0.49 cells per unit.
    state.set_camera(PlaneCamera::new(cx, cy, 0.49 * SHRINK));
    assert_eq!(stack.update(&mut state), None);
    // Entering.
    state.set_camera(PlaneCamera::new(cx, cy, 0.51 * SHRINK));
    assert!(stack.update(&mut state).is_some());
    assert_eq!(stack.anchor(), chain(1));
    // Back below the entry zoom but above the exit: it stays.
    for zoom in [0.4, 0.2, 0.13] {
        state.set_camera(PlaneCamera::new(60.0, 24.0, zoom));
        assert_eq!(stack.update(&mut state), None, "{zoom}");
        assert_eq!(stack.anchor(), chain(1));
    }
    // Below the exit: back in the root, where the child is drawn too small to enter again.
    state.set_camera(PlaneCamera::new(60.0, 24.0, 0.12));
    assert!(stack.update(&mut state).is_some());
    assert_eq!(stack.anchor(), chain(0));
    assert_eq!(stack.update(&mut state), None);
    // Panning far outside the anchor's bounds leaves it too.
    state.set_camera(PlaneCamera::new(cx, cy, 0.6 * SHRINK));
    stack.update(&mut state);
    assert_eq!(stack.anchor(), chain(1));
    state.set_camera(PlaneCamera::new(156.0, 24.0, 1.0));
    stack.update(&mut state);
    assert_ne!(stack.anchor(), chain(1));
}

#[test]
fn a_jump_re_roots_several_levels_at_once() {
    let mut stack = stack();
    let mut state = state();
    // A camera on the chain's level-5 frame, expressed in the root.
    let to_root = stack.between(chain(5), chain(0)).expect("related");
    // Zoom limits clamp manual zooms only: place the camera in the deep frame and re-express
    // it in the root.
    state.set_camera(PlaneCamera::filling(&BOUNDS, VIEWPORT));
    state.rebase(&to_root);
    let map = stack.update(&mut state).expect("re-rooted");
    assert_eq!(stack.anchor(), chain(5));
    assert!((map.scale - SHRINK.powi(5)).abs() / SHRINK.powi(5) < 1e-12);
    assert_fills(&state, &BOUNDS);
}

#[test]
fn the_window_is_bounded_and_culled() {
    let mut stack = stack();
    let mut state = state();
    stack.lock(&mut state, chain(10), BOUNDS);
    fly(&mut stack, &mut state);
    let mut window = Vec::new();
    stack.window(state.camera(), VIEWPORT, &mut window);
    let depths: Vec<i32> = window.iter().map(|view| view.depth).collect();
    // Two ancestors, the anchor, and descendants until they are drawn under a cell.
    assert_eq!(depths.iter().min(), Some(&-2));
    let zoom = state.camera().zoom;
    for view in &window {
        let cells = view.rect.width.max(view.rect.height) * zoom;
        if view.depth > 0 {
            let parent = stack.frame(view.id).and_then(|f| f.parent).expect("nested");
            let parent_view = window
                .iter()
                .find(|v| v.id == parent)
                .expect("parent first");
            assert!(parent_view.rect.width * zoom >= stack.config.min_cells);
        }
        assert!(view.rect.is_valid());
        assert!(cells > 0.0);
    }
    let deepest = *depths.iter().max().expect("some");
    let sub_cell = window
        .iter()
        .filter(|v| v.depth == deepest)
        .all(|v| v.rect.width.max(v.rect.height) * zoom < 1.0);
    assert!(sub_cell, "{window:?}");
    assert!(window.len() < 40, "bounded: {}", window.len());
    // The anchor's transform is exact, and parents come before their children.
    let anchor = window.iter().find(|v| v.id == chain(10)).expect("anchor");
    assert_eq!(anchor.to_anchor, WorldTransform::IDENTITY);
    assert_eq!(anchor.rect, BOUNDS);
    for (i, view) in window.iter().enumerate() {
        if let Some(parent) = stack.frame(view.id).and_then(|f| f.parent)
            && let Some(p) = window.iter().position(|v| v.id == parent)
        {
            assert!(p < i);
        }
    }
    // Siblings of the anchor lie outside the view and are culled.
    assert!(!window.iter().any(|v| v.id == FrameId(101)));
    // Every frame drawn agrees with the stack's own transform.
    for view in &window {
        let map = stack.to_anchor(view.id).expect("related");
        assert!((map.scale / view.to_anchor.scale - 1.0).abs() < 1e-12);
    }
}

#[test]
fn a_flight_with_re_roots_matches_one_without() {
    // Three levels deep, a single world is precise enough to compare against.
    let mut stack = stack();
    let mut state = state();
    let mut global = state.clone();
    let to_root = stack.between(chain(3), chain(0)).expect("related");
    stack.lock(&mut state, chain(3), BOUNDS);
    global.lock(to_root.apply_rect(&BOUNDS));
    let mut now = Instant::now();
    let mut re_roots = 0;
    for _ in 0..500 {
        now += Duration::from_millis(16);
        let a = state.step(now);
        let b = global.step(now);
        if stack.update(&mut state).is_some() {
            re_roots += 1;
        }
        // The destination is drawn at the same cells by both.
        let rect = stack.rect_in_anchor(chain(3), &BOUNDS).expect("known");
        let global_rect = to_root.apply_rect(&BOUNDS);
        for ((x, y), (gx, gy)) in [
            ((rect.x, rect.y), (global_rect.x, global_rect.y)),
            (
                (rect.right(), rect.bottom()),
                (global_rect.right(), global_rect.bottom()),
            ),
        ] {
            let (s, g) = (state.to_screen(x, y), global.to_screen(gx, gy));
            assert!(
                (s.0 - g.0).abs() < 1e-6 && (s.1 - g.1).abs() < 1e-6,
                "{s:?} vs {g:?}"
            );
        }
        if !a && !b {
            break;
        }
    }
    assert_eq!(re_roots, 3);
}

#[test]
fn removing_the_anchor_re_roots_to_the_survivor() {
    let mut stack = stack();
    let mut state = state();
    stack.lock(&mut state, chain(4), BOUNDS);
    fly(&mut stack, &mut state);
    let before = state.to_screen(0.0, 0.0);
    let map = stack.remove(chain(3), &mut state).expect("re-rooted");
    assert_eq!(stack.anchor(), chain(2));
    let (x, y) = map.apply(0.0, 0.0);
    let after = state.to_screen(x, y);
    assert!((before.0 - after.0).abs() < 1e-6 && (before.1 - after.1).abs() < 1e-6);
    assert!(stack.frame(chain(4)).is_none());
    assert_eq!(stack.locked(), None);
    // Unknown parents and cycles are refused.
    assert!(!stack.set_frame(
        FrameId(9999),
        Frame::nested(chain(3), WorldTransform::IDENTITY, BOUNDS)
    ));
    assert!(!stack.set_frame(chain(1), Frame::nested(chain(2), placement(1, 0), BOUNDS)));
}
