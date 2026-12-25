//! The parts of `raster3d` and `bmux_tui` a game outside this repository builds on: one that
//! draws its scenes itself with a [`Rasterizer`], shades the buffer per pixel and shows it as
//! an image and as half blocks at once. A rename, a removal or a changed signature here breaks
//! that game's build, so change this file only together with a way for it to move.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::io;
use std::sync::Arc;

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::damage::Damage;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::hit::HitRegion;
use bmux_tui::image::{
    ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
    ImagePlacement,
};
use bmux_tui::native_picture::PictureCapabilities;
use bmux_tui::paint::{LocalRect, PaintCx, SizedCell};
use bmux_tui::presentation::{PreparedPresentation, PresentationState};
use bmux_tui::style::{Color, Style};
use bmux_tui::terminal::{DrawStats, Terminal};
use bmux_tui_components::raster3d::{
    Affine, ColorHold, DirectionalLight, Environment, Fog, FrameBuffer, Instance, Material, Mesh,
    PointLight, PreparedMesh, Rasterizer, Transform, View,
};
use bmux_tui_components::world::{Camera, Lens, Vec3};

const AREA: Rect = Rect::new(0, 0, 40, 12);
const PIXELS: PictureCapabilities = PictureCapabilities::CELLS_ONLY.with_pixel_fallback(true);

const fn environment() -> Environment {
    Environment {
        sky: Rgb::new(20, 30, 60),
        light: DirectionalLight {
            direction: Vec3::new(-0.4, -1.0, -0.3),
            color: Rgb::WHITE,
        },
        ambient: 0.5,
        fog: Fog::Linear {
            start: 20.0,
            end: 60.0,
        },
    }
}

/// A ground of two triangles pushed one by one, with a turned box and a post appended.
fn scene_mesh() -> Mesh {
    let mut mesh = Mesh::new().with_material(Material::DEFAULT);
    let corners = [(-9.0, 9.0), (9.0, 9.0), (9.0, -30.0), (-9.0, -30.0)]
        .map(|(x, z)| mesh.push_vertex(Vec3::new(x, 0.0, z), Rgb::new(60, 90, 60)));
    let [a, b, c, d] = corners;
    assert!(mesh.push_triangle([a, b, c], None));
    assert!(mesh.push_triangle([a, c, d], Some(Rgb::new(70, 80, 70))));
    let cube = Mesh::cuboid(
        Vec3::new(-1.0, 0.0, -1.0),
        Vec3::new(1.0, 2.0, 1.0),
        Rgb::new(200, 60, 40),
    );
    let placed = Transform::at(Vec3::new(0.5, 0.0, -4.0))
        .yawed(0.5)
        .scaled(Vec3::new(1.0, 1.5, 1.0));
    mesh.append(&cube, &placed.affine());
    let post = Mesh::cylinder(Vec3::ZERO, 0.2, 3.0, 6, Rgb::new(40, 40, 220));
    mesh.append(&post, &Transform::IDENTITY.affine());
    assert!(mesh.vertices().len() > 12 && mesh.triangles().len() > 10);
    let (low, high) = mesh.bounds().expect("vertices");
    assert!(low.y.abs() < 1e-9 && high.y > 2.9);
    mesh
}

/// What the game keeps between frames.
struct Pass {
    raster: Rasterizer,
    frame: FrameBuffer,
    hold: ColorHold,
    ground: PreparedMesh,
    key: ImageKey,
}

impl Pass {
    fn new() -> Self {
        Self {
            raster: Rasterizer::default(),
            frame: FrameBuffer::for_cells(Size::new(1, 1)),
            hold: ColorHold::new(4),
            ground: PreparedMesh::new(Arc::new(scene_mesh()), Affine::IDENTITY),
            key: ImageKey::new("game"),
        }
    }

    /// Draw into the buffer: a prepared mesh, a moving one and the lights.
    fn render(&mut self, view: &View, environment: &Environment) {
        let Self { raster, frame, .. } = self;
        raster.begin(frame, view, environment);
        raster.draw_prepared(frame, view, environment, &self.ground, None);
        let car = Mesh::cuboid(Vec3::ZERO, Vec3::new(1.0, 1.0, 2.0), Rgb::new(230, 200, 40));
        let instance = Instance::new(Transform::at(Vec3::new(-3.0, 0.0, -3.0)).affine());
        raster.draw(frame, view, environment, &car, &instance);
        let lamps = [
            PointLight::new(Vec3::new(0.0, 4.0, -3.0), Rgb::new(255, 220, 150), 9.0)
                .spot(Vec3::new(0.0, -1.0, 0.0), 0.85, 1.4)
                .intensity(0.7)
                .bands(16),
        ];
        raster.light(frame, view, environment, &lamps);
        raster.finish(frame, environment);
    }

