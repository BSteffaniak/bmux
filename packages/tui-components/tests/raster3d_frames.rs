//! Frame snapshots of solid 3D scenes drawn by `raster3d` and painted as half blocks: a street
//! of boxes, interpenetrating meshes, a ground crossing the near plane, the quantized palette,
//! a HUD painted over the scene, world surfaces drawn into the depth buffer (a sign behind a
//! post, a see-through sign over the road and a crossing painted on it), and a surface seen
//! cell for cell drawn as text where nothing hides it. Each scene also replays from its picture
//! and through the picture cache exactly as it paints.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod frame_snapshot_support;

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::component::ComponentRevision;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::raster3d::{
    Environment, Fog, FrameBuffer, Instance, Material, Mesh, PaintOptions, Palette, Rasterizer,
    Shading, SurfaceRaster, SurfaceStyle, TextMode, Texture, TextureMaterial, TexturedQuad,
    Transform, View,
};
use bmux_tui_components::world::{
    Camera, OrbitCamera, Placement, Surface, SurfaceFrame, SurfaceId, Vec3, World,
};

const WIDTH: u16 = 48;
const HEIGHT: u16 = 16;

/// A scene: meshes with their instances, seen by a camera in an environment.
struct Scene {
    meshes: Vec<(Mesh, Instance)>,
    camera: Camera,
    environment: Environment,
}

impl Scene {
    fn render(&self) -> FrameBuffer {
        let view = View::new(&self.camera, Size::new(WIDTH, HEIGHT), 2.0).expect("a view");
        let mut frame = FrameBuffer::new();
        let mut raster = Rasterizer::new();
        raster.begin(&mut frame, &view, &self.environment);
        for (mesh, instance) in &self.meshes {
            raster.draw(&mut frame, &view, &self.environment, mesh, instance);
        }
        raster.finish(&mut frame, &self.environment);
        frame
    }
}

fn at(x: f64, y: f64, z: f64) -> Instance {
    Instance::new(Transform::at(Vec3::new(x, y, z)).affine())
}

/// A road with buildings of several heights on both sides and two cars, in fog.
fn street() -> Scene {
    let mut meshes = vec![(
        Mesh::quad(
            [
                Vec3::new(-3.0, 0.0, 20.0),
                Vec3::new(3.0, 0.0, 20.0),
                Vec3::new(3.0, 0.0, -90.0),
                Vec3::new(-3.0, 0.0, -90.0),
            ],
            Rgb::new(64, 66, 74),
        ),
        Instance::IDENTITY,
    )];
    let palette = [
        Rgb::new(176, 150, 120),
        Rgb::new(120, 140, 170),
        Rgb::new(190, 120, 100),
        Rgb::new(140, 160, 120),
    ];
    for index in 0..9_i32 {
        let z = f64::from(index).mul_add(-10.0, 10.0);
        for (side, offset) in [(-1.0, 0), (1.0, 2)] {
            let height = f64::from((index * 7 + offset * 3) % 5).mul_add(2.5, 4.0);
            let color = palette[usize::try_from((index + offset) % 4).expect("small")];
            let roof = Rgb::new(color.r / 2, color.g / 2, color.b / 2);
            meshes.push((
                Mesh::extruded(
                    &[[-2.0, -3.5], [2.0, -3.5], [2.0, 3.5], [-2.0, 3.5]],
                    0.0,
                    height,
                    color,
                    roof,
                ),
                at(side * 6.0, 0.0, z),
            ));
        }
    }
    let mut car = Mesh::new();
    car.push_cuboid(
        Vec3::new(-0.8, 0.3, -1.8),
        Vec3::new(0.8, 0.9, 1.8),
        [Rgb::new(200, 50, 50); 6],
    );
    car.push_cuboid(
        Vec3::new(-0.7, 0.9, -0.8),
        Vec3::new(0.7, 1.4, 0.9),
        [Rgb::new(60, 70, 90); 6],
    );
    meshes.push((car.clone(), at(-1.3, 0.0, -6.0)));
    meshes.push((
        car,
        Instance::new(
            Transform::at(Vec3::new(1.4, 0.0, -22.0))
                .yawed(0.2)
                .affine(),
        )
        .tinted(Rgb::new(90, 160, 255)),
    ));
    Scene {
        meshes,
        camera: Camera::new(Vec3::new(0.0, 2.2, 6.0), Vec3::new(0.0, 1.2, -20.0)),
        environment: Environment {
            fog: Fog::Linear {
                start: 20.0,
                end: 90.0,
            },
            ..Environment::DEFAULT
        },
    }
}

