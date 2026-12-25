//! Does this device draw scenes as the CPU does?

use std::sync::Arc;

use bmux_color::Rgb;
use bmux_gpu::{GpuContext, check_device};
use bmux_tui::geometry::Size;
use bmux_tui_components::raster3d::{
    CellEncoder, CellEncoding, CellFrame, CellOptions, CpuBackend, DirectionalLight, DrawnView,
    Environment, Fog, FrameBuffer, Instance, Material, Mesh, PointLight, Recorder, RenderBackend,
    RenderSpec, SceneList, Shading, Sprite, Streak, Texture, TextureMaterial, TexturedQuad,
    Transform, View,
};
use bmux_tui_components::world::{Camera, Vec3};

use crate::backend::GpuBackend;
use crate::compare::compare;

/// A small scene with every kind of draw, light and fog in it.
fn scene(density: [u16; 2]) -> Option<Arc<SceneList>> {
    let camera = Camera::new(Vec3::new(0.0, 3.0, -9.0), Vec3::new(0.0, 0.5, 2.0)).clip(0.2, 60.0);
    let view = View::with_density(&camera, Size::new(24, 12), 2.0, density)?;
    let environment = Environment {
        sky: Rgb::new(90, 140, 210),
        light: DirectionalLight {
            direction: Vec3::new(0.4, -1.0, 0.7),
            color: Rgb::new(255, 244, 220),
        },
        ambient: 0.35,
        fog: Fog::Linear {
            start: 10.0,
            end: 60.0,
        },
    };
    let mut recorder = Recorder::new();
    recorder.begin(&view, &environment);
    let ground = Rgb::new(70, 110, 60);
    recorder.draw(
        &Mesh::quad(
            [
                Vec3::new(-40.0, 0.0, -8.0),
                Vec3::new(40.0, 0.0, -8.0),
                Vec3::new(40.0, 0.0, 50.0),
                Vec3::new(-40.0, 0.0, 50.0),
            ],
            ground,
        )
        .into(),
        &Instance::IDENTITY,
    );
    let cube = Mesh::cuboid(
        Vec3::new(-1.0, 0.0, -1.0),
        Vec3::new(1.0, 2.0, 1.0),
        Rgb::new(200, 80, 60),
    )
    .into();
    let round = Mesh::cylinder(
        Vec3::new(0.0, 0.0, 0.0),
        0.8,
        2.5,
        12,
        Rgb::new(240, 240, 250),
    )
    .with_material(
        Material::DEFAULT
            .shading(Shading::Gouraud)
            .cull_back_faces(false),
    )
    .into();
    let at = |x, z, turn, scale| {
        Instance::new(
            Transform::at(Vec3::new(x, 0.0, z))
                .rotated(turn, 0.0, 0.0)
                .scaled(scale)
                .affine(),
        )
    };
    recorder.draw(&cube, &at(-3.0, 1.0, 0.6, Vec3::new(1.0, 1.0, 1.0)));
    let mirrored = at(3.2, 6.0, -0.4, Vec3::new(-1.5, 2.0, 1.0));
    recorder.draw(&cube, &mirrored.tinted(Rgb::new(120, 200, 255)).tagged(9));
    recorder.draw_dithered(&round, &at(0.4, 3.0, 0.0, Vec3::new(1.0, 1.0, 1.0)), 0.6);
    let checks = Texture::from_fn(8, 4, |x, y| {
        (x + y != 5).then(|| {
            if (x + y) % 2 == 0 {
                Rgb::new(250, 250, 250)
            } else {
                Rgb::new(30, 30, 40)
            }
        })
    })
    .into();
    recorder.draw_textured(
        &TexturedQuad::ground(-2.0, 2.0, -3.0, -0.5, 0.0).tiled(2.0, 1.0),
        &checks,
        &TextureMaterial::DECAL,
        7,
    );
    recorder.draw_sprite(
        &Sprite::new(Vec3::new(1.6, 2.6, 0.0), 0.9, Rgb::new(255, 230, 80))
            .round(true)
            .tagged(3),
    );
    recorder.draw_streak(
        &Streak::new(
            Vec3::new(-3.0, 3.2, 2.0),
            Vec3::new(2.5, 3.8, 8.0),
            0.15,
            Rgb::new(255, 120, 220),
        )
        .tail(Rgb::new(40, 60, 160))
        .tagged(4),
    );
    recorder.light(&[
        PointLight::new(Vec3::new(-2.0, 1.5, -2.0), Rgb::new(255, 160, 60), 5.0).intensity(1.5),
        PointLight::new(Vec3::new(2.0, 2.0, -3.0), Rgb::new(200, 220, 255), 14.0)
            .spot(Vec3::new(0.1, -0.4, 1.0), 0.3, 0.5)
            .bands(4),
    ]);
    Some(recorder.finish())
}

/// Draw a small scene of everything on `gpu` and on the CPU, and compare; then the cells made of
/// it.
///
/// # Errors
///
/// What went wrong, or how the pictures differ.
pub fn check_scene(gpu: &mut GpuBackend) -> Result<(), String> {
    let scene = scene([8, 16]).ok_or("no view")?;
    let spec = RenderSpec::new().frame();
    let frame = |backend: &mut dyn RenderBackend| -> Result<Arc<FrameBuffer>, String> {
        let rendered = backend
            .render(&scene, &spec)
            .map_err(|error| error.to_string())?;
        rendered.frame().cloned().ok_or_else(|| "no frame".into())
    };
    let reference = frame(&mut CpuBackend::new())?;
    let drawn = frame(gpu)?;
    compare(&reference, &drawn, |_, _| ())?.verdict()?;
    check_cells(gpu, CellEncoding::Octants)?;
    check_cells(gpu, CellEncoding::HalfBlocks)
}

/// Compare the cells `gpu` makes of its own samples with those the CPU makes of them. The scene
/// has no finish, so its frame is what its cells show.
fn check_cells(gpu: &mut GpuBackend, encoding: CellEncoding) -> Result<(), String> {
    let [columns, rows] = encoding.density();
    let scene = scene([columns, rows]).ok_or("no view")?;
    let options = CellOptions::new().encoding(encoding).diff_readback(true);
    let samples = [2, 2];
    let spec = RenderSpec::new().frame().cells(options).samples(samples);
    let rendered = gpu
        .render(&scene, &spec)
        .map_err(|error| error.to_string())?;
    let (frame, cells) = rendered.frame().zip(rendered.cells()).ok_or("no cells")?;
    let mut frame = FrameBuffer::clone(frame);
    let (colors, _, tags) = frame.buffers_mut(frame.pixels());
    let view = DrawnView {
        colors,
        tags,
        cells: scene.cells(),
        samples,
    };
    let mut expected = CellFrame::default();
    CellEncoder::new()
        .encode(&view, &options, None, &mut expected)
        .map_err(|error| error.to_string())?;
    if **cells == expected {
        return Ok(());
    }
    let wrong = cells.cells().iter().zip(expected.cells());
    Err(format!(
        "{} of {} {} are wrong",
        wrong.filter(|(gpu, cpu)| gpu != cpu).count(),
        expected.cells().len(),
        encoding.name()
    ))
}

/// Whether `context` can be trusted with scenes: that it draws and computes at all, then a scene
/// of everything on `gpu`, which is a backend of it. For
/// [`SharedGpu::self_check`](bmux_gpu::SharedGpu::self_check).
///
/// # Errors
///
/// What it gets wrong.
pub fn check(context: &GpuContext, gpu: &mut GpuBackend) -> Result<(), String> {
    check_device(context)?;
    check_scene(gpu)
}
