//! Tests of textured quads and of world surfaces in the depth buffer: occlusion, perspective,
//! transparency, decals, input through the depth buffer, the texture cache and text mode.

use std::cell::Cell;
use std::hash::{Hash, Hasher};

use bmux_color::Rgb;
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
use bmux_tui::style::{Color, Style};
use bmux_tui::terminal::Terminal;
use bmux_tui::text::{Line, Span};

use super::*;
use crate::world::{Camera, OrbitCamera, Placement, Surface, SurfaceId, Vec3, World, WorldInput};

const CELLS: Size = Size::new(48, 17);
const VIEWPORT: Rect = Rect::new(0, 0, 48, 17);

fn view(camera: &Camera) -> View {
    View::new(camera, CELLS, 2.0).expect("a view")
}

fn at(x: f64, y: f64, z: f64) -> Instance {
    Instance::new(Transform::at(Vec3::new(x, y, z)).affine())
}

/// A sign facing `+z` at the origin, 4 wide and 2 tall.
fn sign() -> TexturedQuad {
    TexturedQuad::new([
        Vec3::new(-2.0, 1.0, 0.0),
        Vec3::new(2.0, 1.0, 0.0),
        Vec3::new(2.0, -1.0, 0.0),
        Vec3::new(-2.0, -1.0, 0.0),
    ])
}

/// A texture whose texel `(x, y)` encodes its position.
fn coded(width: u16, height: u16) -> Texture {
    Texture::from_fn(width, height, |x, y| {
        Some(Rgb::new(
            u8::try_from(x).expect("small"),
            u8::try_from(y).expect("small"),
            200,
        ))
    })
}

#[test]
fn a_building_hides_a_billboard_per_pixel() {
    let camera = Camera::new(Vec3::new(1.5, 0.8, 7.0), Vec3::ZERO);
    let view = view(&camera);
    let environment = Environment::DEFAULT;
    let texture = coded(8, 4);
    // A box crossing the sign's plane, so each hides the other somewhere.
    let building = Mesh::cuboid(
        Vec3::new(-0.6, -1.5, -0.8),
        Vec3::new(0.6, 1.5, 0.8),
        Rgb::new(180, 140, 100),
    );
    let instance = Instance::new(Transform::at(Vec3::new(0.4, 0.0, 0.0)).yawed(0.5).affine());
    let render = |billboard: bool, mesh: bool, mesh_first: bool| {
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        raster.begin(&mut frame, &view, &environment);
        let draw_mesh = |raster: &mut Rasterizer, frame: &mut FrameBuffer| {
            if mesh {
                raster.draw(frame, &view, &environment, &building, &instance);
            }
        };
        if mesh_first {
            draw_mesh(&mut raster, &mut frame);
        }
        if billboard {
            raster.draw_textured(
                &mut frame,
                &view,
                &environment,
                &sign(),
                &texture,
                &TextureMaterial::DEFAULT,
                7,
            );
        }
        if !mesh_first {
            draw_mesh(&mut raster, &mut frame);
        }
        frame
    };
    let alone = render(true, false, false);
    let solid = render(false, true, false);
    let (mut sign_wins, mut building_wins) = (0, 0);
    for mesh_first in [true, false] {
        let both = render(true, true, mesh_first);
        let pixels = both.pixels();
        for y in 0..pixels.height {
            for x in 0..pixels.width {
                let expected = match (alone.depth(x, y), solid.depth(x, y)) {
                    (Some(sign_depth), Some(solid_depth)) => {
                        if sign_depth < solid_depth {
                            sign_wins += 1;
                            (alone.pixel(x, y), 7)
                        } else {
                            building_wins += 1;
                            (solid.pixel(x, y), 0)
                        }
                    }
                    (Some(_), None) => (alone.pixel(x, y), 7),
                    (None, _) => (solid.pixel(x, y), 0),
                };
                assert_eq!(
                    (both.pixel(x, y), both.tag(x, y).expect("inside")),
                    expected,
                    "pixel ({x}, {y})"
                );
            }
        }
    }
    assert!(
        sign_wins > 10 && building_wins > 10,
        "{sign_wins} {building_wins}"
    );
}