/// Paint `buffer` (and then `overlay`) into a frame and check its snapshot, its picture replay
/// and its cached frames.
fn check(
    name: &str,
    buffer: &FrameBuffer,
    options: PaintOptions,
    overlay: fn(&mut PaintCx<'_, '_>),
) {
    let paint = |cx: &mut PaintCx<'_, '_>| {
        buffer.paint(cx, 0, 0, &options);
        overlay(cx);
    };
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    let mut cells = Buffer::empty(area);
    let mut frame = Frame::new(&mut cells);
    paint(&mut PaintCx::new(&mut frame));
    frame_snapshot_support::check(name, &frame);
    frame_snapshot_support::check_replay(name, WIDTH, HEIGHT, paint);
}

const fn no_overlay(_: &mut PaintCx<'_, '_>) {}

#[test]
fn a_box_street() {
    check(
        "raster3d_street",
        &street().render(),
        PaintOptions::default(),
        no_overlay,
    );
}

#[test]
fn interpenetrating_meshes() {
    let post = Mesh::cylinder(
        Vec3::new(0.0, -1.5, 0.0),
        0.6,
        3.0,
        16,
        Rgb::new(90, 200, 140),
    )
    .with_material(Material::DEFAULT.shading(Shading::Gouraud));
    let scene = Scene {
        meshes: vec![
            (
                Mesh::cuboid(
                    Vec3::new(-1.2, -1.0, -1.2),
                    Vec3::new(1.2, 1.0, 1.2),
                    Rgb::new(220, 90, 60),
                ),
                Instance::new(Transform::IDENTITY.rotated(0.6, 0.0, 0.0).affine()),
            ),
            (
                post,
                Instance::new(Transform::IDENTITY.rotated(0.0, 0.0, 0.9).affine()),
            ),
        ],
        camera: Camera::new(Vec3::new(3.5, 2.5, 5.5), Vec3::ZERO),
        environment: Environment::DEFAULT,
    };
    check(
        "raster3d_interpenetrating",
        &scene.render(),
        PaintOptions::default(),
        no_overlay,
    );
}

#[test]
fn a_ground_crossing_the_near_plane() {
    let mut ground = Mesh::new();
    // A checkerboard of tiles running from behind the camera to far ahead.
    for row in -4..30_i32 {
        for column in -4..4_i32 {
            let (x, z) = (f64::from(column) * 2.0, f64::from(row) * -2.0);
            let color = if (row + column) % 2 == 0 {
                Rgb::new(200, 200, 190)
            } else {
                Rgb::new(70, 90, 80)
            };
            ground.push_quad(
                [
                    Vec3::new(x, 0.0, z),
                    Vec3::new(x + 2.0, 0.0, z),
                    Vec3::new(x + 2.0, 0.0, z - 2.0),
                    Vec3::new(x, 0.0, z - 2.0),
                ],
                color,
            );
        }
    }
    let scene = Scene {
        meshes: vec![
            (ground, Instance::IDENTITY),
            (
                Mesh::cuboid(
                    Vec3::new(-1.0, 0.0, -1.0),
                    Vec3::new(1.0, 2.0, 1.0),
                    Rgb::new(90, 120, 220),
                ),
                at(1.5, 0.0, -10.0),
            ),
        ],
        camera: Camera::new(Vec3::new(0.0, 0.8, 0.0), Vec3::new(0.0, 0.2, -10.0)).clip(0.3, 60.0),
        environment: Environment {
            fog: Fog::Exponential { density: 0.04 },
            ..Environment::DEFAULT
        },
    };
    check(
        "raster3d_near_plane",
        &scene.render(),
        PaintOptions::default(),
        no_overlay,
    );
}

