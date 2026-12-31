//! Scenes drawn on the GPU against the CPU's, within the tolerances of `compare`.
//!
//! They fail without the adapter that tests draw on (`bmux_gpu::testing`).
//! `BMUX_RASTER3D_GPU=ADAPTER` (as `rendering.adapter`) runs them on another, and
//! `BMUX_RASTER3D_DUMP=DIR` keeps pictures of what failed.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_color::Rgb;
use bmux_gpu::{GpuContext, ReadbackRing, SharedTexture, wgpu};
use bmux_raster3d_gpu::{GpuBackend, GpuRaster3d, Layer, SceneTargets, Wanted, compare};
use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePixelFormat;
use bmux_tui::style::Color;
use bmux_tui_components::raster3d::{
    CellOptions, CpuBackend, Effect, Environment, Instance, Mesh, Recorder, RenderBackend,
    RenderError, RenderSpec, SceneList, Sprite, View, Wait,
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
    let context = context();
    let mut gpu = GpuBackend::new(&context).expect("supported");
    bmux_raster3d_gpu::check(&context, &mut gpu).expect("as the CPU draws it");
}

#[test]
fn seeded_scenes_are_the_cpus_within_tolerance() {
    let context = context();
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
    let context = context();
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
    let context = context();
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
    let context = context();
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
    let context = context();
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

/// Effects with shaders are drawn as their Rust functions are, one after the other, those that
/// read the scene too, with lights and without; one whose shader is another picture, does not
/// compile or is missing is refused.
#[test]
fn effects_are_the_cpus_within_tolerance() {
    let context = context();
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let mist = |level: f32| {
        let least = f64::from(level);
        Effect::pixel(move |pixel| {
            let Some(at) = pixel.world() else {
                let up = pixel.ray().normalized().map_or(0.0, |ray| ray.y);
                return towards(pixel.color, Rgb::new(90, 120, 200), up.clamp(0.0, 1.0));
            };
            let thick = ((least - at.y) / 4.0).clamp(0.0, 1.0);
            let tagged = if pixel.tag % 2 == 1 { 0.5 } else { 1.0 };
            towards(pixel.color, Rgb::new(210, 214, 220), thick * tagged)
        })
        .wgsl(
            "const $SKY = vec3<f32>(90.0, 120.0, 200.0);
            fn $shade(pixel: Pixel) -> vec3<f32> {
                if pixel.depth == 0.0 {
                    let up = clamp(normalize(pixel.ray).y, 0.0, 1.0);
                    return mix(pixel.color, $SKY, up);
                }
                let height = eye().y + pixel.ray.y * pixel.depth;
                let thick = clamp(($data(1u).x - height) / 4.0, 0.0, 1.0);
                let tagged = select(1.0, 0.5, pixel.tag % 2u == 1u);
                return mix(pixel.color, $data(0u).rgb, thick * tagged);
            }",
            [[210.0, 214.0, 220.0, 0.0], [level, 0.0, 0.0, 0.0]],
        )
    };
    let mirror = || {
        Effect::view(|pixel, scene| {
            let across = scene.pixels().width - 1 - pixel.x;
            let there = scene.pixel(across, pixel.y).expect("inside");
            let near = scene
                .depth(across, pixel.y)
                .is_some_and(|depth| depth < 12.0);
            towards(pixel.color, there, if near { 0.5 } else { 0.25 })
        })
        .wgsl(
            "fn $shade(pixel: Pixel) -> vec3<f32> {
                let there = vec2<u32>(view_size().x - 1u - pixel.at.x, pixel.at.y);
                let depth = scene_depth(there);
                let near = depth > 0.0 && depth < 12.0;
                return mix(pixel.color, scene_color(there), select(0.25, 0.5, near));
            }",
            [],
        )
    };
    // What stands one step behind each surface, as a puddle shows it.
    let behind = || {
        Effect::view(|pixel, scene| {
            let Some(depth) = pixel.depth else {
                return pixel.color;
            };
            let lens = pixel.view().lens();
            let at = lens.camera.eye.add_scaled(pixel.ray(), depth);
            let probe = at + Vec3::new(0.37, 0.61, 0.0);
            let shown = lens
                .project(probe)
                .filter(|at| at[0] >= 0.0 && at[1] >= 0.0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A pixel.
            let there = shown.and_then(|[x, y]| scene.pixel(x as u16, y as u16));
            there.map_or(Rgb::new(9, 9, 9), |there| towards(pixel.color, there, 0.5))
        })
        .wgsl(
            "fn $shade(pixel: Pixel) -> vec3<f32> {
                if pixel.depth == 0.0 {
                    return pixel.color;
                }
                let at = seen(pixel.ray * pixel.depth + $data(0u).xyz);
                if at.z < $data(0u).w || any(at.xy < vec2<f32>(0.0))
                    || any(at.xy >= vec2<f32>(view_size())) {
                    return vec3<f32>(9.0);
                }
                return mix(pixel.color, scene_color(vec2<u32>(at.xy)), 0.5);
            }",
            [[0.37, 0.61, 0.0, 0.05]],
        )
    };
    let image = RenderSpec::new().image(ImagePixelFormat::Rgba8);
    let mut recorder = Recorder::new();
    let mut wrong = Vec::new();
    for seed in 0..16 {
        #[allow(clippy::cast_precision_loss)] // A small seed.
        let mist = mist(1.0 + seed as f32 / 4.0);
        let lists = [
            vec![mist.clone()],
            vec![mirror()],
            vec![behind()],
            vec![mist.clone(), mirror(), mist],
        ];
        for (number, effects) in lists.iter().enumerate() {
            let scene = support::scene(seed, Size::new(60, 20), [2, 4]);
            scene.record(&mut recorder);
            support::finish(seed, &scene.view, &mut recorder);
            effects.iter().for_each(|effect| recorder.effect(effect));
            let scene = recorder.finish();
            for spec in [image, image.frame()] {
                let reference = CpuBackend::new().render(&scene, &spec).expect("drawn");
                let drawn = match gpu.render(&scene, &spec) {
                    Ok(drawn) => drawn,
                    Err(error) => {
                        wrong.push(format!("seed {seed}, effects {number}: {error}"));
                        continue;
                    }
                };
                let [a, b] = [&reference, &drawn].map(support::pictured);
                let difference = compare::compare(&a, &b, |_, _| ()).expect("of one size");
                let verdict = difference.verdict();
                wrong.extend(
                    verdict
                        .err()
                        .map(|why| format!("seed {seed}, {number}: {why}")),
                );
            }
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));

    let same = || Effect::pixel(|pixel| pixel.color);
    let other = "fn $shade(pixel: Pixel) -> vec3<f32> { return 255.0 - pixel.color; }";
    let broken = "fn $shade(pixel: Pixel) -> vec3<f32> { return pixel.colour; }";
    for (effect, why) in [
        (same(), "without a GPU version"),
        (same().wgsl(other, []), "not its Rust function"),
        (same().wgsl(broken, []), "an effect's shader"),
    ] {
        for _ in 0..2 {
            support::scene(1, Size::new(60, 20), [2, 4]).record(&mut recorder);
            recorder.effect(&effect);
            match gpu.render(&recorder.finish(), &image) {
                Err(RenderError::Unsupported(said)) => assert!(said.contains(why), "{said}"),
                other => panic!("{why}: {other:?}"),
            }
        }
    }
}

