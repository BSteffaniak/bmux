//! Scenes drawn on the GPU against the CPU's, within the tolerances of `compare`.
//!
//! They need a software Vulkan driver (lavapipe) and fail without one;
//! `BMUX_GPU_TESTS=off` skips them. `BMUX_RASTER3D_GPU=ADAPTER` (as `rendering.adapter`) runs
//! them on another adapter, and `BMUX_RASTER3D_DUMP=DIR` keeps pictures of what failed.

mod support;

use std::sync::Arc;

use bmux_color::Rgb;
use bmux_gpu::{GpuContext, ReadbackRing, SharedTexture, wgpu};
use bmux_raster3d_gpu::{GpuBackend, GpuRaster3d, Layer, SceneTargets, Wanted, compare};
use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePixelFormat;
use bmux_tui_components::raster3d::{
    CellOptions, CpuBackend, Environment, Instance, Mesh, Recorder, RenderBackend, RenderError,
    RenderSpec, SceneList, Sprite, View, Wait,
};
use bmux_tui_components::world::{Camera, Vec3};
use support::{context, disagreement};

fn recorded(seed: u64, cells: Size, density: [u16; 2]) -> Arc<SceneList> {
    let mut recorder = Recorder::new();
    support::scene(seed, cells, density).record(&mut recorder);
    recorder.finish()
}

#[test]
fn the_self_check_passes() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    bmux_raster3d_gpu::check(&context, &mut gpu).expect("as the CPU draws it");
}

#[test]
fn seeded_scenes_are_the_cpus_within_tolerance() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let mut recorder = Recorder::new();
    let mut wrong = Vec::new();
    for (index, (cells, density)) in support::SIZES.into_iter().enumerate() {
        for seed in 0..48 {
            let scene = support::scene(seed, cells, density);
            scene.record(&mut recorder);
            support::finish(seed, &scene.view, &mut recorder);
            let name = format!("size{index}-seed{seed}");
            wrong.extend(disagreement(&mut gpu, &recorder.finish(), &name));
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}

/// With several samples to a pixel, every sample is the CPU's, and so are the pixels they average
/// to, but for a few along edges where one sample of a pixel is on the other side: at most
/// [`AVERAGES`] of them for each four samples, and by no more than one sample counts.
#[test]
fn samples_are_the_cpus_within_tolerance() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let mut recorder = Recorder::new();
    let mut wrong = Vec::new();
    for samples in [[2, 2], [2, 4], [4, 2], [1, 4]] {
        let count = samples[0] * samples[1];
        for seed in 0..24 {
            let scene = support::scene(seed, Size::new(60, 20), [2, 4]);
            scene.record(&mut recorder);
            support::finish(seed, &scene.view, &mut recorder);
            let scene = recorder.finish();
            let name = format!("samples{}x{}-seed{seed}", samples[0], samples[1]);
            let spec = RenderSpec::new()
                .frame()
                .image(ImagePixelFormat::Rgba8)
                .samples(samples);
            let reference = CpuBackend::new().render(&scene, &spec).expect("drawn");
            let drawn = gpu.render(&scene, &spec).expect("drawn");
            let frames = [&reference, &drawn].map(|drawn| drawn.frame().expect("asked for"));
            let frames = compare::compare(frames[0], frames[1], |_, _| ()).expect("of one size");
            wrong.extend(frames.verdict().err().map(|why| format!("{name}: {why}")));
            let [reference, drawn] = [&reference, &drawn].map(support::pictured);
            let size = reference.pixels();
            let apart: Vec<_> = (0..size.height)
                .flat_map(|y| (0..size.width).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let [a, b] = [&reference, &drawn].map(|frame| {
                        let color = frame.pixel(x, y).expect("a pixel");
                        [color.r, color.g, color.b]
                    });
                    (0..3).map(|k| a[k].abs_diff(b[k])).max().unwrap_or(0)
                })
                .filter(|apart| *apart > compare::COLOR)
                .collect();
            let most = f64::from(size.width) * f64::from(size.height) * AVERAGES;
            let one = 255 / count + u16::from(compare::COLOR);
            #[allow(clippy::cast_precision_loss)] // Counts of pixels.
            if apart.len() as f64 > most * f64::from(count) / 4.0
                || apart.iter().any(|apart| u16::from(*apart) > one)
            {
                let by = apart.iter().max();
                wrong.push(format!("{name}: {} pixels, by up to {by:?}", apart.len()));
            }
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}

/// The texels of `layer`, a word each.
fn words(context: &GpuContext, encoder: wgpu::CommandEncoder, layers: &[&Layer]) -> Vec<Vec<u32>> {
    let mut encoder = encoder;
    let mut ring = ReadbackRing::<4>::new(context, "test");
    let tickets: Vec<_> = layers
        .iter()
        .map(|layer| {
            ring.copy_texture(&mut encoder, &layer.texture)
                .expect("free")
        })
        .collect();
    let submission = context.queue().submit([encoder.finish()]);
    for ticket in &tickets {
        ring.submitted(ticket, submission.clone());
    }
    tickets
        .into_iter()
        .map(|ticket| {
            let bytes = ring
                .wait(ticket, std::time::Duration::from_secs(60), |read| {
                    read.to_vec()
                })
                .expect("read");
            bytemuck::pod_collect_to_vec(&bytes)
        })
        .collect()
}

fn encoder(context: &GpuContext) -> wgpu::CommandEncoder {
    context
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default())
}

