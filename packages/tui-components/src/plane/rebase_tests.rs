//! Rebasing the camera, the lock and the visible-from-camera query.

use std::time::{Duration, Instant};

use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};

use super::*;

const VIEWPORT: Rect = Rect::new(0, 0, 100, 40);

/// A non-trivial re-expression: scale 6, translated.
const MAP: WorldTransform = WorldTransform::new(6.0, -13.7, 42.1);

/// A named camera change.
type Change = (&'static str, fn(&mut PlaneState));

fn view() -> PlaneState {
    let mut state = PlaneState::new(PlaneConfig {
        zoom: ZoomLimits {
            min: 1e-6,
            max: 1e6,
        },
        ..PlaneConfig::DEFAULT
    });
    state.set_viewport(VIEWPORT);
    state
}

/// Points spread over and beyond the viewport, in the original world.
fn probes(state: &PlaneState) -> Vec<(f64, f64)> {
    let mut points = Vec::new();
    for sx in [-30.0, 0.0, 17.5, 50.0, 99.0, 140.0] {
        for sy in [-10.0, 0.0, 20.0, 39.0, 70.0] {
            points.push(state.to_world(sx, sy));
        }
    }
    points
}

/// Every probe is drawn at the same screen point by `original` and (mapped) by `rebased`,
/// within `cells`.
fn assert_same_view(original: &PlaneState, rebased: &PlaneState, cells: f64) {
    for (x, y) in probes(original) {
        let a = original.to_screen(x, y);
        let (mx, my) = MAP.apply(x, y);
        let b = rebased.to_screen(mx, my);
        assert!(
            (a.0 - b.0).abs() <= cells && (a.1 - b.1).abs() <= cells,
            "{a:?} vs {b:?}"
        );
    }
    let zoom = original.camera().zoom / MAP.scale;
    assert!((rebased.camera().zoom / zoom - 1.0).abs() < 1e-13);
}

/// Steps `original` and `rebased` with one clock until both arrive, checking each frame that
/// they draw the same; returns the frames stepped.
fn step_together(original: &mut PlaneState, rebased: &mut PlaneState, mut now: Instant) -> usize {
    let mut frames = 0;
    loop {
        now += Duration::from_millis(16);
        let a = original.step(now);
        let b = rebased.step(now);
        assert_eq!(a, b, "both arrive on the same frame ({frames})");
        // A tolerance of a billionth of a cell: rounding, never visible.
        assert_same_view(original, rebased, 1e-9);
        frames += 1;
        if !a {
            return frames;
        }
        assert!(frames < 1000);
    }
}

#[test]
fn a_rebase_draws_exactly_what_was_drawn() {
    let mut state = view();
    state.set_camera(PlaneCamera::new(31.0, -4.0, 0.7));
    let mut rebased = state.clone();
    rebased.rebase(&MAP);
    assert_same_view(&state, &rebased, 1e-9);
    // The inverse brings it back to within rounding.
    rebased.rebase(&MAP.inverse());
    let (a, b) = (state.camera(), rebased.camera());
    assert!((a.x - b.x).abs() < 1e-12 && (a.y - b.y).abs() < 1e-12);
    assert!((a.zoom / b.zoom - 1.0).abs() < 1e-14);
}

#[test]
fn an_invalid_map_is_ignored() {
    let mut state = view();
    state.set_camera(PlaneCamera::new(1.0, 2.0, 3.0));
    let before = state.clone();
    for bad in [
        WorldTransform::new(0.0, 0.0, 0.0),
        WorldTransform::new(-2.0, 0.0, 0.0),
        WorldTransform::new(f64::NAN, 0.0, 0.0),
        WorldTransform::new(1.0, f64::INFINITY, 0.0),
    ] {
        state.rebase(&bad);
        assert_eq!(state, before);
    }
}

#[test]
fn an_anchored_zoom_rebased_mid_flight_follows_the_mapped_path() {
    let mut state = view();
    state.set_camera(PlaneCamera::new(10.0, 5.0, 0.5));
    state.zoom_by(8.0, Some((80.0, 10.0)));
    assert!(state.is_anchored());
    let mut now = Instant::now();
    for _ in 0..3 {
        now += Duration::from_millis(16);
        assert!(state.step(now));
    }
    let mut rebased = state.clone();
    rebased.rebase(&MAP);
    assert!(rebased.is_anchored());
    let frames = step_together(&mut state, &mut rebased, now);
    assert!(frames > 3);
}

#[test]
fn a_pan_and_zoom_rebased_mid_flight_follows_the_mapped_path() {
    let mut state = view();
    state.set_camera(PlaneCamera::new(10.0, 5.0, 0.5));
    state.set_target(PlaneCamera::new(400.0, -90.0, 0.05));
    let mut now = Instant::now();
    now += Duration::from_millis(16);
    assert!(state.step(now));
    let mut rebased = state.clone();
    rebased.rebase(&MAP);
    step_together(&mut state, &mut rebased, now);
}

#[test]
fn a_lock_flight_rebased_mid_flight_follows_the_mapped_path() {
    let mut state = view();
    state.set_camera(PlaneCamera::new(10.0, 5.0, 0.5));
    let rect = WorldRect::new(30.0, 6.0, 5.0, 2.0);
    state.lock(rect);
    assert!(
        state.is_anchored(),
        "a fill of an on-screen rectangle zooms about a point"
    );
    let mut now = Instant::now();
    for _ in 0..4 {
        now += Duration::from_millis(16);
        assert!(state.step(now));
    }
    let mut rebased = state.clone();
    rebased.rebase(&MAP);
    assert_eq!(rebased.locked(), Some(MAP.apply_rect(&rect)));
    step_together(&mut state, &mut rebased, now);
    assert!(rebased.is_lock_engaged());
    let fill = rebased.fill_camera(&MAP.apply_rect(&rect));
    assert_eq!(rebased.camera(), fill);
}

#[test]
fn a_drag_rebased_mid_drag_follows_the_mapped_path() {
    let index = PlaneIndex::from_items([(ItemId(1), WorldRect::new(0.0, 0.0, 4.0, 2.0))]);
    let context = PlaneInputContext::new(&index);
    let mut state = view();
    state.set_camera(PlaneCamera::new(10.0, 5.0, 0.5));
    let mut controller = PlaneController::default();
    let now = Instant::now();
    let mouse = |kind, x, y| MouseEvent::new(kind, Point::new(x, y));
    let left = MouseButton::Left;
    controller.handle_mouse(
        &mouse(MouseEventKind::Down(left), 70, 30),
        &mut state,
        &context,
        now,
    );
    controller.handle_mouse(
        &mouse(MouseEventKind::Drag(left), 60, 25),
        &mut state,
        &context,
        now,
    );
    let mut rebased = state.clone();
    let mut rebased_controller = controller.clone();
    rebased.rebase(&MAP);
    rebased_controller.rebase(&MAP);
    assert_same_view(&state, &rebased, 1e-9);
    let mapped_index = PlaneIndex::from_items([(
        ItemId(1),
        MAP.apply_rect(&WorldRect::new(0.0, 0.0, 4.0, 2.0)),
    )]);
    let mapped_context = PlaneInputContext::new(&mapped_index);
    for (x, y) in [(50, 20), (20, 5), (3, 38)] {
        controller.handle_mouse(
            &mouse(MouseEventKind::Drag(left), x, y),
            &mut state,
            &context,
            now,
        );
        rebased_controller.handle_mouse(
            &mouse(MouseEventKind::Drag(left), x, y),
            &mut rebased,
            &mapped_context,
            now,
        );
        assert_same_view(&state, &rebased, 1e-9);
    }
}

#[test]
fn a_fill_maps_the_rectangle_onto_the_viewport() {
    let state = view();
    let rect = WorldRect::new(-7.0, 3.0, 25.0, 10.0);
    let camera = state.fill_camera(&rect);
    assert_eq!(camera.zoom, 4.0);
    let (left, top) = camera.to_screen(VIEWPORT, rect.x, rect.y);
    let (right, bottom) = camera.to_screen(VIEWPORT, rect.right(), rect.bottom());
    assert_eq!((left, top, right, bottom), (0.0, 0.0, 100.0, 40.0));
    // Another aspect is shown whole, centred.
    let tall = WorldRect::new(0.0, 0.0, 10.0, 20.0);
    let camera = state.fill_camera(&tall);
    assert_eq!(camera.zoom, 2.0);
    assert_eq!(camera.to_screen(VIEWPORT, 5.0, 10.0), (50.0, 20.0));
}

fn fly(state: &mut PlaneState, mut now: Instant) -> Instant {
    let mut frames = 0;
    loop {
        now += Duration::from_millis(16);
        if !state.step(now) {
            return now;
        }
        frames += 1;
        assert!(frames < 1000);
    }
}

#[test]
fn a_lock_flies_there_and_stays_exact_across_resizes() {
    let mut state = view();
    let rect = WorldRect::new(40.0, 10.0, 50.0, 20.0);
    state.lock(rect);
    assert!(!state.is_lock_engaged());
    fly(&mut state, Instant::now());
    assert!(state.is_lock_engaged());
    assert_eq!(state.camera(), state.fill_camera(&rect));
    for viewport in [
        Rect::new(0, 0, 160, 50),
        Rect::new(0, 0, 37, 11),
        Rect::new(3, 2, 80, 24),
        Rect::new(0, 0, 1, 1),
        Rect::new(0, 0, 100, 40),
    ] {
        state.set_viewport(viewport);
        assert!(
            !state.is_animating(),
            "a resize while locked does not animate"
        );
        assert!(state.is_lock_engaged());
        assert_eq!(state.camera(), PlaneCamera::filling(&rect, viewport));
    }
    // A morphing rectangle is followed exactly.
    let morphed = WorldRect::new(42.0, 11.0, 30.0, 12.0);
    assert!(state.set_lock_rect(morphed));
    assert_eq!(state.camera(), state.fill_camera(&morphed));
    assert!(!state.is_animating());
}

#[test]
fn a_resize_mid_flight_re_aims_the_flight() {
    let mut state = view();
    let rect = WorldRect::new(40.0, 10.0, 50.0, 20.0);
    state.lock(rect);
    let mut now = Instant::now();
    for _ in 0..3 {
        now += Duration::from_millis(16);
        assert!(state.step(now));
    }
    let before = state.camera();
    let resized = Rect::new(0, 0, 150, 30);
    state.set_viewport(resized);
    assert_eq!(state.camera(), before, "the drawn camera does not jump");
    assert_eq!(state.target(), PlaneCamera::filling(&rect, resized));
    assert!(state.is_animating());
    fly(&mut state, now);
    assert!(state.is_lock_engaged());
    assert_eq!(state.camera(), PlaneCamera::filling(&rect, resized));
}

#[test]
fn manual_camera_changes_release_the_lock() {
    let rect = WorldRect::new(40.0, 10.0, 50.0, 20.0);
    let locked = || {
        let mut state = view();
        state.lock(rect);
        fly(&mut state, Instant::now());
        assert!(state.is_lock_engaged());
        state
    };
    let changes: [Change; 9] = [
        ("pan", |s| s.pan_by(3.0, 0.0)),
        ("pan step", |s| s.pan_step(Heading::Left)),
        ("zoom", |s| s.zoom_by(1.2, None)),
        ("zoom toward", |s| s.zoom_toward(0.8, Some((50.0, 20.0)))),
        ("drag", |s| {
            let from = s.camera();
            s.drag_to(from, 4.0, 1.0);
        }),
        ("jump", |s| s.jump_to((0.0, 0.0))),
        ("focus", |s| {
            s.focus(&WorldRect::new(0.0, 0.0, 1.0, 1.0), None);
        }),
        ("frame", |s| s.frame(WorldBounds::new(0.0, 0.0, 10.0, 10.0))),
        ("set camera", |s| {
            s.set_camera(PlaneCamera::new(0.0, 0.0, 1.0));
        }),
    ];
    for (name, change) in changes {
        let mut state = locked();
        change(&mut state);
        assert_eq!(state.locked(), None, "{name}");
        // A resize no longer moves the camera.
        let camera = state.camera();
        state.set_viewport(Rect::new(0, 0, 60, 20));
        assert_eq!(state.camera(), camera, "{name}");
    }
    // Settling and rebasing keep it.
    let mut state = locked();
    state.settle();
    state.rebase(&MAP);
    assert!(state.is_lock_engaged());
    // Without a lock, a lock rectangle is refused.
    state.unlock();
    assert!(!state.set_lock_rect(rect));
}

#[test]
fn visible_from_a_camera_changes_nothing() {
    let index = PlaneIndex::from_items([
        (ItemId(1), WorldRect::new(0.0, 0.0, 20.0, 5.0)),
        (ItemId(2), WorldRect::new(500.0, 500.0, 20.0, 5.0)),
        (ItemId(3), WorldRect::new(505.0, 503.0, 2.0, 0.5)),
    ]);
    let mut state = view();
    state.set_camera(PlaneCamera::new(10.0, 2.0, 1.0));
    state.set_target(PlaneCamera::new(510.0, 502.0, 2.0));
    let before = state.clone();
    let landing = state.visible_from(&index, state.target(), state.viewport());
    assert_eq!(state, before);
    let ids: Vec<_> = landing.iter().map(|v| v.id).collect();
    assert_eq!(ids, [ItemId(2), ItemId(3)]);
    assert_eq!(landing[0].size, ScreenSize::new(40.0, 10.0));
    assert_eq!(landing[0].level, DetailLevel::Reflowed);
    assert_eq!(landing[1].level, DetailLevel::Label);
    // From the drawn camera it agrees with `visible`.
    let here = state.visible_from(&index, state.camera(), state.viewport());
    let ids: Vec<_> = here.iter().map(|v| v.id).collect();
    assert_eq!(ids, state.visible(&index));
    assert_eq!(here[0].level, state.detail_level(&here[0].rect));
}

#[test]
fn camera_mapping_agrees_with_the_state_bit_for_bit() {
    let mut state = view();
    state.set_camera(PlaneCamera::new(3.25, -7.5, 0.37));
    let camera = state.camera();
    for (x, y) in probes(&state) {
        assert_eq!(camera.to_screen(VIEWPORT, x, y), state.to_screen(x, y));
    }
    assert_eq!(camera.visible_world(VIEWPORT), state.visible_world());
    assert_eq!(
        camera.to_world(VIEWPORT, 12.0, 9.0),
        state.to_world(12.0, 9.0)
    );
}

#[test]
fn item_transitions_rebase_with_the_camera() {
    let mut transitions = ItemTransitions::default();
    let now = Instant::now();
    let a = PlaneIndex::from_items([(ItemId(1), WorldRect::new(0.0, 0.0, 10.0, 3.0))]);
    let b = PlaneIndex::from_items([(ItemId(1), WorldRect::new(40.0, 8.0, 10.0, 3.0))]);
    transitions.retarget(now, &a);
    let later = now + Duration::from_millis(500);
    transitions.retarget(later, &b);
    let mid = later + Duration::from_millis(80);
    let drawn = transitions.rect(ItemId(1), mid).expect("tracked");
    transitions.rebase(&MAP);
    let mapped = transitions.rect(ItemId(1), mid).expect("tracked");
    let expected = MAP.apply_rect(&drawn);
    assert!((mapped.x - expected.x).abs() < 1e-9 && (mapped.y - expected.y).abs() < 1e-9);
    assert!((mapped.width - expected.width).abs() < 1e-9);
}

#[test]
fn a_lift_rebases_with_the_camera() {
    let mut lift = ItemLift::default();
    let now = Instant::now();
    let slot = WorldRect::new(0.0, 0.0, 10.0, 4.0);
    lift.lift(
        ItemId(1),
        slot,
        WorldRect::new(-10.0, -8.0, 40.0, 20.0),
        now,
    );
    let mid = now + Duration::from_millis(90);
    let drawn = lift.rect(mid).expect("lifted");
    lift.rebase(&MAP);
    let mapped = lift.rect(mid).expect("lifted");
    let expected = MAP.apply_rect(&drawn);
    assert!((mapped.x - expected.x).abs() < 1e-9 && (mapped.y - expected.y).abs() < 1e-9);
    assert!((mapped.height - expected.height).abs() < 1e-9);
    assert_eq!(lift.slot(), Some(MAP.apply_rect(&slot)));
}