#[test]
fn the_quantized_palette() {
    check(
        "raster3d_street_xterm256",
        &street().render(),
        PaintOptions {
            palette: Palette::Xterm256 { dither: true },
            ..PaintOptions::default()
        },
        no_overlay,
    );
}

#[test]
fn a_hud_over_the_scene() {
    fn hud(cx: &mut PaintCx<'_, '_>) {
        let style = Style::new()
            .fg(Color::Rgb(255, 255, 255))
            .bg(Color::Rgb(20, 20, 28));
        cx.write_line(
            LocalRect::new(1, 0, 14, 1),
            &Line::from_spans(vec![Span::styled(" 88 km/h  P1 ", style)]),
        );
        cx.write_line(
            LocalRect::new(i32::from(WIDTH) - 9, i64::from(HEIGHT) - 1, 9, 1),
            &Line::from_spans(vec![Span::styled(" 01:23.4", style)]),
        );
    }
    check(
        "raster3d_street_hud",
        &street().render(),
        PaintOptions::default(),
        hud,
    );
}

/// Paint `paint` into a frame and check its snapshot, its picture replay and its cached frames.
fn check_painted(name: &str, paint: impl Fn(&mut PaintCx<'_, '_>)) {
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    let mut cells = Buffer::empty(area);
    let mut frame = Frame::new(&mut cells);
    paint(&mut PaintCx::new(&mut frame));
    frame_snapshot_support::check(name, &frame);
    frame_snapshot_support::check_replay(name, WIDTH, HEIGHT, paint);
}

/// A surface painting `lines` in `style`, one per row, with a declared revision.
fn sign<'a>(
    id: u64,
    placement: Placement,
    size: Size,
    lines: &'a [&'a str],
    style: Style,
) -> Surface<'a> {
    Surface::paint(
        SurfaceId(id),
        placement,
        size,
        move |cx: &mut PaintCx<'_, '_>, frame: &SurfaceFrame<'_>| {
            for (row, line) in lines.iter().enumerate() {
                let row = i64::try_from(row).expect("few");
                if style.bg.is_some() {
                    cx.replace_blanks(0, row, frame.size.width, style);
                }
                cx.write_line(
                    LocalRect::new(0, row, frame.size.width, 1),
                    &Line::from_spans(vec![Span::styled(*line, style)]),
                );
            }
        },
    )
    .revision(ComponentRevision::new(id, id))
}

/// Draw `meshes` and `world`'s surfaces seen by `camera` into the depth buffer, plus `decals`,
/// and paint the result over the whole frame.
fn paint_world(
    cx: &mut PaintCx<'_, '_>,
    world: &World<'_>,
    surfaces: &mut SurfaceRaster,
    camera: &Camera,
    environment: &Environment,
    meshes: &[(Mesh, Instance)],
    decals: &[(TexturedQuad, Texture)],
) {
    let viewport = Rect::new(0, 0, WIDTH, HEIGHT);
    let layout = world.layout(camera, viewport);
    let view = View::new(camera, viewport.size(), world.aspect()).expect("a view");
    let mut frame = FrameBuffer::new();
    let mut raster = Rasterizer::new();
    raster.begin(&mut frame, &view, environment);
    for (mesh, instance) in meshes {
        raster.draw(&mut frame, &view, environment, mesh, instance);
    }
    for (quad, texture) in decals {
        raster.draw_textured(
            &mut frame,
            &view,
            environment,
            quad,
            texture,
            &TextureMaterial::DECAL,
            0,
        );
    }
    surfaces.draw(
        cx,
        &mut raster,
        &mut frame,
        &view,
        environment,
        world,
        &layout,
    );
    raster.finish(&mut frame, environment);
    surfaces.paint(cx, &frame, &layout, &PaintOptions::default());
}