const SCENE: Wanted = Wanted {
    scene: true,
    shown: false,
};

/// The most averaged pixels that may differ from the CPU's by more than a sample may
/// (`compare::COLOR`), as a share of all.
///
/// An average is off by more only where one of its four samples is on the other side of an
/// edge: with `compare::STRAYS` such samples, that is 4 pixels in 1,000 at most. Half of that is
/// asked for; the worst measured is under 1, on lavapipe and RADV.
const AVERAGES: f64 = 0.002;

/// Each pixel's samples average to what the CPU's pixels of a view of so many pixels do.
#[test]
fn samples_average_to_the_cpus_finer_view() {
    let Some(context) = context() else { return };
    let mut renderer = GpuRaster3d::new(&context).expect("supported");
    let cells = Size::new(60, 30);
    let mut wrong = Vec::new();
    for seed in 0..24 {
        // One cell as 2 x 4 pixels, and as 1 x 2 pixels of 2 x 2 samples.
        let [fine, coarse] = [([2, 4], 2.0), ([1, 2], 1.0)].map(|(density, scale)| {
            let mut scene = support::scene(seed, cells, density);
            for draw in &mut scene.draws {
                // Least sizes are in pixels: the same on both views, and large enough that no
                // draw falls back to the one pixel under it.
                match draw {
                    support::Draw::Sprite(sprite) => {
                        sprite.min_pixels = sprite.min_pixels.max(3.0) * scale;
                    }
                    support::Draw::Streak(streak) => {
                        streak.min_pixels = streak.min_pixels.max(3.0) * scale;
                    }
                    support::Draw::Mesh(..) | support::Draw::Quad(..) => {}
                }
            }
            let mut recorder = Recorder::new();
            scene.record(&mut recorder);
            recorder.finish()
        });
        let reference = CpuBackend::new()
            .render(&fine, &RenderSpec::new().frame())
            .expect("drawn");
        let reference = reference.frame().expect("asked for");
        let mut targets = SceneTargets::with_samples(&context, [2, 2]);
        let mut encoder = encoder(&context);
        renderer
            .render_into(&mut encoder, &coarse, &mut targets, SCENE)
            .expect("drawn");
        let samples = words(&context, encoder, &[targets.scene().expect("asked for")]).remove(0);
        let size = reference.pixels();
        assert_eq!(targets.size(), [size.width, size.height].map(u32::from));
        let average = |x: u16, y: u16, sample: &dyn Fn(u16, u16) -> [u8; 4]| {
            let samples = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| sample(x + dx, y + dy));
            [0, 1, 2].map(|channel| {
                let sum: u32 = samples.iter().map(|rgba| u32::from(rgba[channel])).sum();
                f64::from(sum) / 4.0
            })
        };
        let differ = (0..size.height)
            .step_by(2)
            .flat_map(|y| (0..size.width).step_by(2).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let cpu = average(x, y, &|x, y| {
                    let color = reference.pixel(x, y).expect("a pixel");
                    [color.r, color.g, color.b, 255]
                });
                let gpu = average(x, y, &|x, y| {
                    samples[usize::from(y) * usize::from(size.width) + usize::from(x)].to_le_bytes()
                });
                (0..3)
                    .any(|channel| (cpu[channel] - gpu[channel]).abs() > f64::from(compare::COLOR))
            })
            .count();
        let pixels = samples.len() / 4;
        eprintln!("seed {seed}: {differ} of {pixels}");
        #[allow(clippy::cast_precision_loss)] // Counts of pixels.
        if differ as f64 > pixels as f64 * AVERAGES {
            wrong.push((seed, differ));
        }
    }
    assert_eq!(wrong, [], "seeds and pixels");
}

fn front() -> View {
    let camera = Camera::new(Vec3::new(0.0, 0.0, -5.0), Vec3::ZERO).clip(0.5, 50.0);
    View::with_density(&camera, Size::new(8, 4), 2.0, [2, 4]).expect("a view")
}

