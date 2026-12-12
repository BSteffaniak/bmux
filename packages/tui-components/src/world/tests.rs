//! Tests of the world: projections, clipping, painter's order, the picture cache, input and
//! the camera controls.

use std::cell::Cell;
use std::hash::{Hash, Hasher};

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode,
    LogicalRect, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::cache::PictureCacheConfig;
use bmux_tui::projection::ProjectionClass;
use bmux_tui::style::{Color, Style};
use bmux_tui::terminal::Terminal;
use bmux_tui::text::{Line, Span};

use super::*;

const VIEWPORT: Rect = Rect::new(0, 0, 80, 30);
const SIZE: Size = Size::new(20, 8);

/// Rows of text; a press selects the row under it, the wheel counts notches and keys count
/// strokes.
struct Rows<'s> {
    id: &'static str,
    selected: &'s Cell<Option<u16>>,
    wheel: &'s Cell<u32>,
    keys: &'s Cell<u32>,
}

impl Component for Rows<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        LayoutNode::leaf(
            LayoutId::new(self.id),
            constraints.constrain(LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            )),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let area = layout.terminal_rect(0, 0);
        for y in 0..area.height {
            let style = if self.selected.get() == Some(y) {
                Style::new().fg(Color::Black).bg(Color::Yellow)
            } else {
                Style::new().fg(Color::White).bg(Color::Blue)
            };
            cx.replace_blanks(0, i64::from(y), area.width, style);
            cx.write_line(
                LocalRect::new(0, i64::from(y), area.width, 1),
                &Line::from_spans(vec![Span::styled(format!("{} row {y}", self.id), style)]),
            );
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        match event {
            Event::Mouse(mouse) => {
                let area = cx.visible_rect(LogicalRect::new(
                    0,
                    0,
                    layout.size.width,
                    layout.size.height,
                ));
                if !area.contains(mouse.position) {
                    return EventOutcome::Ignored;
                }
                let (_, row) = cx.local_point(mouse.position);
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.selected.set(u16::try_from(row).ok());
                        EventOutcome::Redraw
                    }
                    MouseEventKind::ScrollDown => {
                        self.wheel.set(self.wheel.get() + 1);
                        EventOutcome::Handled
                    }
                    _ => EventOutcome::Ignored,
                }
            }
            Event::Key(_) => {
                self.keys.set(self.keys.get() + 1);
                EventOutcome::Handled
            }
            _ => EventOutcome::Ignored,
        }
    }

    fn revision(&self) -> ComponentRevision {
        let mut hasher = std::hash::DefaultHasher::new();
        self.selected.get().hash(&mut hasher);
        ComponentRevision::new(0, hasher.finish())
    }
}

/// Caller state for a world of row surfaces.
#[derive(Default)]
struct State {
    selected: [Cell<Option<u16>>; 4],
    wheel: [Cell<u32>; 4],
    keys: [Cell<u32>; 4],
}

const NAMES: [&str; 4] = ["a", "b", "c", "d"];

impl State {
    fn rows(&self, k: usize) -> Rows<'_> {
        Rows {
            id: NAMES[k],
            selected: &self.selected[k],
            wheel: &self.wheel[k],
            keys: &self.keys[k],
        }
    }

    /// One surface at `placement`.
    fn single(&self, placement: Placement) -> World<'_> {
        World::new("test").with(Surface::component(
            SurfaceId(0),
            placement,
            SIZE,
            self.rows(0),
        ))
    }
}

const fn head_on() -> Placement {
    Placement::facing_viewer(Vec3::ZERO, 0.1)
}

fn faced(world: &World<'_>, id: SurfaceId) -> Camera {
    let mut orbit = OrbitCamera::DEFAULT;
    assert!(orbit.face(world, id, VIEWPORT));
    orbit.camera()
}

/// Paint `world` through `layout` into a fresh frame.
fn paint(world: &World<'_>, layout: &WorldLayout) -> Buffer {
    let mut buffer = Buffer::empty(VIEWPORT);
    let mut frame = Frame::new(&mut buffer);
    world.paint(&mut PaintCx::new(&mut frame), layout);
    drop(frame);
    buffer
}