#[test]
fn billboards_in_the_street() {
    const SHOP: [&str; 3] = [" NOODLES 24H ", " hot  cheap  ", " >>> open <<<"];
    const GANTRY: [&str; 2] = ["  CENTRE  2 km  ", "  ^  ^  ^  ^    "];
    let paint = |cx: &mut PaintCx<'_, '_>| {
        let scene = street();
        let mut meshes = scene.meshes;
        // A lamp post standing in front of the shop sign.
        meshes.push((
            Mesh::cylinder(Vec3::ZERO, 0.15, 6.0, 8, Rgb::new(40, 40, 46)),
            at(-2.7, 0.0, -6.0),
        ));
        let world = World::new("street")
            .with(sign(
                1,
                // Hanging from the left building, facing down the street.
                Placement::facing_viewer(Vec3::new(-3.0, 3.6, -8.0), 0.16),
                Size::new(13, 3),
                &SHOP,
                Style::new()
                    .fg(Color::Rgb(255, 230, 120))
                    .bg(Color::Rgb(150, 20, 40)),
            ))
            .with(sign(
                2,
                Placement::facing_viewer(Vec3::new(0.0, 6.0, -30.0), 0.35),
                Size::new(16, 2),
                &GANTRY,
                Style::new().fg(Color::Rgb(120, 255, 140)),
            ));
        let mut surfaces = SurfaceRaster::new();
        surfaces.set_style(
            SurfaceId(2),
            Some(SurfaceStyle::DEFAULT.transparent_background(true)),
        );
        // A zebra crossing: white bars across the road.
        let zebra = Texture::from_fn(12, 1, |x, _| {
            (x % 2 == 0).then_some(Rgb::new(235, 235, 230))
        });
        let decals = [(TexturedQuad::ground(-3.0, 3.0, -2.0, 1.0, 0.0), zebra)];
        paint_world(
            cx,
            &world,
            &mut surfaces,
            &scene.camera,
            &scene.environment,
            &meshes,
            &decals,
        );
    };
    check_painted("raster3d_billboards", paint);
}

#[test]
fn a_legible_billboard_as_text() {
    const BOARD: [&str; 4] = ["LAP  2/3   ", "BEST 1:02.4", "LAST 1:04.9", "POS  3rd   "];
    let paint = |cx: &mut PaintCx<'_, '_>| {
        let world = World::new("board").with(sign(
            1,
            Placement::facing_viewer(Vec3::new(0.0, 1.5, 0.0), 0.2),
            Size::new(11, 4),
            &BOARD,
            Style::new()
                .fg(Color::Rgb(250, 250, 250))
                .bg(Color::Rgb(30, 40, 90)),
        ));
        let mut orbit = OrbitCamera::DEFAULT;
        assert!(orbit.face(&world, SurfaceId(1), Rect::new(0, 0, WIDTH, HEIGHT)));
        let camera = orbit.camera();
        let meshes = vec![
            (
                Mesh::quad(
                    [
                        Vec3::new(-20.0, 0.0, 20.0),
                        Vec3::new(20.0, 0.0, 20.0),
                        Vec3::new(20.0, 0.0, -40.0),
                        Vec3::new(-20.0, 0.0, -40.0),
                    ],
                    Rgb::new(90, 110, 90),
                ),
                Instance::IDENTITY,
            ),
            // A crate in front of the board's lower right.
            (
                Mesh::cuboid(
                    Vec3::new(-0.5, 0.0, -0.5),
                    Vec3::new(0.5, 1.0, 0.5),
                    Rgb::new(170, 120, 60),
                ),
                Instance::new(Transform::at(Vec3::new(0.9, 0.0, 1.0)).yawed(0.4).affine()),
            ),
        ];
        let mut surfaces =
            SurfaceRaster::new().with_style(SurfaceStyle::DEFAULT.text(TextMode::LEGIBLE));
        paint_world(
            cx,
            &world,
            &mut surfaces,
            &camera,
            &Environment::DEFAULT,
            &meshes,
            &[],
        );
        assert!(surfaces.stats().text_cells > 0);
    };
    check_painted("raster3d_billboard_text", paint);
}