    /// The buffer as an image shaded per pixel over the half blocks of the same scene.
    fn paint(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        let scale = if cx.picture_capabilities().draws_pictures() {
            2
        } else {
            1
        };
        let camera = Camera::new(Vec3::new(0.0, 2.5, 6.0), Vec3::new(0.0, 1.0, -4.0))
            .up(Vec3::Y)
            .fov(60_f64.to_radians())
            .clip(0.1, 100.0);
        let view = View::with_density(&camera, area.size(), 2.0, [scale, 2 * scale]);
        let view = view.expect("a view");
        let environment = environment();
        self.render(&view, &environment);
        assert_eq!(self.frame.pixels(), view.pixels());

        let lens: &Lens = view.lens();
        let ray = |x: u16, y: u16| {
            Vec3::Z
                .add_scaled(lens.basis.right, (f64::from(x) + 0.5 - lens.cx) / lens.fx)
                .add_scaled(lens.basis.up, (lens.cy - f64::from(y) - 0.5) / lens.fy)
        };
        let frame = &self.frame;
        if scale > 1 {
            cx.declare_images();
            let payload = frame.image_payload_shaded(|x, y, scene| match scene {
                Some(color) if frame.depth(x, y).is_some_and(|depth| depth < 50.0) => color,
                None if ray(x, y).y > 0.0 => Rgb::new(10, 20, 50),
                Some(_) | None => environment.sky,
            });
            cx.push_image(FrameBuffer::image(self.key.clone(), payload, area));
        }
        self.hold.resize(area.size());
        for row in 0..area.height {
            let cells: Vec<SizedCell<'_>> = (0..area.width)
                .map(|x| {
                    let at = |half: u16| {
                        let y = (2 * row + half) * scale;
                        frame.pixel(x * scale, y).expect("inside")
                    };
                    let [upper, lower] = self.hold.hold(x, row, [at(0), at(1)]);
                    SizedCell {
                        symbol: "▀",
                        width: 1,
                        style: Style {
                            fg: Some(Color::Rgb(upper.r, upper.g, upper.b)),
                            bg: Some(Color::Rgb(lower.r, lower.g, lower.b)),
                            ..Default::default()
                        },
                    }
                })
                .collect();
            cx.replace_cells(0, i64::from(row), cells);
        }
        // The game's own words over the scene, with the image kept out from under them.
        cx.replace_ascii_run(1, 1, b"SPEED 88", Style::default());
        cx.replace_blanks(1, 2, 4, Style::default());
        cx.replace_cell(5, 2, "x", Style::default());
        cx.restyle(LocalRect::new(1, 1, 4, 1), Style::default());
        if scale > 1 {
            cx.occlude_images(LocalRect::terminal(Rect::new(1, 1, 8, 2)));
        }
    }
}

#[test]
fn a_view_answers_what_the_game_asks_and_draws_are_exact() {
    let camera = Camera::new(Vec3::new(0.0, 2.0, 8.0), Vec3::ZERO);
    let view = View::new(&camera, Size::new(40, 12), 2.0).expect("a view");
    assert_eq!(view.pixels(), Size::new(40, 24));
    assert!(view.sphere_visible(Vec3::ZERO, 1.0));
    assert!(view.box_visible(Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0)));
    assert!(view.project(Vec3::ZERO).is_some());
    assert!(view.lens().project(Vec3::ZERO).is_some() && view.lens().depth(Vec3::ZERO) > 1.0);
    let copy = view;
    assert!(copy == view, "a view is a key the game compares");

    let mesh = Arc::new(scene_mesh());
    let prepared = PreparedMesh::new(mesh.clone(), Affine::IDENTITY);
    assert!(prepared.geometry_bytes() > 0);
    let environment = Environment {
        fog: Fog::None,
        ..environment()
    };
    assert!(environment.fog == Fog::None && environment != Environment::default());
    let mut raster = Rasterizer::new();
    let (mut direct, mut retained) = (FrameBuffer::new(), FrameBuffer::new());
    raster.begin(&mut direct, &view, &environment);
    raster.draw(&mut direct, &view, &environment, &mesh, &Instance::IDENTITY);
    let stats = raster.stats();
    assert!(stats.pixels_written > 0);
    raster.begin(&mut retained, &view, &environment);
    raster.draw_prepared(&mut retained, &view, &environment, &prepared, None);
    assert_eq!(stats, raster.stats());
    assert_eq!(direct.digest(), retained.digest());
    assert_eq!(direct, retained);

    // A kept frame is restored without another allocation.
    let kept = direct.clone();
    direct.clear(Rgb::BLACK);
    direct.clone_from(&kept);
    assert_eq!(direct.digest(), kept.digest());
    direct.resize_pixels(Size::new(8, 6));
    assert_eq!(direct.cells(), Size::new(8, 3));
}