/// Surfaces in one plane may show through each other otherwise than on the CPU. That is no
/// reason to refuse an effect, nor to let a wrong one pass.
#[test]
fn an_effect_is_not_blamed_for_surfaces_in_one_plane() {
    let context = context();
    let invert = |right: bool| {
        Effect::pixel(|pixel| {
            let Rgb { r, g, b } = pixel.color;
            Rgb::new(255 - r, 255 - g, 255 - b)
        })
        .wgsl(
            if right {
                "fn $shade(pixel: Pixel) -> vec3<f32> { return 255.0 - pixel.color; }"
            } else {
                "fn $shade(pixel: Pixel) -> vec3<f32> { return pixel.color; }"
            },
            [],
        )
    };
    // Far from the world's middle, as streets are: the planes are the same but for rounding.
    let far = Vec3::new(4123.7, 0.3, -2917.1);
    let quad = |[left, low, right, high]: [f64; 4], color| {
        let [a, b, c, d] = [(left, low), (right, low), (right, high), (left, high)]
            .map(|(x, y)| far + Vec3::new(x, y, y.mul_add(0.7, x * 0.3)));
        let both_sides = bmux_tui_components::raster3d::Material::DEFAULT.cull_back_faces(false);
        Mesh::quad([a, b, c, d], color).with_material(both_sides)
    };
    let image = RenderSpec::new().image(ImagePixelFormat::Rgba8);
    let mut fought = 0;
    for step in 0..12_u32 {
        let eye = far + Vec3::new(f64::from(step).mul_add(0.37, -2.0), 1.3, -6.0);
        let view = View::new(&Camera::new(eye, far), Size::new(64, 24), 2.0);
        let mut recorder = Recorder::new();
        recorder.begin(&view.expect("a view"), &Environment::default());
        let still = &Instance::IDENTITY;
        recorder.draw(
            &quad([-3.1, -2.3, 2.9, 2.7], Rgb::new(220, 60, 30)).into(),
            still,
        );
        recorder.draw(
            &quad([-2.2, -2.9, 3.3, 1.9], Rgb::new(20, 90, 200)).into(),
            still,
        );
        let bare = recorder.finish();
        let mut gpu = GpuBackend::new(&context).expect("supported");
        fought += u32::from(disagreement(&mut gpu, &bare, "one plane").is_some());
        for right in [true, false] {
            recorder.clear_effects();
            recorder.effect(&invert(right));
            let drawn = gpu.render(&recorder.finish(), &image);
            assert_eq!(drawn.is_ok(), right, "step {step}: {drawn:?}");
        }
    }
    assert!(fought > 0, "no scene in which it matters");
}