/// The texel row a pixel centre sees on a floor from `z = near` (texture bottom) to `z = far`
/// (texture top), computed by casting the pixel's ray onto the floor.
fn floor_row(view: &View, x: u16, y: u16, (near, far): (f64, f64), rows: u16) -> Option<f64> {
    let lens = view.lens();
    let across = (f64::from(x) + 0.5 - lens.cx) / lens.fx;
    let down = (f64::from(y) + 0.5 - lens.cy) / lens.fy;
    let direction = lens
        .basis
        .forward
        .add_scaled(lens.basis.right, across)
        .add_scaled(lens.basis.up, -down);
    let eye = lens.camera.eye;
    if direction.y >= 0.0 {
        return None;
    }
    let t = -eye.y / direction.y;
    let z = direction.z.mul_add(t, eye.z);
    Some((z - far) / (near - far) * f64::from(rows))
}

#[test]
fn texture_coordinates_are_interpolated_with_perspective() {
    let camera = Camera::new(Vec3::new(0.0, 1.0, 2.0), Vec3::new(0.0, 0.0, -10.0));
    let view = view(&camera);
    let environment = Environment::DEFAULT;
    let rows = 120;
    let texture = coded(1, rows);
    let (near, far) = (0.0, -60.0);
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    raster.begin(&mut frame, &view, &environment);
    raster.draw_textured(
        &mut frame,
        &view,
        &environment,
        &TexturedQuad::ground(-50.0, 50.0, far, near, 0.0),
        &texture,
        &TextureMaterial::DEFAULT,
        1,
    );
    let mut checked = 0;
    let pixels = frame.pixels();
    for y in 0..pixels.height {
        for x in 0..pixels.width {
            let Some(row) = floor_row(&view, x, y, (near, far), rows) else {
                assert_eq!(frame.tag(x, y), Some(0), "sky at ({x}, {y})");
                continue;
            };
            if !(0.0..f64::from(rows)).contains(&row) {
                continue;
            }
            // Exactly the texel the pixel's ray meets (screen-linear interpolation would be
            // rows off toward the horizon), unless the ray lands on a texel's edge.
            if (row - row.round()).abs() > 1.0e-6 {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let expected = row.floor() as u8;
                assert_eq!(
                    frame.pixel(x, y).expect("inside").g,
                    expected,
                    "pixel ({x}, {y}) at row {row}"
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 800, "{checked}");
}

#[test]
fn transparent_texels_show_what_lies_behind() {
    let camera = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let view = view(&camera);
    let environment = Environment::DEFAULT;
    let checker = Texture::from_fn(4, 2, |x, y| {
        ((x + y) % 2 == 0).then_some(Rgb::new(250, 250, 40))
    });
    let wall = Mesh::quad(
        [
            Vec3::new(-6.0, -4.0, -3.0),
            Vec3::new(6.0, -4.0, -3.0),
            Vec3::new(6.0, 4.0, -3.0),
            Vec3::new(-6.0, 4.0, -3.0),
        ],
        Rgb::new(40, 60, 200),
    )
    .with_material(Material::DEFAULT.shading(Shading::Unlit));
    let opaque = Texture::from_fn(4, 2, |_, _| Some(Rgb::new(250, 250, 40)));
    let (yellow, blue) = (Rgb::new(250, 250, 40), Rgb::new(40, 60, 200));
    let render = |texture: Option<&Texture>, with_wall: bool, sign_first: bool| {
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        raster.begin(&mut frame, &view, &environment);
        let draw_sign = |raster: &mut Rasterizer, frame: &mut FrameBuffer| {
            if let Some(texture) = texture {
                let material = TextureMaterial::DEFAULT;
                raster.draw_textured(frame, &view, &environment, &sign(), texture, &material, 3);
            }
        };
        if sign_first {
            draw_sign(&mut raster, &mut frame);
        }
        if with_wall {
            raster.draw(&mut frame, &view, &environment, &wall, &Instance::IDENTITY);
        }
        if !sign_first {
            draw_sign(&mut raster, &mut frame);
        }
        frame
    };
    // The sign's footprint, drawn opaque and alone; the wall alone covers all of it.
    let footprint = render(Some(&opaque), false, true);
    let wall_alone = render(None, true, true);
    for sign_first in [true, false] {
        let frame = render(Some(&checker), true, sign_first);
        let (mut shown, mut through) = (0, 0);
        let pixels = frame.pixels();
        for y in 0..pixels.height {
            for x in 0..pixels.width {
                let at = format!("pixel ({x}, {y}), sign first: {sign_first}");
                if frame.tag(x, y) == Some(3) {
                    assert_eq!(footprint.tag(x, y), Some(3), "{at}");
                    assert_eq!(frame.pixel(x, y), Some(yellow), "{at}");
                    shown += 1;
                } else if footprint.tag(x, y) == Some(3) {
                    // A transparent texel: neither its colour nor its depth hides the wall.
                    assert_eq!(frame.pixel(x, y), Some(blue), "{at}");
                    assert_eq!(frame.depth(x, y), wall_alone.depth(x, y), "{at}");
                    through += 1;
                } else {
                    assert_eq!(frame.pixel(x, y), wall_alone.pixel(x, y), "{at}");
                }
            }
        }
        // About half the sign's pixels are see-through.
        assert!(
            shown > 50 && through > 50 && shown + through > 200,
            "{shown} {through}"
        );
    }
}

#[test]
fn decals_lie_on_the_ground_whatever_the_order() {
    let camera = Camera::new(Vec3::new(0.0, 2.0, 6.0), Vec3::new(0.0, 0.0, -6.0));
    let view = view(&camera);
    let environment = Environment::DEFAULT;
    let ground = Mesh::quad(
        [
            Vec3::new(-20.0, 0.0, 10.0),
            Vec3::new(20.0, 0.0, 10.0),
            Vec3::new(20.0, 0.0, -40.0),
            Vec3::new(-20.0, 0.0, -40.0),
        ],
        Rgb::new(60, 60, 66),
    );
    // A dashed centre line: white dashes half of every tile.
    let dashes = Texture::from_fn(1, 4, |_, y| (y < 2).then_some(Rgb::WHITE));
    let line = TexturedQuad::ground(-0.5, 0.5, -40.0, 10.0, 0.0).tiled(1.0, 25.0);
    let block = Mesh::cuboid(
        Vec3::new(-1.0, 0.0, -1.0),
        Vec3::new(1.0, 1.5, 1.0),
        Rgb::new(200, 80, 60),
    );
    let render = |decal_first: bool, with_block: bool| {
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        raster.begin(&mut frame, &view, &environment);
        let decal = |raster: &mut Rasterizer, frame: &mut FrameBuffer| {
            raster.draw_textured(
                frame,
                &view,
                &environment,
                &line,
                &dashes,
                &TextureMaterial::DECAL,
                1,
            );
        };
        if decal_first {
            decal(&mut raster, &mut frame);
        }
        raster.draw(
            &mut frame,
            &view,
            &environment,
            &ground,
            &Instance::IDENTITY,
        );
        if with_block {
            raster.draw(&mut frame, &view, &environment, &block, &at(0.0, 0.0, -8.0));
        }
        if !decal_first {
            decal(&mut raster, &mut frame);
        }
        frame
    };
    let first = render(true, true);
    let last = render(false, true);
    assert_eq!(first.digest(), last.digest());
    assert_eq!(first.tags, last.tags);
    let painted = first.tags.iter().filter(|tag| **tag == 1).count();
    assert!(painted > 10, "{painted}");
    // The block stands on the line and hides it: the dashes show only where they would
    // without it.
    let open = render(false, false);
    let mut hidden = 0;
    for (with, without) in first.tags.iter().zip(&open.tags) {
        assert!(*with != 1 || *without == 1);
        hidden += usize::from(*with == 0 && *without == 1);
    }
    assert!(hidden > 0);
}

/// Rows of text; a press selects the row under it, the wheel counts notches and keys count
/// strokes.
struct Rows<'s> {
    selected: &'s Cell<Option<u16>>,
    wheel: &'s Cell<u32>,
}

impl Component for Rows<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("rows"),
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
                &Line::from_spans(vec![Span::styled(format!("row {y}"), style)]),
            );
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let Event::Mouse(mouse) = event else {
            return EventOutcome::Ignored;
        };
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

    fn revision(&self) -> ComponentRevision {
        let mut hasher = std::hash::DefaultHasher::new();
        self.selected.get().hash(&mut hasher);
        ComponentRevision::new(0, hasher.finish())
    }
}