fn wall(depth: f64, color: Rgb) -> Mesh {
    let at = |x: f64, y: f64| Vec3::new(x, y, depth);
    Mesh::quad(
        [at(-9.0, -9.0), at(9.0, -9.0), at(9.0, 9.0), at(-9.0, 9.0)],
        color,
    )
    .with_material(
        bmux_tui_components::raster3d::Material::DEFAULT
            .shading(bmux_tui_components::raster3d::Shading::Unlit)
            .cull_back_faces(false),
    )
}

/// Two scenes in one submission keep what each needs apart.
#[test]
fn scenes_recorded_together_do_not_mix() {
    let Some(context) = context() else { return };
    let mut renderer = GpuRaster3d::new(&context).expect("supported");
    let colors = [Rgb::new(200, 10, 20), Rgb::new(30, 220, 40)];
    let mut targets = colors.map(|_| SceneTargets::new(&context));
    let mut encoder = encoder(&context);
    for (color, targets) in colors.into_iter().zip(&mut targets) {
        let mut recorder = Recorder::new();
        recorder.begin(&front(), &Environment::default());
        recorder.draw(&wall(0.0, color).into(), &Instance::IDENTITY);
        let drawn = renderer
            .render_into(&mut encoder, &recorder.finish(), targets, SCENE)
            .expect("drawn");
        assert_eq!((drawn.draw_calls, drawn.passes), (1, 0));
    }
    let layers = [0, 1].map(|index: usize| targets[index].scene().expect("asked for"));
    for (words, color) in words(&context, encoder, &layers).iter().zip(colors) {
        let expected = u32::from_le_bytes([color.r, color.g, color.b, 255]);
        assert!(words.iter().all(|word| *word == expected), "{words:x?}");
    }
}

/// A picture handed to another renderer stays as it is until it is let go, whether it is the
/// draws' own texture or a finished one, and is then drawn into again.
#[test]
fn a_shared_picture_is_kept_until_it_is_let_go() {
    let Some(context) = context() else { return };
    let mut renderer = GpuRaster3d::new(&context).expect("supported");
    let wanted = Wanted {
        scene: false,
        shown: true,
    };
    for finished in [false, true] {
        let mut targets = SceneTargets::new(&context);
        assert!(targets.share().is_none(), "nothing drawn");
        let mut draw = |color, targets: &mut SceneTargets| {
            let mut recorder = Recorder::new();
            recorder.begin(&front(), &Environment::default());
            recorder.draw(&wall(0.0, color).into(), &Instance::IDENTITY);
            if finished {
                support::finish(3, &front(), &mut recorder);
            }
            let mut encoder = encoder(&context);
            renderer
                .render_into(&mut encoder, &recorder.finish(), targets, wanted)
                .expect("drawn");
            let shown = targets.shown().expect("asked for");
            let read = words(&context, encoder, &[shown]);
            (targets.share().expect("a Vulkan device"), read[0].clone())
        };
        let (first, red) = draw(Rgb::new(200, 10, 20), &mut targets);
        let (second, green) = draw(Rgb::new(30, 220, 40), &mut targets);
        assert_ne!(first.texture, second.texture);
        assert_ne!(first.generation, second.generation);
        assert_ne!(red, green);
        let layer = |shared: &SharedTexture| Layer {
            texture: shared.texture.clone(),
            view: shared.view.clone(),
        };
        let kept = [&first, &second].map(|shared| layer(shared.as_ref()));
        let read = words(&context, encoder(&context), &[&kept[0], &kept[1]]);
        assert_eq!(read, [red, green], "as they were handed out");

        let (texture, held) = (first.texture.clone(), second.generation);
        drop(first);
        let (third, _) = draw(Rgb::new(1, 2, 3), &mut targets);
        assert_eq!(third.texture, texture, "drawn into again");
        assert!(third.generation > held);
        assert_eq!(targets.share().expect("again").generation, third.generation);
    }
}

/// Targets hold depths a later pass can turn into distances, and tags.
#[test]
fn depths_and_tags_can_be_read_without_the_backend() {
    let Some(context) = context() else { return };
    let mut renderer = GpuRaster3d::new(&context).expect("supported");
    let mut targets = SceneTargets::with_samples(&context, [3, 2]);
    let mut recorder = Recorder::new();
    recorder.begin(&front(), &Environment::default());
    recorder.draw_sprite(&Sprite::new(Vec3::ZERO, 90.0, Rgb::new(1, 2, 3)).tagged(77));
    let mut encoder = encoder(&context);
    renderer
        .render_into(
            &mut encoder,
            &recorder.finish(),
            &mut targets,
            Wanted::default(),
        )
        .expect("drawn");
    assert!(targets.scene().is_none() && targets.shown().is_none());
    assert_eq!(targets.size(), [16 * 3, 16 * 2]);
    let layers = [targets.depth(), targets.tags()].map(|layer| layer.expect("always there"));
    let read = words(&context, encoder, &layers);
    let scale = targets.depth_scale();
    assert!(
        read[0]
            .iter()
            .all(|word| { (1.0 / scale.inverse(f32::from_bits(*word)) - 5.0).abs() < 1e-4 })
    );
    assert!(read[1].iter().all(|word| *word == 77));
}