#[test]
fn a_frame_carries_the_image_and_its_cells() {
    let mut pass = Pass::new();
    for (capabilities, images) in [(PIXELS, 1), (PictureCapabilities::default(), 0)] {
        let mut buffer = Buffer::empty(AREA);
        let mut frame = Frame::new(&mut buffer);
        frame.set_picture_capabilities(capabilities);
        PaintCx::new(&mut frame).with_child(0, 0, LocalRect::terminal(AREA), |cx| {
            assert_eq!(cx.clip(), AREA);
            pass.paint(cx, AREA);
        });
        assert_eq!(frame.images_declared(), images == 1);
        assert_eq!(frame.images().len(), images);
        let [ImageContribution::Present(image)] = frame.images() else {
            assert_eq!(images, 0);
            continue;
        };
        let ImagePlacement {
            key,
            payload,
            destination,
            fit,
            lifecycle,
            ..
        } = image;
        assert_eq!((key, *destination), (&pass.key, AREA));
        assert!(*fit == ImageFit::Stretch && *lifecycle == ImageLifecycle::Frame);
        let ImagePayload::Pixels {
            bytes,
            width: 80,
            height: 48,
            format: ImagePixelFormat::Rgb8,
        } = payload
        else {
            panic!("{payload:?}");
        };
        assert_eq!(bytes.len(), 80 * 48 * 3);
    }
}

#[test]
fn frames_prepared_apart_reach_a_window_and_a_terminal() -> io::Result<()> {
    // A window's painter prepares whole frames and hands them over shared.
    let mut pass = Pass::new();
    let mut state = PresentationState::new(Rect::new(0, 0, 1, 1));
    state.resize(AREA);
    state.set_picture_capabilities(PIXELS);
    let shared: Option<Arc<PreparedPresentation>> = state
        .prepare(Damage::Full, |cx| pass.paint(cx, AREA))
        .map(Arc::new);
    let shared = shared.expect("a frame");
    assert_eq!((shared.images().len(), shared.buffer().area()), (1, AREA));

    // A terminal's commits the runs of cells that changed, or the prepared frame as it is.
    let mut terminal = Terminal::new(Vec::new(), Rect::new(0, 0, 1, 1));
    terminal.resize(AREA);
    assert_eq!(terminal.area(), AREA);
    let _: DrawStats = terminal.draw(|cx| {
        cx.set_cursor_local(3, 1, true);
        cx.push_hit(HitRegion::new("overlay", AREA));
    })?;
    assert!(terminal.cursor().is_some() && terminal.hits().regions().len() == 1);
    let prepared = terminal.prepare_frame(Damage::Full, |cx| pass.paint(cx, AREA));
    terminal.draw_prepared_with_output_hooks(prepared, |_| Ok(false), |_, _, _| Ok(()))?;
    assert!(terminal.cursor().is_none() && !terminal.writer().is_empty());
    let next = terminal
        .prepare_frame(Damage::Full, |cx| {
            pass.paint(cx, AREA);
            cx.fill(LocalRect::new(4, 5, 3, 1), " ", Style::default());
        })
        .expect("a frame");
    assert!(next.cursor().is_none() && next.hits().regions().is_empty());
    assert!(next.grid_fragments().is_empty() && next.native_pictures().is_empty());
    assert!(next.occluded_regions().is_empty() && next.links().is_empty());
    assert_eq!(next.image_scene().source_placements().len(), 0);
    assert_eq!(terminal.image_scene().source_placements().len(), 0);
    assert!(terminal.images().is_empty() && terminal.retained_links().is_empty());
    terminal.writer_mut().clear();
    terminal.draw_over_with_output_hooks(
        |cx| cx.copy_cells(next.buffer(), 5, 4..7),
        |_, _| Ok(false),
        |_, _, _, _| Ok(()),
    )?;
    let retained = terminal.retained_buffer().expect("drawn");
    assert_eq!(retained.cells(), next.buffer().cells());
    terminal.reset();
    assert!(terminal.retained_buffer().is_none());
    Ok(())
}