#[derive(Default)]
struct State {
    selected: Cell<Option<u16>>,
    wheel: Cell<u32>,
}

impl State {
    fn world(&self, placement: Placement) -> World<'_> {
        World::new("raster").with(Surface::component(
            SurfaceId(4),
            placement,
            Size::new(16, 6),
            Rows {
                selected: &self.selected,
                wheel: &self.wheel,
            },
        ))
    }
}

/// Everything a frame of a world drawn into the depth buffer keeps.
struct Scene {
    frame: FrameBuffer,
    raster: Rasterizer,
    surfaces: SurfaceRaster,
    terminal: Terminal<Vec<u8>>,
}

impl Scene {
    fn new(surfaces: SurfaceRaster) -> Self {
        let mut terminal = Terminal::new(Vec::new(), VIEWPORT);
        terminal.set_picture_cache(Some(PictureCacheConfig {
            verify: false,
            ..PictureCacheConfig::DEFAULT
        }));
        Self {
            frame: FrameBuffer::new(),
            raster: Rasterizer::new(),
            surfaces,
            terminal,
        }
    }

    /// Draw `world` and `meshes` seen by `camera` through the terminal; returns its cells.
    fn draw(&mut self, world: &World<'_>, camera: &Camera, meshes: &[(&Mesh, Instance)]) -> Buffer {
        let layout = world.layout(camera, VIEWPORT);
        let view = view(camera);
        let environment = Environment::DEFAULT;
        let Self {
            frame,
            raster,
            surfaces,
            terminal,
        } = self;
        terminal.writer_mut().clear();
        terminal
            .draw(|cx| {
                raster.begin(frame, &view, &environment);
                for (mesh, instance) in meshes {
                    raster.draw(frame, &view, &environment, mesh, instance);
                }
                surfaces.draw(cx, raster, frame, &view, &environment, world, &layout);
                raster.finish(frame, &environment);
                surfaces.paint(cx, frame, &layout, &PaintOptions::default());
            })
            .expect("drawn");
        terminal.retained_buffer().expect("a frame").clone()
    }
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
fn input_reaches_only_the_surface_the_depth_buffer_shows() {
    let state = State::default();
    let world = state.world(Placement::turned(Vec3::ZERO, 0.5, 0.25, 0.0, 0.25));
    let camera = Camera::new(Vec3::new(0.0, 0.4, 5.0), Vec3::ZERO);
    let post = Mesh::cuboid(
        Vec3::new(-0.3, -3.0, -0.3),
        Vec3::new(0.3, 3.0, 0.3),
        Rgb::new(120, 120, 120),
    );
    let mut scene = Scene::new(SurfaceRaster::new());
    let _ = scene.draw(&world, &camera, &[(&post, at(0.2, 0.0, 1.2))]);
    let layout = world.layout(&camera, VIEWPORT);
    let placed = layout.surface(SurfaceId(4)).expect("drawn");
    let tag = scene.surfaces.tag(SurfaceId(4)).expect("drawn");
    assert_eq!(
        placed.view.projection().class(),
        bmux_tui::projection::ProjectionClass::Projective
    );
    let (mut routed_cells, mut hidden_cells) = (0, 0);
    for y in 0..VIEWPORT.height {
        for x in 0..VIEWPORT.width {
            let point = Point::new(x, y);
            state.selected.set(None);
            let mut input = WorldInput::default();
            let surfaces = &scene.surfaces;
            let shown = surfaces.surface_at(&layout, &scene.frame, point);
            let routed = surfaces.route(&mut input, &press(point), &world, &layout, &scene.frame);
            let _ = surfaces.route(&mut input, &release(point), &world, &layout, &scene.frame);
            let tags = [scene.frame.tag(x, y * 2), scene.frame.tag(x, y * 2 + 1)];
            if let Some((_, local)) = shown {
                // A pixel of the cell shows the surface, and the cell is localized exactly as
                // the world's own routing localizes it.
                assert!(tags.contains(&Some(tag)), "{point:?}");
                assert_eq!(placed.to_local(point), Some(local), "{point:?}");
                assert_eq!(routed.surface, Some(SurfaceId(4)), "{point:?}");
                assert_eq!(routed.local, Some(local), "{point:?}");
                assert_eq!(state.selected.get(), Some(local.y), "{point:?}");
                routed_cells += 1;
            } else {
                assert!(
                    !tags.contains(&Some(tag)) || placed.to_local(point).is_none(),
                    "{point:?}"
                );
                assert_eq!(routed.surface, None, "{point:?}");
                assert_eq!(state.selected.get(), None, "{point:?}");
                // The world alone would have routed it: the post hides it.
                hidden_cells += usize::from(
                    layout.surface_at(point).is_some()
                        && (0..2).all(|half| scene.frame.tag(x, y * 2 + half) == Some(0)),
                );
            }
        }
    }
    assert!(routed_cells > 40, "{routed_cells}");
    assert!(hidden_cells > 4, "{hidden_cells}");
}

#[test]
fn the_wheel_and_a_capture_follow_the_world_rules() {
    let state = State::default();
    let world = state.world(Placement::facing_viewer(Vec3::ZERO, 0.2));
    let camera = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let mut scene = Scene::new(SurfaceRaster::new());
    let _ = scene.draw(&world, &camera, &[]);
    let layout = world.layout(&camera, VIEWPORT);
    let visible = layout.surface(SurfaceId(4)).expect("drawn").draws[0].visible();
    let centre = Point::new(
        visible.x + visible.width / 2,
        visible.y + visible.height / 2,
    );
    let wheel = Event::Mouse(MouseEvent::new(MouseEventKind::ScrollDown, centre));
    let mut input = WorldInput::default();
    let (frame, surfaces) = (&scene.frame, &scene.surfaces);
    assert!(
        !surfaces
            .route(&mut input, &wheel, &world, &layout, frame)
            .consumed()
    );
    let pressed = surfaces.route(&mut input, &press(centre), &world, &layout, frame);
    assert!(pressed.focus_changed && pressed.consumed());
    assert_eq!(input.captured(), Some(SurfaceId(4)));
    // A captured release off the surface still reaches it.
    let away = release(Point::new(0, 0));
    let released = surfaces.route(&mut input, &away, &world, &layout, frame);
    assert_eq!(released.surface, Some(SurfaceId(4)));
    assert_eq!(input.captured(), None);
    assert!(
        surfaces
            .route(&mut input, &wheel, &world, &layout, frame)
            .consumed()
    );
    assert_eq!(state.wheel.get(), 1);
}

#[test]
fn picking_goes_by_surface_identity_not_painter_order() {
    let state = State::default();
    let placement = Placement::facing_viewer(Vec3::ZERO, 0.2);
    let world = state.world(placement);
    let camera = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let mut scene = Scene::new(SurfaceRaster::new());
    let _ = scene.draw(&world, &camera, &[]);
    let layout = world.layout(&camera, VIEWPORT);
    let tag = scene.surfaces.tag(SurfaceId(4)).expect("drawn");
    assert!(tag >= SurfaceRaster::FIRST_TAG);
    // Another world placing a different surface first, where surface 4 was: the frame's
    // pixels are surface 4's, which that layout does not place, so nothing is picked.
    let other = World::new("raster").with(Surface::component(
        SurfaceId(9),
        placement,
        Size::new(16, 6),
        Rows {
            selected: &state.selected,
            wheel: &state.wheel,
        },
    ));
    let other_layout = other.layout(&camera, VIEWPORT);
    let (mut picked, mut cells) = (0, 0);
    for y in 0..VIEWPORT.height {
        for x in 0..VIEWPORT.width {
            let point = Point::new(x, y);
            let here = scene.surfaces.surface_at(&layout, &scene.frame, point);
            if let Some((placed, _)) = here {
                assert_eq!(placed.id, SurfaceId(4));
                picked += 1;
            }
            cells += usize::from(other_layout.surface_at(point).is_some());
            let elsewhere = scene
                .surfaces
                .surface_at(&other_layout, &scene.frame, point);
            assert!(elsewhere.is_none(), "{point:?}");
        }
    }
    assert!(picked > 40 && cells > 40, "{picked} {cells}");
    // A caller's quad drawn into the same frame with a small tag is never taken for a surface.
    let view = view(&camera);
    let environment = Environment::DEFAULT;
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    raster.begin(&mut frame, &view, &environment);
    raster.draw_textured(
        &mut frame,
        &view,
        &environment,
        &sign(),
        &coded(8, 4),
        &TextureMaterial::DEFAULT,
        1,
    );
    let mut covered = 0;
    for y in 0..VIEWPORT.height {
        for x in 0..VIEWPORT.width {
            let point = Point::new(x, y);
            covered += usize::from(frame.tag(x, y * 2) == Some(1));
            assert!(
                scene.surfaces.surface_at(&layout, &frame, point).is_none(),
                "{point:?}"
            );
        }
    }
    assert!(covered > 10, "{covered}");
}

#[test]
fn textures_are_built_once_per_recording() {
    let state = State::default();
    let world_at = || state.world(Placement::turned(Vec3::ZERO, 0.4, 0.2, 0.0, 0.2));
    let mut scene = Scene::new(SurfaceRaster::new());
    let camera = |k: u32| Camera::new(Vec3::new(f64::from(k) * 0.05, 0.3, 5.0), Vec3::ZERO);
    let (mut built, mut reused) = (0, 0);
    for k in 0..12 {
        let _ = scene.draw(&world_at(), &camera(k), &[]);
        let counts = scene.surfaces.stats();
        assert_eq!(counts.surfaces, 1);
        built += counts.textures_built;
        reused += counts.textures_reused;
    }
    // Recorded, confirmed by the cache (a recording or two of the same content), then reused
    // every frame while the camera moves.
    assert!(built <= 3, "{built}");
    assert!(reused >= 9, "{reused}");
    // A content change is rebuilt once.
    state.selected.set(Some(2));
    let _ = scene.draw(&world_at(), &camera(12), &[]);
    assert_eq!(scene.surfaces.stats().textures_built, 1);
    // Without a picture cache every frame records afresh, and is rasterized afresh.
    scene.terminal.set_picture_cache(None);
    for k in 0..3 {
        let _ = scene.draw(&world_at(), &camera(k), &[]);
        assert_eq!(scene.surfaces.stats().textures_built, 1);
    }
}

#[test]
fn texels_follow_the_cells_of_the_picture() {
    let state = State::default();
    state.selected.set(Some(1));
    let world = state.world(Placement::facing_viewer(Vec3::ZERO, 0.2));
    let layout = world.layout(&Camera::default(), VIEWPORT);
    let placed = &layout.placed()[0];
    let mut buffer = Buffer::empty(VIEWPORT);
    let mut frame = Frame::new(&mut buffer);
    let picture = world
        .record_surface(&mut PaintCx::new(&mut frame), placed)
        .expect("recorded")
        .expect("a surface");
    let texture = Texture::from_picture(&picture, &TextureOptions::DEFAULT);
    assert_eq!(texture.size(), Size::new(16, 12));
    let blue = Color::Blue.approximate_rgb().expect("known");
    let yellow = Color::Yellow.approximate_rgb().expect("known");
    let white = Color::White.approximate_rgb().expect("known");
    // Row 0 reads "row 0" on blue: letters tinted toward white, then plain blue.
    let tinted = super::texture::mix(blue, white, TEXT_INK);
    assert_eq!(texture.texel(0, 0), Some(tinted));
    assert_eq!(texture.texel(0, 1), Some(tinted));
    assert_eq!(texture.texel(3, 0), Some(blue));
    assert_eq!(texture.texel(15, 1), Some(blue));
    // Row 1 is selected: yellow.
    assert_eq!(texture.texel(10, 2), Some(yellow));
    assert_eq!(texture.texel(10, 3), Some(yellow));
    // See-through backgrounds: blue is a colour of its own, so nothing changes here.
    let clear = Texture::from_picture(
        &picture,
        &TextureOptions {
            transparent_background: true,
            ..TextureOptions::DEFAULT
        },
    );
    assert_eq!(clear, texture);
}

#[test]
fn block_glyphs_ink_their_halves() {
    struct Glyphs;
    impl Component for Glyphs {
        fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
            LayoutNode::leaf(
                LayoutId::new("glyphs"),
                constraints.constrain(LogicalSize::terminal(Size::new(5, 1))),
            )
        }
        fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
            let style = Style::new()
                .fg(Color::Rgb(200, 0, 0))
                .bg(Color::Rgb(0, 0, 200));
            cx.write_line(
                LocalRect::new(0, 0, 5, 1),
                &Line::from_spans(vec![Span::styled("▀▄█ ", style)]),
            );
        }
    }
    let mut buffer = Buffer::empty(VIEWPORT);
    let mut frame = Frame::new(&mut buffer);
    let picture = PaintCx::new(&mut frame)
        .record_component_retained(&Glyphs, Size::new(5, 1))
        .expect("recorded");
    let texture = Texture::from_picture(&picture, &TextureOptions::DEFAULT);
    let (red, blue) = (Some(Rgb::new(200, 0, 0)), Some(Rgb::new(0, 0, 200)));
    let column = |x| [texture.texel(x, 0), texture.texel(x, 1)];
    assert_eq!(column(0), [red, blue]);
    assert_eq!(column(1), [blue, red]);
    assert_eq!(column(2), [red, red]);
    assert_eq!(column(3), [blue, blue]);
    // Never written: transparent.
    assert_eq!(column(4), [None, None]);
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