/// The first of two draws at one depth keeps its pixels, whatever is drawn between them.
#[test]
fn ties_go_to_the_first_draw() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let mut recorder = Recorder::new();
    recorder.begin(&front(), &Environment::default());
    let colors = [Rgb::new(200, 10, 20), Rgb::new(30, 220, 40)];
    let meshes = colors.map(|color| wall(0.0, color).into());
    for index in [0, 1, 0, 1] {
        recorder.draw(&meshes[index], &Instance::IDENTITY);
    }
    let drawn = gpu
        .render(&recorder.finish(), &RenderSpec::new().frame())
        .expect("drawn");
    assert_eq!(
        drawn.frame().expect("asked for").pixel(5, 5),
        Some(colors[0])
    );
}

/// Meshes are sent once, and those not drawn go when there is no room.
#[test]
fn meshes_stay_until_there_is_no_room() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let spec = RenderSpec::new().frame();
    let render = |gpu: &mut GpuBackend, seed| {
        let scene = recorded(seed, Size::new(10, 5), [2, 4]);
        gpu.render(&scene, &spec).expect("drawn");
        gpu.render(&scene, &spec).expect("drawn");
        gpu.renderer().asset_bytes()
    };
    let one = render(&mut gpu, 1);
    assert!(one > 0);
    let two = render(&mut gpu, 2);
    assert!(two > one);
    gpu.renderer().set_asset_budget(0);
    assert!(render(&mut gpu, 1) < two);
}

#[test]
fn frames_are_collected_in_any_order_and_the_oldest_given_up() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let spec = RenderSpec::new().frame().image(ImagePixelFormat::Rgb8);
    let scenes: Vec<_> = (0..10)
        .map(|seed| recorded(seed, Size::new(10, 5), [2, 4]))
        .collect();
    let tickets: Vec<_> = scenes
        .iter()
        .map(|scene| gpu.submit(scene, &spec).expect("submitted"))
        .collect();
    assert_eq!(
        gpu.collect(tickets[1], Wait::Block).unwrap_err(),
        RenderError::UnknownTicket
    );
    for index in (2..10).rev() {
        let drawn = if index == 9 {
            loop {
                if let Some(drawn) = gpu.collect(tickets[index], Wait::Poll).expect("drawn") {
                    break drawn;
                }
            }
        } else {
            gpu.collect(tickets[index], Wait::Block)
                .expect("drawn")
                .expect("waited for")
        };
        let alone = gpu.render(&scenes[index], &spec).expect("drawn");
        assert_eq!(drawn.frame(), alone.frame(), "scene {index}");
        assert_eq!(drawn.image(), alone.image(), "scene {index}");
    }
    assert_eq!(gpu.waiting(), 0);
}

#[test]
fn what_it_cannot_draw_it_refuses() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let scene = recorded(1, Size::new(4, 4), [2, 4]);
    let cells = RenderSpec::new().cells(CellOptions::new());
    assert!(matches!(
        gpu.submit(&scene, &cells),
        Err(RenderError::Unsupported(_))
    ));
    let mut recorder = Recorder::new();
    recorder.begin_blank(Size::new(5000, 4), [8, 16], &Environment::default());
    let wide = RenderSpec::new().image(ImagePixelFormat::Rgba8);
    assert!(matches!(
        gpu.submit(&recorder.finish(), &wide),
        Err(RenderError::Unsupported(_))
    ));
    // And goes on drawing what it can, a view of nothing among it.
    recorder.begin_blank(Size::new(5, 4), [2, 4], &Environment::default());
    assert_eq!(disagreement(&mut gpu, &recorder.finish(), "blank"), None);
}

#[test]
fn a_lost_device_says_so() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let scene = recorded(1, Size::new(4, 4), [2, 4]);
    let spec = RenderSpec::new().frame();
    let ticket = gpu.submit(&scene, &spec).expect("submitted");
    context.device().destroy();
    while !context.is_lost() {
        let _ = context.device().poll(wgpu::PollType::Poll);
    }
    let lost = |result: Result<_, RenderError>| {
        assert!(
            matches!(result, Err(RenderError::DeviceLost(_))),
            "{result:?}"
        );
    };
    lost(gpu.collect(ticket, Wait::Block).map(|_| ()));
    lost(gpu.submit(&scene, &spec).map(|_| ()));
    // The CPU still draws it.
    assert!(CpuBackend::new().render(&scene, &spec).is_ok());
}