fn towards(from: Rgb, to: Rgb, amount: f64) -> Rgb {
    let mixed = |from: u8, to: u8| {
        let mixed = (f64::from(to) - f64::from(from)).mul_add(amount, f64::from(from));
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Between two bytes.
        let mixed = (mixed + 0.5).floor() as u8;
        mixed
    };
    Rgb::new(
        mixed(from.r, to.r),
        mixed(from.g, to.g),
        mixed(from.b, to.b),
    )
}

/// A preview holds the colours the stream shows, and changes none of them.
#[test]
fn a_preview_leaves_no_trace() {
    let context = context();
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let mut shown = |level: u8, size: Size, spec: RenderSpec| {
        let camera = Camera::new(Vec3::new(0.0, 0.0, -5.0), Vec3::ZERO).clip(0.5, 50.0);
        let view = View::new(&camera, size, 2.0).expect("a view");
        let mut recorder = Recorder::new();
        recorder.begin(&view, &Environment::default());
        let color = Rgb::new(level, level, level);
        recorder.draw(&wall(0.0, color).into(), &Instance::IDENTITY);
        let drawn = gpu.render(&recorder.finish(), &spec).expect("drawn");
        let cells = drawn.cells().expect("asked for");
        assert_eq!(cells.size(), size);
        cells
            .cells()
            .iter()
            .map(|cell| cell.background)
            .collect::<Vec<_>>()
    };
    let (size, small) = (Size::new(8, 4), Size::new(3, 2));
    let held = RenderSpec::new().cells(CellOptions::new().hold(8));
    let gray = |level: u8, size: Size| {
        let cells = usize::from(size.width) * usize::from(size.height);
        vec![Color::Rgb(level, level, level); cells]
    };
    assert_eq!(shown(100, size, held), gray(100, size));
    // Near what is held, far from it, of another size, and without a hold.
    assert_eq!(shown(106, size, held.preview()), gray(100, size));
    assert_eq!(shown(140, size, held.preview()), gray(140, size));
    assert_eq!(shown(142, size, held.preview()), gray(142, size));
    assert_eq!(shown(60, small, held.preview()), gray(60, small));
    let exact = RenderSpec::new().cells(CellOptions::new()).preview();
    assert_eq!(shown(103, size, exact), gray(103, size));
    assert_eq!(shown(107, size, held), gray(100, size), "still held");
    assert_eq!(shown(140, size, held), gray(140, size));
}

/// Targets hold depths a later pass can turn into distances, and tags.
#[test]
fn depths_and_tags_can_be_read_without_the_backend() {
    let context = context();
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
    let context = context();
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
    let context = context();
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
    let context = context();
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
fn the_time_of_a_frame_is_known_soon_after_it() {
    let context = context();
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let spec = RenderSpec::new().frame();
    let scene = recorded(1, Size::new(60, 20), [8, 16]);
    assert_eq!(gpu.renderer().gpu_time(), None);
    for _ in 0..12 {
        gpu.render(&scene, &spec).expect("drawn");
    }
    let started = Instant::now();
    let time = loop {
        let time = gpu.renderer().gpu_time();
        if time.is_some() || started.elapsed() > Duration::from_secs(10) {
            break time;
        }
    };
    assert_eq!(time.is_some(), context.granted().timestamps);
    assert_ne!(time, Some(Duration::ZERO));
}

#[test]
fn what_it_cannot_draw_it_refuses() {
    let context = context();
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
    let context = context();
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