#[test]
fn legible_surfaces_are_drawn_as_text_where_unhidden() {
    let state = State::default();
    let world = state.world(Placement::facing_viewer(Vec3::ZERO, 0.2));
    let mut orbit = OrbitCamera::DEFAULT;
    assert!(orbit.face(&world, SurfaceId(4), VIEWPORT));
    let camera = orbit.camera();
    let text_style = SurfaceStyle::DEFAULT.text(TextMode::LEGIBLE);
    let mut scene = Scene::new(SurfaceRaster::new().with_style(text_style));
    let plain = text(&scene.draw(&world, &camera, &[]));
    assert!(
        plain.contains("row 0") && plain.contains("row 5"),
        "{plain}"
    );
    assert_eq!(scene.surfaces.stats().text_cells, 16 * 6);
    // A post in front of the surface's left half keeps those cells as pixels.
    let post = Mesh::cuboid(
        Vec3::new(-2.0, -2.0, 0.2),
        Vec3::new(-0.2, 2.0, 0.4),
        Rgb::new(120, 120, 120),
    );
    let hidden = text(&scene.draw(&world, &camera, &[(&post, Instance::IDENTITY)]));
    let shown = scene.surfaces.stats().text_cells;
    assert!(shown > 0 && shown < 16 * 6, "{shown}");
    assert!(!hidden.contains("row"), "{hidden}");
    // Off by default, and off for a surface seen at a slant.
    let mut pixels = Scene::new(SurfaceRaster::new());
    let _ = pixels.draw(&world, &camera, &[]);
    assert_eq!(pixels.surfaces.stats().text_cells, 0);
    let slanted = Camera::new(Vec3::new(3.0, 1.0, 4.0), Vec3::ZERO);
    let _ = scene.draw(&world, &slanted, &[]);
    assert_eq!(scene.surfaces.stats().text_cells, 0);
}

#[test]
fn an_odd_viewport_puts_cells_on_their_pixels() {
    // 17 rows: the pixel lens's principal point is the world's, so a surface faced head-on
    // covers whole cells, both pixels of each.
    let state = State::default();
    let world = state.world(Placement::facing_viewer(Vec3::ZERO, 0.2));
    let mut orbit = OrbitCamera::DEFAULT;
    assert!(orbit.face(&world, SurfaceId(4), VIEWPORT));
    let camera = orbit.camera();
    let mut scene = Scene::new(SurfaceRaster::new());
    let _ = scene.draw(&world, &camera, &[]);
    let layout = world.layout(&camera, VIEWPORT);
    let placed = layout.surface(SurfaceId(4)).expect("drawn");
    let tag = scene.surfaces.tag(SurfaceId(4)).expect("drawn");
    for y in 0..VIEWPORT.height {
        for x in 0..VIEWPORT.width {
            let shows = placed.to_local(Point::new(x, y)).is_some();
            for half in 0..2 {
                assert_eq!(
                    scene.frame.tag(x, y * 2 + half) == Some(tag),
                    shows,
                    "cell ({x}, {y}) half {half}"
                );
            }
        }
    }
}