fn text(buffer: &Buffer) -> String {
    let area = buffer.area();
    (area.y..area.bottom())
        .map(|y| {
            (area.x..area.right())
                .map(|x| {
                    buffer
                        .get(Point::new(x, y))
                        .map_or_else(|| " ".to_owned(), |cell| cell.symbol.as_str().to_owned())
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

const fn press(point: Point) -> Event {
    Event::Mouse(MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        point,
    ))
}

const fn release(point: Point) -> Event {
    Event::Mouse(MouseEvent::new(
        MouseEventKind::Up(MouseButton::Left),
        point,
    ))
}

#[test]
fn a_surface_faced_head_on_is_drawn_exactly() {
    let state = State::default();
    let world = state.single(head_on());
    let camera = faced(&world, SurfaceId(0));
    let layout = world.layout(&camera, VIEWPORT);
    let placed = layout.surface(SurfaceId(0)).expect("drawn");
    assert_eq!(
        placed.view.projection().class(),
        ProjectionClass::IntegerTranslate
    );
    let offset = placed.view.projection().translation().expect("whole cells");
    // The surface's upper-left middle cell lands on the viewport's centre.
    assert_eq!(offset, [40 - 10, 15 - 4]);
    assert!((placed.view.scale_at([10.0, 4.0]).expect("in front") - 1.0).abs() < 1e-9);
    // Drawn exactly as painting the component there over its fill.
    let drawn = paint(&world, &layout);
    let mut expected = Buffer::empty(VIEWPORT);
    let mut frame = Frame::new(&mut expected);
    let rows = state.rows(0);
    let mut cx = PaintCx::new(&mut frame);
    cx.with_child(
        30,
        11,
        LocalRect::new(0, 0, SIZE.width, SIZE.height),
        |cx| {
            for y in 0..SIZE.height {
                cx.replace_blanks(0, i64::from(y), SIZE.width, Style::new());
            }
            let layout = rows.layout(Constraints::tight(SIZE), &mut LayoutCx::new());
            rows.paint(&layout, cx);
        },
    );
    drop(frame);
    assert_eq!(text(&drawn), text(&expected));
    assert!(drawn == expected, "cells and styles equal");
}

#[test]
fn the_homography_agrees_with_the_lens() {
    let state = State::default();
    let mut checked = 0;
    for (yaw, pitch, roll) in [
        (0.3, 0.0, 0.0),
        (-0.7, 0.4, 0.1),
        (1.2, -0.3, -0.4),
        (0.0, 1.1, 0.0),
    ] {
        let placement = Placement::turned(Vec3::new(0.3, -0.2, 0.5), yaw, pitch, roll, 0.12);
        let world = state.single(placement);
        let camera = Camera::new(Vec3::new(0.5, 0.8, 6.0), Vec3::ZERO);
        let layout = world.layout(&camera, VIEWPORT);
        let lens = Lens::new(&camera, VIEWPORT.size(), 2.0).expect("a lens");
        let Some(placed) = layout.surface(SurfaceId(0)) else {
            continue;
        };
        for [u, v] in [
            [0.0, 0.0],
            [20.0, 0.0],
            [20.0, 8.0],
            [0.0, 8.0],
            [7.5, 3.25],
        ] {
            let world_point = placement.point(SIZE, 2.0, u, v);
            let expected = lens.project(world_point).expect("in front");
            let got = placed.view.projection().project([u, v]).expect("in front");
            assert!(
                (expected[0] - got[0]).abs() < 1e-9 && (expected[1] - got[1]).abs() < 1e-9,
                "{yaw} {pitch} {roll} at {u},{v}: {expected:?} vs {got:?}"
            );
            assert!((placed.view.depth_at([u, v]) - lens.depth(world_point)).abs() < 1e-9);
            checked += 1;
        }
    }
    assert!(checked >= 15);
}

#[test]
fn degenerate_cameras_cull_without_panicking() {
    let state = State::default();
    let world = state.single(head_on());
    // An eye on its target has no basis.
    let layout = world.layout(&Camera::new(Vec3::ZERO, Vec3::ZERO), VIEWPORT);
    assert_eq!(layout.placed(), &[]);
    assert_eq!(layout.culled(), &[(SurfaceId(0), Culled::Camera)]);
    // Behind the camera.
    let behind = Camera::new(Vec3::new(0.0, 0.0, 5.0), Vec3::new(0.0, 0.0, 10.0));
    assert_eq!(
        world.layout(&behind, VIEWPORT).culled(),
        &[(SurfaceId(0), Culled::Behind)]
    );
    // Seen from behind: culled one-sided, drawn (mirrored) two-sided.
    let back = Camera::new(Vec3::new(0.0, 0.0, -5.0), Vec3::ZERO);
    assert_eq!(
        world.layout(&back, VIEWPORT).culled(),
        &[(SurfaceId(0), Culled::BackFace)]
    );
    let glass = World::new("glass")
        .with(Surface::component(SurfaceId(0), head_on(), SIZE, state.rows(0)).two_sided(true));
    let layout = glass.layout(&back, VIEWPORT);
    assert!(
        !layout
            .surface(SurfaceId(0))
            .expect("drawn")
            .view
            .front_facing()
    );
    let _ = paint(&glass, &layout);
    // Side-on.
    let sideways = Camera::new(Vec3::new(5.0, 0.0, 0.0), Vec3::ZERO);
    assert_eq!(
        world.layout(&sideways, VIEWPORT).culled(),
        &[(SurfaceId(0), Culled::Sideways)]
    );
    let glass_sideways = glass.layout(&sideways, VIEWPORT);
    assert_eq!(glass_sideways.culled(), &[(SurfaceId(0), Culled::Sideways)]);
    // Beyond the far plane.
    let far = Camera::new(Vec3::new(0.0, 0.0, 50.0), Vec3::ZERO).clip(0.1, 20.0);
    assert_eq!(
        world.layout(&far, VIEWPORT).culled(),
        &[(SurfaceId(0), Culled::Beyond)]
    );
    // A parallel up vector falls back to another axis; nonsense values are sanitized.
    let up = Camera::new(Vec3::new(0.0, 5.0, 0.0), Vec3::ZERO).up(Vec3::Y);
    assert!(up.basis().is_some());
    let wild = Camera::new(Vec3::new(0.0, 0.0, 5.0), Vec3::ZERO)
        .fov(f64::NAN)
        .clip(-1.0, f64::INFINITY);
    let sane = wild.sanitized();
    assert!(sane.fov_y.is_finite() && sane.near >= MIN_NEAR && sane.far > sane.near);
    assert!(
        world
            .layout(&wild, VIEWPORT)
            .surface(SurfaceId(0))
            .is_some()
    );
    // An empty viewport.
    assert_eq!(
        world
            .layout(&Camera::default(), Rect::new(0, 0, 0, 10))
            .culled(),
        &[(SurfaceId(0), Culled::Camera)]
    );
}

/// A floor under the eye's level, its top row away from the default camera.
fn floor() -> Placement {
    Placement::new(
        Vec3::new(0.0, -1.0, 0.0),
        Vec3::X,
        Vec3::new(0.0, 0.0, -1.0),
        0.5,
    )
    .expect("a placement")
}

#[test]
fn a_surface_crossing_the_near_plane_is_drawn_only_beyond_it() {
    let state = State::default();
    let world = state.single(floor());
    // Standing above the floor's near half, looking along it.
    let camera =
        Camera::new(Vec3::new(0.5, 0.0, 3.0), Vec3::new(-0.4, -0.6, -4.0)).clip(3.0, 100.0);
    let layout = world.layout(&camera, VIEWPORT);
    let placed = layout.surface(SurfaceId(0)).expect("drawn");
    assert!(placed.view.crosses_clip_planes());
    assert!(placed.view.corner_depths().iter().any(|z| *z < 3.0));
    assert!(placed.view.corner_depths().iter().any(|z| *z > 3.0));
    // The clips are exactly the cells whose samples lie between the planes; the floor between
    // the camera and the near plane is cut away.
    let mut inside = 0;
    let mut cut = 0;
    let whole = bmux_tui::resample::PictureMapping::new(
        Rect::new(0, 0, SIZE.width, SIZE.height),
        *placed.view.projection(),
        [0, 0],
        VIEWPORT,
    );
    for y in 0..VIEWPORT.height {
        for x in 0..VIEWPORT.width {
            let point = Point::new(x, y);
            let in_clip = placed.clips.iter().any(|clip| clip.contains(point));
            let between = placed.draws[0]
                .sample(i64::from(x), i64::from(y))
                .is_some_and(|local| (3.0..=100.0).contains(&placed.view.depth_at(local)));
            assert_eq!(in_clip, between, "{point:?}");
            inside += usize::from(in_clip);
            cut += usize::from(whole.to_local(point).is_some_and(|_| !in_clip));
        }
    }
    assert!(inside > 0 && cut > 0, "{inside} {cut}");
    // Painting writes only cells showing the surface beyond the near plane.
    let buffer = paint(&world, &layout);
    let blank = Buffer::empty(VIEWPORT);
    for y in 0..VIEWPORT.height {
        for x in 0..VIEWPORT.width {
            let point = Point::new(x, y);
            if buffer.get(point) != blank.get(point) {
                let local = placed.to_local(point).expect("a cell of the surface");
                let depth = placed
                    .view
                    .depth_at([f64::from(local.x) + 0.5, f64::from(local.y) + 0.5]);
                assert!(depth > 2.0, "{point:?} at depth {depth}");
            }
        }
    }
}

#[test]
fn many_degenerate_views_never_produce_non_finite_geometry() {
    let state = State::default();
    let mut drawn = 0;
    for step in 0..60_u32 {
        let t = f64::from(step) / 60.0;
        let yaw = t * std::f64::consts::TAU * 3.0;
        let pitch = (t - 0.5) * 3.2;
        let placement = Placement::turned(Vec3::ZERO, yaw, pitch, t, 0.2);
        let world = state
            .single(placement)
            .with(Surface::component(SurfaceId(1), floor(), SIZE, state.rows(1)).two_sided(true));
        for distance in [0.0, 1.0e-6, 0.05, 0.4, 3.0, 1.0e7] {
            let camera = Camera::new(Vec3::new(0.0, 0.1, distance), Vec3::new(0.0, 0.0, -1.0))
                .clip(0.01, 1.0e6);
            let layout = world.layout(&camera, VIEWPORT);
            for placed in layout.placed() {
                for draw in &placed.draws {
                    let visible = draw.visible();
                    assert!(visible.right() <= VIEWPORT.right());
                    assert!(visible.bottom() <= VIEWPORT.bottom());
                    for y in visible.y..visible.bottom() {
                        for x in visible.x..visible.right() {
                            if let Some(local) = draw.sample(i64::from(x), i64::from(y)) {
                                assert!(local[0].is_finite() && local[1].is_finite());
                            }
                        }
                    }
                }
                if let Some(scale) = placed.view.scale_at([10.0, 4.0]) {
                    assert!(scale.is_finite() && scale >= 0.0);
                }
                drawn += 1;
            }
            let _ = paint(&world, &layout);
        }
    }
    assert!(drawn > 50, "{drawn}");
}

#[test]
fn painters_order_is_by_layer_then_depth_then_identity() {
    let state = State::default();
    let at = |z: f64| Placement::facing_viewer(Vec3::new(0.0, 0.0, z), 0.1);
    let world = World::new("order")
        .with(Surface::component(
            SurfaceId(3),
            at(0.0),
            SIZE,
            state.rows(0),
        ))
        .with(Surface::component(
            SurfaceId(1),
            at(-2.0),
            SIZE,
            state.rows(1),
        ))
        .with(Surface::component(
            SurfaceId(2),
            at(0.0),
            SIZE,
            state.rows(2),
        ))
        .with(Surface::component(SurfaceId(0), at(1.0), SIZE, state.rows(3)).layer(-1));
    let camera = Camera::new(Vec3::new(0.0, 0.0, 8.0), Vec3::ZERO);
    let order: Vec<SurfaceId> = world
        .layout(&camera, VIEWPORT)
        .placed()
        .iter()
        .map(|p| p.id)
        .collect();
    // The lower layer first; then the farthest; equal depths by identity.
    assert_eq!(
        order,
        vec![SurfaceId(0), SurfaceId(1), SurfaceId(2), SurfaceId(3)]
    );
}

#[test]
fn the_front_most_surface_takes_the_press() {
    let state = State::default();
    let at = |x: f64, z: f64| Placement::turned(Vec3::new(x, 0.0, z), 0.3, 0.1, 0.0, 0.1);
    // Two overlapping tilted surfaces, the second nearer.
    let world = World::new("overlap")
        .with(Surface::component(
            SurfaceId(0),
            at(0.0, 0.0),
            SIZE,
            state.rows(0),
        ))
        .with(Surface::component(
            SurfaceId(1),
            at(0.6, 1.0),
            SIZE,
            state.rows(1),
        ));
    let camera = Camera::new(Vec3::new(0.0, 0.0, 8.0), Vec3::ZERO);
    let layout = world.layout(&camera, VIEWPORT);
    let near = layout.surface(SurfaceId(1)).expect("drawn");
    let far = layout.surface(SurfaceId(0)).expect("drawn");
    let mut input = WorldInput::default();
    let mut both = 0;
    for y in 0..VIEWPORT.height {
        for x in 0..VIEWPORT.width {
            let point = Point::new(x, y);
            let expected = near
                .to_local(point)
                .map(|local| (SurfaceId(1), local))
                .or_else(|| far.to_local(point).map(|local| (SurfaceId(0), local)));
            let routed = input.route(&press(point), &world, &layout);
            assert_eq!(routed.surface.zip(routed.local), expected, "{point:?}");
            both += usize::from(near.to_local(point).is_some() && far.to_local(point).is_some());
            let _ = input.route(&release(point), &world, &layout);
        }
    }
    assert!(both > 0, "the surfaces overlap");
}

#[test]
fn a_click_through_perspective_selects_the_row_it_shows() {
    let state = State::default();
    let placement = Placement::turned(Vec3::ZERO, 0.6, 0.35, 0.0, 0.12);
    let world = state.single(placement);
    let camera = Camera::new(Vec3::new(0.0, 0.5, 4.0), Vec3::ZERO);
    let layout = world.layout(&camera, VIEWPORT);
    let placed = layout.surface(SurfaceId(0)).expect("drawn");
    assert_eq!(
        placed.view.projection().class(),
        ProjectionClass::Projective
    );
    let mut checked = 0;
    for y in 0..VIEWPORT.height {
        for x in 0..VIEWPORT.width {
            let point = Point::new(x, y);
            let Some(local) = placed.to_local(point) else {
                continue;
            };
            let mut input = WorldInput::default();
            let routed = input.route(&press(point), &world, &layout);
            assert_eq!(routed.surface, Some(SurfaceId(0)));
            assert_eq!(routed.outcome, EventOutcome::Redraw);
            assert_eq!(state.selected[0].get(), Some(local.y), "{point:?}");
            assert_eq!(input.focused(), Some(SurfaceId(0)));
            assert_eq!(input.captured(), Some(SurfaceId(0)));
            checked += 1;
        }
    }
    assert!(checked > 50, "{checked}");
}

#[test]
fn wheel_and_keys_go_to_the_focused_surface() {
    let state = State::default();
    let at = |x: f64| Placement::facing_viewer(Vec3::new(x, 0.0, 0.0), 0.1);
    let world = World::new("focus")
        .with(Surface::component(
            SurfaceId(0),
            at(-1.2),
            SIZE,
            state.rows(0),
        ))
        .with(Surface::component(
            SurfaceId(1),
            at(1.2),
            SIZE,
            state.rows(1),
        ));
    let camera = Camera::new(Vec3::new(0.0, 0.0, 8.0), Vec3::ZERO);
    let layout = world.layout(&camera, VIEWPORT);
    let centre = |id: SurfaceId| {
        let visible = layout.surface(id).expect("drawn").draws[0].visible();
        Point::new(
            visible.x + visible.width / 2,
            visible.y + visible.height / 2,
        )
    };
    let (left, right) = (centre(SurfaceId(0)), centre(SurfaceId(1)));
    let wheel = |point| Event::Mouse(MouseEvent::new(MouseEventKind::ScrollDown, point));
    let key = Event::Key(KeyStroke::simple(KeyCode::Char('x')));
    let mut input = WorldInput::default();
    // Nothing focused: the wheel and keys are not consumed (the camera gets them).
    assert!(!input.route(&wheel(left), &world, &layout).consumed());
    assert!(!input.route(&key, &world, &layout).consumed());
    // Focus the left surface: its wheel and keys are its own; the right one's wheel is not.
    assert!(input.route(&press(left), &world, &layout).focus_changed);
    let _ = input.route(&release(left), &world, &layout);
    assert!(input.route(&wheel(left), &world, &layout).consumed());
    assert!(!input.route(&wheel(right), &world, &layout).consumed());
    assert!(input.route(&key, &world, &layout).consumed());
    assert_eq!((state.wheel[0].get(), state.wheel[1].get()), (1, 0));
    assert_eq!((state.keys[0].get(), state.keys[1].get()), (1, 0));
    // A press on nothing clears the focus.
    assert!(
        input
            .route(&press(Point::new(0, 0)), &world, &layout)
            .focus_changed
    );
    assert_eq!(input.focused(), None);
    // A focused surface no longer drawn loses the focus.
    let _ = input.route(&press(right), &world, &layout);
    let _ = input.route(&release(right), &world, &layout);
    let away = world.layout(
        &Camera::new(Vec3::new(0.0, 0.0, -8.0), Vec3::ZERO),
        VIEWPORT,
    );
    let routed = input.route(&key, &world, &away);
    assert!(routed.focus_changed && !routed.consumed());
    assert_eq!(input.focused(), None);
}

#[test]
fn a_captured_drag_follows_the_surface_off_its_cells() {
    let state = State::default();
    let world = state.single(head_on());
    let layout = world.layout(&faced(&world, SurfaceId(0)), VIEWPORT);
    let mut input = WorldInput::default();
    let _ = input.route(&press(Point::new(35, 12)), &world, &layout);
    assert_eq!(input.captured(), Some(SurfaceId(0)));
    let drag = Event::Mouse(MouseEvent::new(
        MouseEventKind::Drag(MouseButton::Left),
        Point::new(2, 2),
    ));
    assert_eq!(
        input.route(&drag, &world, &layout).surface,
        Some(SurfaceId(0))
    );
    let routed = input.route(&release(Point::new(2, 2)), &world, &layout);
    assert_eq!(routed.surface, Some(SurfaceId(0)));
    assert_eq!(input.captured(), None);
}

/// Draw one turned surface through `terminal` with the camera `camera`.
fn draw(terminal: &mut Terminal<Vec<u8>>, state: &State, camera: &Camera) {
    terminal
        .draw(|cx| {
            let world = state.single(Placement::turned(Vec3::ZERO, 0.4, 0.2, 0.0, 0.1));
            let layout = world.layout(camera, VIEWPORT);
            world.paint(cx, &layout);
        })
        .expect("drawn");
}

#[test]
fn surfaces_are_recorded_once_while_the_camera_moves() {
    let state = State::default();
    let mut terminal = Terminal::new(Vec::new(), VIEWPORT);
    terminal.set_picture_cache(Some(PictureCacheConfig {
        verify: false,
        ..PictureCacheConfig::DEFAULT
    }));
    let camera = |k: u32| Camera::new(Vec3::new(f64::from(k) * 0.05, 0.3, 5.0), Vec3::ZERO);
    for k in 0..12 {
        draw(&mut terminal, &state, &camera(k));
    }
    let moving = terminal.picture_cache_stats().expect("a cache");
    // The surface's source was recorded, confirmed, then reused every frame.
    assert!(moving.hits >= 9, "{moving:?}");
    // A still camera: the world itself is drawn from its picture.
    for _ in 0..8 {
        draw(&mut terminal, &state, &camera(11));
    }
    let still = terminal.picture_cache_stats().expect("a cache");
    assert!(still.hits >= moving.hits + 8, "{still:?}");
    assert!(still.recorded <= moving.recorded + 2, "{still:?}");
    assert_eq!(still.revision_mismatches, 0);
}

#[test]
fn cached_and_verified_world_frames_write_what_painting_writes() {
    let state = State::default();
    let mut terminals = [true, false].map(|verify| {
        let mut cached = Terminal::new(Vec::new(), VIEWPORT);
        cached.set_picture_cache(Some(PictureCacheConfig {
            verify,
            ..PictureCacheConfig::DEFAULT
        }));
        cached
    });
    let mut plain = Terminal::new(Vec::new(), VIEWPORT);
    plain.set_picture_cache(None);
    for k in 0..12_u32 {
        let camera = Camera::new(Vec3::new(f64::from(k / 4) * 0.1, 0.3, 5.0), Vec3::ZERO);
        draw(&mut plain, &state, &camera);
        for cached in &mut terminals {
            draw(cached, &state, &camera);
            assert_eq!(cached.writer(), plain.writer(), "frame {k}");
        }
    }
    for cached in &terminals {
        let counters = cached.picture_cache_stats().expect("a cache");
        assert_eq!(counters.revision_mismatches, 0, "{counters:?}");
    }
}

#[test]
fn scale_is_larger_near_the_camera() {
    let state = State::default();
    let world = state.single(floor());
    let camera = Camera::new(Vec3::new(0.0, 1.0, 6.0), Vec3::new(0.0, -1.0, 0.0));
    let layout = world.layout(&camera, VIEWPORT);
    let view = &layout.surface(SurfaceId(0)).expect("drawn").view;
    // The floor's top row is far (its up points away), its bottom row near.
    let far = view.scale_at([10.0, 0.0]).expect("in front");
    let near = view.scale_at([10.0, 8.0]).expect("in front");
    assert!(near > far * 1.2, "{near} {far}");
    let (lo, hi) = view.scale_range();
    assert!(lo <= far + 1e-12 && hi >= near - 1e-12);
}

#[test]
fn the_controller_orbits_pans_dollies_and_fits() {
    let state = State::default();
    let world = state.single(head_on());
    let mut orbit = OrbitCamera::DEFAULT;
    orbit.fit(&world, VIEWPORT);
    let layout = world.layout(&orbit.camera(), VIEWPORT);
    let visible = layout.surface(SurfaceId(0)).expect("drawn").draws[0].visible();
    // Fitted: the whole surface is in the viewport, as large as it fits.
    assert!(visible.width <= VIEWPORT.width && visible.height <= VIEWPORT.height);
    assert!(visible.width >= VIEWPORT.width - 2 || visible.height >= VIEWPORT.height - 2);
    let mut controller = CameraController::default();
    let before = orbit;
    assert!(controller.key(KeyStroke::simple(KeyCode::Left), &mut orbit));
    assert!((orbit.yaw - before.yaw).abs() > 0.0);
    assert!(controller.key(KeyStroke::simple(KeyCode::Char('+')), &mut orbit));
    assert!(orbit.distance < before.distance);
    assert!(controller.key(KeyStroke::simple(KeyCode::Char(']')), &mut orbit));
    assert!(orbit.fov_y > before.fov_y);
    let target = orbit.target;
    let shift = bmux_keyboard::Modifiers {
        shift: true,
        ..bmux_keyboard::Modifiers::NONE
    };
    assert!(controller.key(KeyStroke::with_modifiers(KeyCode::Right, shift), &mut orbit));
    assert_ne!(orbit.target, target);
    assert!(!controller.key(KeyStroke::simple(KeyCode::Char('z')), &mut orbit));
    // Mouse: a drag orbits (the pitch stops short of the poles), the wheel dollies.
    let yaw = orbit.yaw;
    let _ = controller.mouse(
        MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(10, 10)),
        &mut orbit,
    );
    assert!(controller.mouse(
        MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(30, 200)),
        &mut orbit,
    ));
    assert!((orbit.yaw - yaw).abs() > 0.0);
    assert!((orbit.pitch - MAX_PITCH).abs() < 1e-12);
    assert!(controller.mouse(
        MouseEvent::new(MouseEventKind::Up(MouseButton::Left), Point::new(30, 200)),
        &mut orbit,
    ));
    let distance = orbit.distance;
    assert!(controller.mouse(
        MouseEvent::new(MouseEventKind::ScrollDown, Point::new(1, 1)),
        &mut orbit,
    ));
    assert!(orbit.distance > distance);
    // Facing a turned surface puts it in front, at scale one.
    let turned = state.single(Placement::turned(
        Vec3::new(1.0, 0.5, -2.0),
        0.8,
        0.3,
        0.0,
        0.1,
    ));
    assert!(orbit.face(&turned, SurfaceId(0), VIEWPORT));
    let layout = turned.layout(&orbit.camera(), VIEWPORT);
    let view = &layout.surface(SurfaceId(0)).expect("drawn").view;
    assert!((view.scale_at([10.0, 4.0]).expect("in front") - 1.0).abs() < 1e-6);
    assert!(!orbit.face(&turned, SurfaceId(9), VIEWPORT));
}

#[test]
fn closure_surfaces_are_told_their_view() {
    let seen = Cell::new(None);
    let world =
        World::new("closure").with(Surface::paint(SurfaceId(4), floor(), SIZE, |cx, frame| {
            seen.set(frame.view.scale_at([10.0, 4.0]));
            cx.write_line(
                LocalRect::new(0, 0, frame.size.width, 1),
                &Line::raw("hello"),
            );
        }));
    let camera = Camera::new(Vec3::new(0.0, 1.0, 6.0), Vec3::new(0.0, -1.0, 0.0));
    let layout = world.layout(&camera, VIEWPORT);
    let _ = paint(&world, &layout);
    assert!(seen.get().is_some_and(|scale| scale > 0.0));
    // Its input is reported for the caller, not consumed.
    let placed = layout.surface(SurfaceId(4)).expect("drawn");
    let point = (0..VIEWPORT.height)
        .flat_map(|y| (0..VIEWPORT.width).map(move |x| Point::new(x, y)))
        .find(|point| placed.to_local(*point).is_some())
        .expect("a visible cell");
    let routed = WorldInput::default().route(&press(point), &world, &layout);
    assert_eq!(routed.surface, Some(SurfaceId(4)));
    assert_eq!(routed.local, placed.to_local(point));
    assert!(!routed.consumed());
}

#[test]
fn routing_goes_by_identity_when_the_world_was_rebuilt_in_another_order() {
    let state = State::default();
    let left = Placement::facing_viewer(Vec3::new(-2.0, 0.0, 0.0), 0.1);
    let right = Placement::facing_viewer(Vec3::new(2.0, 0.0, 0.0), 0.1);
    let painted = World::new("order")
        .with(Surface::component(SurfaceId(0), left, SIZE, state.rows(0)))
        .with(Surface::component(SurfaceId(1), right, SIZE, state.rows(1)));
    let camera = Camera::new(Vec3::new(0.0, 0.0, 8.0), Vec3::ZERO);
    let layout = painted.layout(&camera, VIEWPORT);
    let placed = layout.surface(SurfaceId(0)).expect("drawn");
    let point = placed.draws[0].visible();
    let point = Point::new(point.x + 1, point.y + 3);
    let local = placed.to_local(point).expect("on the surface");
    // The next event's world: the same surfaces, added in the other order.
    let rebuilt = World::new("order")
        .with(Surface::component(SurfaceId(1), right, SIZE, state.rows(1)))
        .with(Surface::component(SurfaceId(0), left, SIZE, state.rows(0)));
    let routed = WorldInput::default().route(&press(point), &rebuilt, &layout);
    assert_eq!(routed.surface, Some(SurfaceId(0)));
    assert!(routed.consumed());
    assert_eq!(state.selected[0].get(), Some(local.y));
    assert_eq!(state.selected[1].get(), None);
    // A surface removed since the layout takes nothing (and nobody else does).
    let removed =
        World::new("order").with(Surface::component(SurfaceId(1), right, SIZE, state.rows(1)));
    let routed = WorldInput::default().route(&press(point), &removed, &layout);
    assert!(!routed.consumed());
    assert_eq!(state.selected[1].get(), None);
}

/// Draw one surface at `placement` through `terminal` with the camera `camera`.
fn draw_at(terminal: &mut Terminal<Vec<u8>>, state: &State, placement: Placement, camera: &Camera) {
    terminal
        .draw(|cx| {
            let world = state.single(placement);
            let layout = world.layout(camera, VIEWPORT);
            world.paint(cx, &layout);
        })
        .expect("drawn");
}

#[test]
fn a_content_change_under_a_still_camera_is_drawn() {
    let turned = Placement::turned(Vec3::ZERO, 0.4, 0.2, 0.0, 0.1);
    let perspective = Camera::new(Vec3::new(0.2, 0.3, 5.0), Vec3::ZERO);
    let facing = faced(&State::default().single(head_on()), SurfaceId(0));
    for (name, placement, camera) in [
        ("faced", head_on(), facing),
        ("perspective", turned, perspective),
    ] {
        let state = State::default();
        let mut cached = Terminal::new(Vec::new(), VIEWPORT);
        cached.set_picture_cache(Some(PictureCacheConfig {
            verify: false,
            ..PictureCacheConfig::DEFAULT
        }));
        let mut plain = Terminal::new(Vec::new(), VIEWPORT);
        plain.set_picture_cache(None);
        for frame in 0..10_u16 {
            let change = frame == 5 || frame == 8;
            if change {
                // Select a row: the content's revision changes, the camera does not.
                state.selected[0].set(Some(frame % 7));
            }
            let before = plain.writer().len();
            draw_at(&mut cached, &state, placement, &camera);
            draw_at(&mut plain, &state, placement, &camera);
            assert_eq!(cached.writer(), plain.writer(), "{name} frame {frame}");
            if change {
                // The change did reach the screen.
                assert!(plain.writer().len() > before, "{name} frame {frame}");
            }
        }
        let counters = cached.picture_cache_stats().expect("a cache");
        assert!(counters.hits > 0, "{name}: {counters:?}");
    }
}

#[test]
fn the_world_stages_native_draws_where_the_presenter_takes_them() {
    use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
    let state = State::default();
    let world = World::new("native")
        .with(Surface::component(
            SurfaceId(0),
            head_on(),
            SIZE,
            state.rows(0),
        ))
        .with(Surface::component(
            SurfaceId(1),
            Placement::turned(Vec3::new(2.5, 0.0, 0.0), 0.6, 0.0, 0.0, 0.1),
            SIZE,
            state.rows(1),
        ));
    // Head-on at scale one (cells), the other turned (projective).
    let camera = faced(&world, SurfaceId(0));
    let layout = world.layout(&camera, VIEWPORT);
    let classes: Vec<ProjectionClass> = layout
        .placed()
        .iter()
        .map(|p| p.view.projection().class())
        .collect();
    assert!(
        classes.contains(&ProjectionClass::IntegerTranslate),
        "{classes:?}"
    );
    assert!(
        classes.contains(&ProjectionClass::Projective),
        "{classes:?}"
    );
    let staged = |capabilities: PictureCapabilities| {
        let mut buffer = Buffer::empty(VIEWPORT);
        let mut frame = Frame::new(&mut buffer);
        frame.set_picture_capabilities(capabilities);
        world.paint(&mut PaintCx::new(&mut frame), &layout);
        let draws = frame.native_pictures().len();
        drop(frame);
        (draws, buffer)
    };
    let (none, cells) = staged(PictureCapabilities::CELLS_ONLY);
    assert_eq!(none, 0);
    // An affine presenter cannot draw the perspective surface: cells only.
    assert_eq!(
        staged(PictureCapabilities::native(NativeProjections::Affine)).0,
        0
    );
    // A projective one draws it natively, beside the same cells.
    let (native, beside) = staged(PictureCapabilities::native(NativeProjections::Projective));
    assert_eq!(native, 1);
    assert_eq!(text(&beside), text(&cells));
}

#[test]
fn face_keeps_a_sane_distance_for_any_field_of_view() {
    let state = State::default();
    let world = state.single(head_on());
    let clamped = {
        let mut orbit = OrbitCamera {
            fov_y: MAX_FOV,
            ..OrbitCamera::DEFAULT
        };
        assert!(orbit.face(&world, SurfaceId(0), VIEWPORT));
        orbit.distance
    };
    for fov_y in [
        0.0,
        -1.0,
        std::f64::consts::PI,
        4.0,
        f64::NAN,
        f64::INFINITY,
    ] {
        let mut orbit = OrbitCamera {
            fov_y,
            ..OrbitCamera::DEFAULT
        };
        assert!(orbit.face(&world, SurfaceId(0), VIEWPORT));
        assert!(
            orbit.distance.is_finite() && orbit.distance > 0.0,
            "{fov_y}: {}",
            orbit.distance
        );
        if fov_y >= MAX_FOV && fov_y.is_finite() {
            // Drawn with the clamped field of view, so faced at its distance.
            assert!((orbit.distance - clamped).abs() < 1e-9, "{fov_y}");
        }
        // The eye is in front of the surface.
        let layout = world.layout(&orbit.camera(), VIEWPORT);
        assert!(layout.surface(SurfaceId(0)).is_some(), "{fov_y}");
    }
    // An invalid cell aspect keeps the distance.
    for aspect in [0.0, f64::NAN] {
        let bad = World::new("bad")
            .cell_aspect(aspect)
            .with(Surface::component(
                SurfaceId(0),
                head_on(),
                SIZE,
                state.rows(1),
            ));
        let mut orbit = OrbitCamera::DEFAULT;
        assert!(orbit.face(&bad, SurfaceId(0), VIEWPORT));
        assert!((orbit.distance - OrbitCamera::DEFAULT.distance).abs() < 1e-12);
    }
}

/// A gallery of panels on an arc and a floor in front of it (the showcase's shapes).
fn gallery() -> Vec<(Placement, Size)> {
    let mut surfaces: Vec<(Placement, Size)> = (0..4_i32)
        .map(|index| {
            let angle = ((f64::from(index) - 1.5) * 27.0).to_radians();
            let center = Vec3::new(
                10.0 * libm::sin(angle),
                0.0,
                10.0f64.mul_add(-libm::cos(angle), 10.0),
            );
            (
                Placement::turned(center, -angle, 0.0, 0.0, 0.1),
                Size::new(40, 13),
            )
        })
        .collect();
    surfaces.push((
        Placement::new(
            Vec3::new(0.0, -1.6, 2.0),
            Vec3::X,
            Vec3::new(0.0, 0.0, -1.0),
            0.15,
        )
        .expect("a placement"),
        Size::new(64, 32),
    ));
    surfaces
}

#[test]
fn near_views_of_a_gallery_are_never_refused() {
    let surfaces = gallery();
    let viewport = Size::new(200, 60);
    let mut refused = Vec::new();
    for yaw in 0..24 {
        for pitch in -4..=4 {
            for step in 0..30 {
                for fov in [20.0_f64, 45.0, 90.0, 150.0] {
                    let orbit = OrbitCamera {
                        target: Vec3::new(0.0, 0.0, 0.0),
                        yaw: f64::from(yaw) * 15.0_f64.to_radians(),
                        pitch: f64::from(pitch) * 20.0_f64.to_radians(),
                        distance: 0.05 * libm::pow(2.0, f64::from(step) * 0.6),
                        fov_y: fov.to_radians(),
                    };
                    let Some(lens) = Lens::new(&orbit.camera(), viewport, World::CELL_ASPECT)
                    else {
                        continue;
                    };
                    for (index, (placement, size)) in surfaces.iter().enumerate() {
                        let seen =
                            super::view::view(&lens, placement, *size, World::CELL_ASPECT, true);
                        if let Err(Culled::Refused(error)) = seen {
                            refused.push((yaw, pitch, step, fov, index, error));
                        }
                    }
                }
            }
        }
    }
    assert!(refused.is_empty(), "{} refused: {refused:?}", refused.len());
}
