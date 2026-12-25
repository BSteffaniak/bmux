//! Tests of recorded scenes drawn by the CPU backend: its outputs against what
//! `FrameBuffer` paints and shows, the finish, tickets, and buffers used again.

use std::sync::Arc;

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;

use super::golden_tests::scene;
use super::*;
use crate::world::{Camera, Vec3};

const CELLS: Size = Size::new(48, 16);

fn recorded(seed: u64, density: [u16; 2]) -> Arc<SceneList> {
    let mut recorder = Recorder::new();
    scene(seed, CELLS, density).record(&mut recorder);
    recorder.finish()
}

fn painted(paint: impl FnOnce(&mut PaintCx<'_, '_>)) -> Buffer {
    let mut buffer = Buffer::empty(Rect::new(0, 0, CELLS.width, CELLS.height));
    paint(&mut PaintCx::new(&mut Frame::new(&mut buffer)));
    buffer
}

fn bytes(payload: &ImagePayload) -> &[u8] {
    match payload {
        ImagePayload::Pixels { bytes, .. } => bytes,
        ImagePayload::Png { .. } => panic!("not pixels"),
    }
}

#[test]
fn cells_are_what_the_frame_paints() {
    let palettes = [
        Palette::TrueColor,
        Palette::Xterm256 { dither: false },
        Palette::Xterm256 { dither: true },
    ];
    let mut backend = CpuBackend::new();
    for seed in 0..12_u32 {
        let options = PaintOptions {
            palette: palettes[usize::try_from(seed % 3).expect("small")],
            quantize: if seed % 2 == 0 { 0 } else { 6 },
        };
        let mut hold = ColorHold::new(12);
        let spec = RenderSpec::new()
            .frame()
            .stream(seed)
            .cells(CellOptions::new().paint(options).hold(12));
        // The second frame is a neighbour's, so some cells hold and some do not.
        for seed in [seed, seed, seed + 1] {
            let drawn = backend
                .render(&recorded(u64::from(seed), [1, 2]), &spec)
                .expect("drawn");
            let (frame, cells) = (drawn.frame().expect("frame"), drawn.cells().expect("cells"));
            assert_eq!(
                painted(|cx| cells.paint(cx, 0, 0)),
                painted(|cx| frame.paint_held(cx, 0, 0, &options, &mut hold)),
                "scene {seed}"
            );
            for y in 0..CELLS.height {
                for x in 0..CELLS.width {
                    assert_eq!(cells.cell_tags(x, y), frame.cell_tags(x, y));
                }
            }
        }
    }
}

#[test]
fn images_are_the_frames_pixels_in_every_format() {
    let mut backend = CpuBackend::new();
    for seed in 0..6 {
        let scene = recorded(seed, [3, 5]);
        let spec = RenderSpec::new().frame().image(ImagePixelFormat::Rgb8);
        let drawn = backend.render(&scene, &spec).expect("drawn");
        let plain = drawn.frame().expect("frame").image_payload();
        assert_eq!(drawn.image(), Some(&plain));
        let drawn = backend
            .render(&scene, &RenderSpec::new().image(ImagePixelFormat::Rgba8))
            .expect("drawn");
        let opaque: Vec<u8> = bytes(&plain)
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[red, green, blue]| [red, green, blue, 255])
            .collect();
        assert_eq!(bytes(drawn.image().expect("image")), opaque);
        assert!(drawn.frame().is_none(), "not asked for");
    }
}

#[test]
fn the_finish_changes_what_shows_and_not_the_frame() {
    let gradient = SkyGradient {
        horizon: Rgb::new(200, 180, 160),
        zenith: Rgb::new(20, 30, 90),
        horizon_row: 20.0,
        rise: 16.0,
        stars: None,
    };
    let mut recorder = Recorder::new();
    let mut skies = 0;
    let render = |recorder: &Recorder| {
        CpuBackend::new()
            .render(
                &recorder.finish(),
                &RenderSpec::new().frame().image(ImagePixelFormat::Rgba8),
            )
            .expect("drawn")
    };
    for seed in 0..8 {
        scene(seed, CELLS, [1, 2]).record(&mut recorder);
        let plain = render(&recorder);
        recorder.background(Background::Gradient(gradient));
        recorder.grade(Some(ColorGrade::from_fn(|value| 255 - value)));
        let finished = render(&recorder);
        let (before, after) = (
            plain.frame().expect("frame"),
            finished.frame().expect("frame"),
        );
        assert_eq!(before.digest(), after.digest());
        let width = usize::from(CELLS.width);
        for (index, shown) in bytes(finished.image().expect("image"))
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
        {
            let x = u16::try_from(index % width).expect("small");
            let y = u16::try_from(index / width).expect("small");
            let color = if after.depth(x, y).is_some() {
                after.pixel(x, y).expect("a pixel")
            } else {
                skies += 1;
                gradient.row(y)
            };
            assert_eq!(
                *shown,
                [255 - color.r, 255 - color.g, 255 - color.b, 255],
                "({x}, {y})"
            );
        }
    }
    assert_ne!(skies, 0, "some sky shows");
}

/// Without a view, only the background shows, and draws are dropped.
#[test]
fn a_camera_without_a_view_leaves_the_sky() {
    let mut recorder = Recorder::new();
    let environment = Environment {
        sky: Rgb::new(9, 8, 7),
        ..Environment::DEFAULT
    };
    assert!(View::new(&Camera::new(Vec3::ZERO, Vec3::ZERO), CELLS, 2.0).is_none());
    recorder.begin_blank(CELLS, [1, 2], &environment);
    let cube = Mesh::cuboid(Vec3::ZERO, Vec3::new(1.0, 1.0, 1.0), Rgb::WHITE);
    recorder.draw(&cube.into(), &Instance::IDENTITY);
    assert!(recorder.finish().draws().is_empty());
    let drawn = CpuBackend::new()
        .render(&recorder.finish(), &RenderSpec::new().frame())
        .expect("drawn");
    let frame = drawn.frame().expect("frame");
    assert_eq!(frame.cells(), CELLS);
    assert_eq!(frame.pixel(5, 5), Some(environment.sky));
    assert_eq!(drawn.stats(), RasterStats::default());
}

#[test]
fn tickets_are_collected_once_in_any_order() {
    let mut backend = CpuBackend::new();
    let spec = RenderSpec::new().frame();
    let digest = |rendered: Rendered| rendered.frame().expect("frame").digest();
    let alone: Vec<u64> = (0..3)
        .map(|seed| {
            digest(
                backend
                    .render(&recorded(seed, [1, 2]), &spec)
                    .expect("drawn"),
            )
        })
        .collect();
    let tickets: Vec<Ticket> = (0..3)
        .map(|seed| backend.submit(&recorded(seed, [1, 2]), &spec).expect("ok"))
        .collect();
    for seed in [2, 0, 1] {
        let drawn = backend.collect(tickets[seed], Wait::Block).expect("known");
        assert_eq!(digest(drawn.expect("finished")), alone[seed]);
        assert_eq!(
            backend
                .collect(tickets[seed], Wait::Poll)
                .expect_err("gone"),
            RenderError::UnknownTicket
        );
    }
    // The oldest of too many is dropped.
    let tickets: Vec<Ticket> = (0..9)
        .map(|seed| backend.submit(&recorded(seed, [1, 2]), &spec).expect("ok"))
        .collect();
    assert!(backend.collect(tickets[0], Wait::Block).is_err());
    assert!(backend.collect(tickets[1], Wait::Block).is_ok());
}

#[test]
fn cells_need_a_view_of_their_density() {
    let spec = RenderSpec::new().cells(CellOptions::new());
    let error = CpuBackend::new()
        .submit(&recorded(1, [8, 16]), &spec)
        .expect_err("another density");
    assert!(matches!(error, RenderError::Unsupported(_)), "{error}");
}

/// What a caller lets go is drawn into again; what it holds is not.
#[test]
fn buffers_nobody_holds_are_used_again() {
    let mut backend = CpuBackend::new();
    let mut recorder = Recorder::new();
    let spec = RenderSpec::new().frame().image(ImagePixelFormat::Rgba8);
    let mut draw = |seed: u64| {
        scene(seed, CELLS, [1, 2]).record(&mut recorder);
        backend.render(&recorder.finish(), &spec).expect("drawn")
    };
    let address = |rendered: &Rendered| {
        let image = bytes(rendered.image().expect("image")).as_ptr() as usize;
        let frame = Arc::as_ptr(rendered.frame().expect("frame")) as usize;
        (image, frame)
    };
    let held = draw(0);
    let shown = bytes(held.image().expect("image")).to_vec();
    let first = address(&draw(1));
    for seed in 2..8 {
        let drawn = draw(seed);
        assert_eq!(address(&drawn), first, "the free buffers again");
        assert_ne!(address(&drawn), address(&held));
    }
    assert_eq!(bytes(held.image().expect("image")), shown);
}

/// A recorder keeps what it gave away unchanged, and records into lists nobody holds.
#[test]
fn recorded_scenes_do_not_change_once_given_away() {
    let mut recorder = Recorder::new();
    let first = scene(1, CELLS, [1, 2]);
    first.record(&mut recorder);
    let given = recorder.finish();
    let draws = given.draws().len();
    recorder.draw_sprite(&Sprite::new(Vec3::ZERO, 1.0, Rgb::WHITE));
    assert_eq!(given.draws().len(), draws);
    assert_eq!(recorder.finish().draws().len(), draws + 1);
    first.record(&mut recorder);
    assert_eq!(recorder.finish().draws().len(), draws);
    let address = Arc::as_ptr(&recorder.finish());
    drop(given);
    first.record(&mut recorder);
    assert_eq!(Arc::as_ptr(&recorder.finish()), address);
}

/// Each list of a recorder with a capacity has room for its draws before the first, and keeps
/// it when recorded into again.
/// An effect sees each pixel once with what the frame holds there, on any number of threads,
/// after the background and before the grade.
#[test]
fn an_effect_is_a_function_of_each_shown_pixel() {
    let camera = Camera::new(Vec3::new(3.0, 2.5, 6.0), Vec3::ZERO);
    let view = View::with_density(&camera, Size::new(100, 40), 2.0, [2, 4]).expect("a view");
    let (low, high) = (Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
    let cube = MeshRef::new(Mesh::cuboid(low, high, Rgb::new(200, 60, 60)));
    let sky = SkyGradient {
        horizon: Rgb::new(10, 20, 30),
        zenith: Rgb::new(200, 210, 220),
        horizon_row: 120.0,
        rise: 90.0,
        stars: None,
    };
    let shade = |color: Rgb, x: u16, y: u16, world: Option<Vec3>, tag: u32| {
        let [x, y] = [x, y].map(|at| at.to_le_bytes()[0]);
        let high = world.is_some_and(|at| at.y > 0.25);
        let tag = tag.to_le_bytes()[0];
        Rgb::new(
            color.r ^ x,
            color.g ^ y,
            if high { 255 } else { color.b ^ tag },
        )
    };
    let effect = Effect::pixel(move |pixel| {
        assert_eq!(pixel.world().is_some(), pixel.depth.is_some());
        shade(pixel.color, pixel.x, pixel.y, pixel.world(), pixel.tag)
    });
    let after = Effect::pixel(|pixel| Rgb::new(pixel.color.b, pixel.color.r, pixel.color.g));
    let mut recorder = Recorder::new();
    recorder.begin(&view, &Environment::DEFAULT);
    recorder.draw(&cube, &Instance::IDENTITY.tagged(9));
    recorder.background(Background::Gradient(sky));
    recorder.effect(&effect);
    recorder.effect(&after);
    recorder.grade(Some(ColorGrade::from_fn(|value| 255 - value)));
    let scene = recorder.finish();
    let spec = RenderSpec::new().frame().image(ImagePixelFormat::Rgb8);
    let mut images = Vec::new();
    for threads in [1, 8] {
        let threads = threads.try_into().expect("not zero");
        let mut backend = CpuBackend::new().threads(threads).splitting_small_frames();
        let drawn = backend.render(&scene, &spec).expect("drawn");
        let frame = drawn.frame().expect("asked for");
        let image = bytes(drawn.image().expect("asked for")).to_vec();
        let mut shown = image.as_chunks::<3>().0.iter();
        let mut high = 0;
        for (x, y) in (0..160).flat_map(|y| (0..200).map(move |x| (x, y))) {
            let world = frame.depth(x, y).map(|depth| {
                let lens = view.lens();
                let right = (f64::from(x) + 0.5 - lens.cx) / lens.fx;
                let up = (lens.cy - f64::from(y) - 0.5) / lens.fy;
                let ray = lens.basis.forward.add_scaled(lens.basis.right, right);
                camera
                    .eye
                    .add_scaled(ray.add_scaled(lens.basis.up, up), depth)
            });
            high += usize::from(world.is_some_and(|at| at.y > 0.25));
            // On the cube, not merely in front of the eye.
            assert!(world.is_none_or(|at| [at.x, at.y, at.z].iter().all(|at| at.abs() < 1.001)));
            let before = world.map_or_else(|| sky.row(y), |_| frame.pixel(x, y).expect("inside"));
            let once = shade(before, x, y, world, frame.tag(x, y).expect("inside"));
            let expected = [once.b, once.r, once.g].map(|value| 255 - value);
            assert_eq!(shown.next(), Some(&expected), "{x} {y}");
        }
        assert!(high > 100, "{high}");
        images.push(image);
    }
    assert_eq!(images[0], images[1]);

    // The next frame starts without them.
    recorder.begin(&view, &Environment::DEFAULT);
    assert_eq!(recorder.finish().finish().effects.len(), 0);
}

/// An effect that reads the scene sees all of it as drawn, whatever effects ran before it, for
/// every output and on any number of threads; the frame given back is the scene still.
#[test]
fn an_effect_can_read_the_whole_scene() {
    let mirror = Effect::view(|pixel, scene| {
        let size = scene.pixels();
        let (x, y) = (size.width - 1 - pixel.x, size.height - 1 - pixel.y);
        let there = scene.pixel(x, y).expect("inside");
        let seen = scene.depth(x, y).is_some();
        Rgb::new(there.r, pixel.color.g, if seen { 255 } else { there.b })
    });
    let invert = Effect::pixel(|pixel| {
        let color = pixel.color;
        Rgb::new(255 - color.r, 255 - color.g, 255 - color.b)
    });
    let options = CellOptions::new().hold(6);
    for seed in 0..4 {
        let mut recorder = Recorder::new();
        scene(seed, CELLS, [1, 2]).record(&mut recorder);
        let plain = CpuBackend::new().render(&recorder.finish(), &RenderSpec::new().frame());
        let plain = plain.expect("drawn");
        let plain = plain.frame().expect("asked for");
        // Its own finish out of the way: what is compared is the effects.
        recorder.background(Background::Sky);
        recorder.speed_lines(None);
        recorder.grade(None);
        recorder.effect(&invert);
        recorder.effect(&mirror);
        let list = recorder.finish();
        let mut expected = FrameBuffer::for_cells(CELLS);
        let size = expected.pixels();
        for (index, color) in expected.buffers_mut(size).0.iter_mut().enumerate() {
            let at = |index: usize| {
                let width = usize::from(size.width);
                let small = |at: usize| u16::try_from(at).expect("small");
                (small(index % width), small(index / width))
            };
            let count = usize::from(size.width) * usize::from(size.height);
            let ((x, y), (across, down)) = (at(index), at(count - 1 - index));
            let (here, there) = (plain.pixel(x, y), plain.pixel(across, down));
            let (here, there) = (here.expect("inside"), there.expect("inside"));
            let seen = plain.depth(across, down).is_some();
            let blue = if seen { 255 } else { there.b };
            *color = super::frame::pack(Rgb::new(there.r, 255 - here.g, blue));
        }
        let rgb = RenderSpec::new().image(ImagePixelFormat::Rgb8);
        for (threads, spec) in [(1, rgb), (8, rgb), (8, rgb.frame().cells(options))] {
            let threads = threads.try_into().expect("not zero");
            let mut backend = CpuBackend::new().threads(threads).splitting_small_frames();
            for _ in 0..2 {
                let drawn = backend.render(&list, &spec).expect("drawn");
                let image = drawn.image().expect("asked for");
                assert_eq!(bytes(image), bytes(&expected.image_payload()));
                assert_eq!(drawn.frame().is_some(), spec.frame);
                assert!(drawn.frame().is_none_or(|frame| frame == plain));
                if let Some(cells) = drawn.cells() {
                    let shown = painted(|cx| cells.paint(cx, 0, 0));
                    let same = painted(|cx| expected.paint(cx, 0, 0, &PaintOptions::default()));
                    assert_eq!(shown, same);
                }
            }
        }
    }
}

/// The frames after a preview are what they are without it, held colours and kept parts too, and
/// the preview is what the stream's next frame would be.
#[test]
fn a_preview_leaves_no_trace() {
    let spec = RenderSpec::new().cells(CellOptions::new().hold(40)).frame();
    let list = |seed: u64| {
        let mut recorder = Recorder::new();
        scene(seed, CELLS, [1, 2]).record(&mut recorder);
        let list = recorder.finish();
        recorder.begin(list.view().expect("a view"), list.environment());
        recorder.part(&Part::record(|part| record(part, list.draws())));
        recorder.finish()
    };
    let lists = [1, 2, 3].map(list);
    let mut plain = CpuBackend::new();
    let mut glimpsed = CpuBackend::new();
    for (step, shown) in [0, 0, 0, 1, 1, 0, 0, 2, 2, 2].into_iter().enumerate() {
        // Before each frame a glimpse of another scene, and of the frame itself.
        let other = glimpsed.render(&lists[(shown + step % 2 + 1) % 3], &spec.preview());
        other.expect("drawn");
        let ahead = glimpsed
            .render(&lists[shown], &spec.preview())
            .expect("drawn");
        let drawn = [&mut plain, &mut glimpsed]
            .map(|backend| backend.render(&lists[shown], &spec).expect("drawn"));
        for other in [&ahead, &drawn[1]] {
            assert_eq!(drawn[0].cells(), other.cells(), "step {step}");
            assert_eq!(drawn[0].frame(), other.frame(), "step {step}");
        }
        assert_eq!(drawn[0].stats(), drawn[1].stats(), "step {step}");
    }
}

/// Cells made by hand from the pixels are those of [`FrameBuffer::paint_held`] where they are
/// made the same way, for a frame of any density, and see the pixels around them.
#[test]
fn cells_can_be_made_by_hand() {
    let options = PaintOptions::default();
    let mut holds = [ColorHold::new(20), ColorHold::new(20)];
    for seed in 0..3 {
        let mut recorder = Recorder::new();
        scene(seed, CELLS, [1, 2]).record(&mut recorder);
        let drawn = CpuBackend::new().render(&recorder.finish(), &RenderSpec::new().frame());
        let drawn = drawn.expect("drawn");
        let frame = drawn.frame().expect("asked for");
        let [theirs, ours] = &mut holds;
        let expected = painted(|cx| frame.paint_held(cx, 0, 0, &options, theirs));
        let by_hand = painted(|cx| {
            frame.paint_with(cx, 0, 0, CELLS, Some(ours), |cell| {
                let [upper, lower] = [0, 1].map(|y| cell.color(0, y).expect("two pixels"));
                super::frame::half_block(upper.into(), lower.into())
            });
        });
        assert_eq!(by_hand, expected, "seed {seed}");
    }
    let mut frame = FrameBuffer::new();
    let size = Size::new(9, 8);
    let (colors, depths, tags) = frame.buffers_mut(size);
    for index in 0..72_u8 {
        let at = usize::from(index);
        colors[at] = super::frame::pack(Rgb::new(index, 0, 0));
        depths[at] = 1.0 / f64::from(index + 1);
        tags[at] = u32::from(index);
    }
    let mut seen = Vec::new();
    painted(|cx| {
        frame.paint_with(cx, 0, 0, Size::new(3, 2), None, |cell| {
            assert_eq!(cell.density(), [3, 4]);
            assert_eq!((cell.color(3, 0), cell.color(0, 4)), (None, None));
            let [column, row] = cell.cell();
            let first = row * 4 * 9 + column * 3;
            let last = cell.color(2, 3).expect("inside");
            assert_eq!(u16::from(last.r), first + 3 * 9 + 2);
            assert_eq!(cell.tag(0, 0), Some(u32::from(first)));
            let left = cell.depth(-1, 0).map(f64::round);
            assert_eq!(left, (column > 0).then(|| f64::from(first)));
            assert_eq!(cell.tag(0, 4).is_some(), row == 0);
            seen.push(cell.cell());
            (" ", Style::new())
        });
    });
    assert_eq!(seen, [[0, 0], [1, 0], [2, 0], [0, 1], [1, 1], [2, 1]]);
}

/// A tag changes nothing else about a mesh, whatever its shading, its coverage or whether its
/// placement was prepared, and is there exactly where the mesh shows.
#[test]
fn a_mesh_writes_its_tag_where_it_shows() {
    let camera = Camera::new(Vec3::new(3.0, 2.0, 6.0), Vec3::ZERO);
    let view = View::new(&camera, CELLS, 2.0).expect("a view");
    let environment = Environment::DEFAULT;
    let (low, high) = (Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
    let wall = Mesh::cuboid(low, high, Rgb::new(90, 200, 90));
    let round = Mesh::cylinder(low, 1.0, 2.0, 9, Rgb::new(200, 90, 90));
    let round = round.with_material(Material::DEFAULT.shading(Shading::Gouraud));
    let behind = Instance::new(Transform::at(Vec3::new(-1.0, 0.0, -2.0)).affine());
    let mut raster = Rasterizer::new();
    for (mesh, coverage) in [(&wall, 1.0), (&wall, 0.5), (&round, 1.0), (&round, 0.5)] {
        let mut draw = |tags: [u32; 2]| {
            let mut frame = FrameBuffer::new();
            raster.begin(&mut frame, &view, &environment);
            let [front, back] = tags;
            let front = Instance::IDENTITY.tagged(front);
            raster.draw_dithered(&mut frame, &view, &environment, mesh, &front, coverage);
            raster.draw(&mut frame, &view, &environment, &wall, &behind.tagged(back));
            frame
        };
        let (plain, tagged) = (draw([0, 0]), draw([7, u32::MAX]));
        let mut seen = [0; 3];
        for (x, y) in (0..32).flat_map(|y| (0..48).map(move |x| (x, y))) {
            assert_eq!(plain.pixel(x, y), tagged.pixel(x, y));
            assert_eq!(plain.depth(x, y), tagged.depth(x, y));
            assert_eq!(plain.tag(x, y), Some(0));
            match tagged.tag(x, y).expect("inside") {
                0 => {
                    assert_eq!(plain.depth(x, y), None);
                    seen[0] += 1;
                }
                7 => seen[1] += 1,
                tag => {
                    assert_eq!(tag, u32::MAX);
                    seen[2] += 1;
                }
            }
        }
        assert!(seen.iter().all(|&seen| seen > 0), "{seen:?}");
    }
    // Through a prepared placement and its fallback alike.
    let wall = Arc::new(wall);
    let prepared = PreparedMesh::new(Arc::clone(&wall), Affine::IDENTITY);
    for (instance, hit) in [(Instance::IDENTITY, true), (behind, false)] {
        let mut frame = FrameBuffer::new();
        raster.begin(&mut frame, &view, &environment);
        let instance = instance.tagged(5);
        let drawn = prepared.draw_or_fallback(
            &mut raster,
            &mut frame,
            &view,
            &environment,
            &wall,
            &instance,
        );
        assert_eq!(drawn, hit);
        assert_eq!(frame.tag(24, 16), Some(5));
    }
}

/// A scene whose first draws are in parts is the same picture bit for bit, surfaces at one depth
/// included, whether the camera, the parts or only the rest changed since the frame before.
#[test]
fn parts_are_draws_that_come_first() {
    let list = |seed: u64, camera: u64, split: [usize; 2], rest: u64| {
        let mut recorder = Recorder::new();
        scene(camera, CELLS, [1, 2]).record(&mut recorder);
        let look = recorder.finish();
        scene(seed, CELLS, [1, 2]).record(&mut recorder);
        let draws = recorder.finish().draws().to_vec();
        scene(rest, CELLS, [1, 2]).record(&mut recorder);
        let moving = recorder.finish().draws().to_vec();
        let split = split.map(|at| at.min(draws.len()));
        (look, draws, split, moving)
    };
    let mut kept = CpuBackend::new().splitting_small_frames();
    let mut parts: Vec<Part> = Vec::new();
    let mut cut_for = None;
    // Which scene stays, seen from where, and what else is there.
    let frames = [
        (1, 1, 5),
        (1, 1, 6),
        (1, 1, 7),
        (1, 1, 7),
        (1, 2, 7),
        (1, 2, 8),
        (3, 2, 8),
        (3, 2, 9),
        (3, 2, 1),
        (3, 1, 1),
        (1, 1, 1),
        (1, 1, 3),
    ];
    let spec = RenderSpec::new().frame().image(ImagePixelFormat::Rgb8);
    for (seed, camera, rest) in frames {
        let (look, draws, [first, second], moving) = list(seed, camera, [3, 9], rest);
        if cut_for != Some(seed) {
            cut_for = Some(seed);
            let slices = [&draws[..first], &draws[first..second], &draws[second..]];
            parts = slices
                .map(|slice| Part::record(|part| record(part, slice)))
                .to_vec();
        }
        let view = look.view().expect("a view");
        let mut recorder = Recorder::new();
        let mut both = [true, false].map(|in_parts| {
            recorder.begin(view, look.environment());
            if in_parts {
                for part in &parts {
                    recorder.part(part);
                }
            } else {
                for draw in &draws {
                    redraw(&mut recorder, draw);
                }
            }
            for draw in &moving {
                redraw(&mut recorder, draw);
            }
            recorder.light(look.lights());
            recorder.finish()
        });
        let name = (seed, camera, rest);
        assert_eq!(both[0].all_draws().count(), both[1].draws().len());
        both.reverse();
        let whole = CpuBackend::new().render(&both[0], &spec).expect("drawn");
        for list in [&both[1], &both[1]] {
            let shown = kept.render(list, &spec).expect("drawn");
            assert_eq!(shown.frame(), whole.frame(), "{name:?}");
            let images = [&shown, &whole].map(|shown| bytes(shown.image().expect("asked for")));
            assert_eq!(images[0], images[1], "{name:?}");
        }
    }
}

/// The parts of a view that stands still are not drawn again; any change of what they look like
/// is seen.
#[test]
fn parts_seen_again_from_the_same_place_are_kept() {
    let camera = Camera::new(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO);
    let view = View::new(&camera, CELLS, 2.0).expect("a view");
    let (low, high) = (Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
    let cube = MeshRef::new(Mesh::cuboid(low, high, Rgb::new(200, 60, 60)));
    let mut part = Part::record(|part| part.draw(&cube, &Instance::IDENTITY));
    let mut backend = CpuBackend::new();
    let spec = RenderSpec::new().frame();
    let mut recorder = Recorder::new();
    let mut draw = |part: &Part, environment: &Environment| {
        recorder.begin(&view, environment);
        recorder.part(part);
        let drawn = backend.render(&recorder.finish(), &spec).expect("drawn");
        let frame = drawn.frame().expect("asked for");
        (drawn.stats().pixels_written, frame.pixel(24, 16))
    };
    let day = Environment::DEFAULT;
    let first = draw(&part, &day);
    assert!(first.0 > 0);
    draw(&part, &day);
    assert_eq!(draw(&part, &day), (0, first.1));
    // Seen again without being drawn, until something changes.
    let night = Environment {
        ambient: 0.0,
        ..day
    };
    let dark = draw(&part, &night);
    assert!(dark.0 > 0 && dark.1 != first.1);
    let shared = part.clone();
    part.update(|part| part.draw(&cube, &Instance::IDENTITY.tinted(Rgb::new(0, 0, 255))));
    assert!(part.key().id == shared.key().id && part.key() != shared.key());
    draw(&shared, &night);
    draw(&shared, &night);
    let blue = draw(&part, &night);
    assert!(blue.0 > 0 && blue.1 != dark.1);
    assert_eq!(draw(&shared, &night).1, dark.1);
}

/// Record `draws` into `part`.
fn record(part: &mut PartRecorder<'_>, draws: &[Draw]) {
    for draw in draws {
        match draw {
            Draw::Mesh(draw) => part.draw_dithered(&draw.mesh, &draw.instance, draw.coverage),
            Draw::Quad(draw) => {
                part.draw_textured(&draw.quad, &draw.texture, &draw.material, draw.tag);
            }
            Draw::Sprite(sprite) => part.draw_sprite(sprite),
            Draw::Streak(streak) => part.draw_streak(streak),
        }
    }
}

/// Record `draw` into `recorder`.
fn redraw(recorder: &mut Recorder, draw: &Draw) {
    match draw {
        Draw::Mesh(draw) => recorder.draw_dithered(&draw.mesh, &draw.instance, draw.coverage),
        Draw::Quad(draw) => {
            recorder.draw_textured(&draw.quad, &draw.texture, &draw.material, draw.tag);
        }
        Draw::Sprite(sprite) => recorder.draw_sprite(sprite),
        Draw::Streak(streak) => recorder.draw_streak(streak),
    }
}

#[test]
fn many_instances_are_as_many_draws() {
    let camera = Camera::new(Vec3::new(0.0, 3.0, 9.0), Vec3::ZERO);
    let view = View::new(&camera, CELLS, 2.0).expect("a view");
    let cube = Vec3::new(0.5, 0.5, 0.5);
    let cube = MeshRef::new(Mesh::cuboid(-cube, cube, Rgb::WHITE));
    let instances = (0..60_u8).map(|index| {
        let place = f64::from(index);
        let at = Vec3::new(place.mul_add(0.2, -6.0), 0.0, -f64::from(index % 7));
        Instance::new(Transform::at(at).yawed(place).affine())
            .tinted(Rgb::new(index * 4, 200, 255 - index))
            .tagged(u32::from(index))
    });
    let spec = RenderSpec::new().frame();
    let draw = |record: &dyn Fn(&mut Recorder)| {
        let mut recorder = Recorder::new();
        recorder.begin(&view, &Environment::DEFAULT);
        record(&mut recorder);
        let drawn = CpuBackend::new().render(&recorder.finish(), &spec);
        drawn.expect("drawn")
    };
    let many = draw(&|recorder| recorder.draw_many(&cube, instances.clone()));
    let single = draw(&|recorder| {
        for instance in instances.clone() {
            recorder.draw(&cube, &instance);
        }
    });
    assert!(many.stats().pixels_written > 0);
    assert_eq!(
        (many.stats(), many.frame()),
        (single.stats(), single.frame())
    );

    // Without a view there is nothing to draw into.
    let mut recorder = Recorder::new();
    recorder.begin_blank(CELLS, [1, 2], &Environment::DEFAULT);
    recorder.draw_many(&cube, instances);
    assert!(recorder.finish().draws().is_empty());
}

#[test]
fn a_capacity_makes_room_before_the_first_draw() {
    let mut recorder = Recorder::with_capacity(100);
    let mut held = Vec::new();
    for _ in 0..4 {
        recorder.begin_blank(Size::new(4, 2), [1, 2], &Environment::DEFAULT);
        let scene = recorder.finish();
        assert!(scene.draws_capacity() >= 100);
        held.push(scene);
        if held.len() > 2 {
            held.remove(0);
        }
    }
}

/// Meshes that stand still are placed once. It never shows: not in a pixel, not in what was
/// counted, whatever else moves, and they are let go when nobody draws them any more.
#[test]
fn what_stands_still_is_placed_once() {
    let ground = |shading| {
        let mut mesh = Mesh::new();
        let steps = 12_u32;
        for z in 0..=steps {
            for x in 0..=steps {
                let height = libm::sin(f64::from(x * 7 + z * 3));
                let at = Vec3::new(f64::from(x) - 6.0, height, f64::from(z) - 6.0);
                let green = u8::try_from(40 + x * 9 + z).expect("small");
                let color = Rgb::new(90, green, 60);
                mesh.push_vertex_with_normal(at, color, Vec3::new(0.1 * height, 1.0, 0.0));
            }
        }
        for z in 0..steps {
            for x in 0..steps {
                let at = z * (steps + 1) + x;
                assert!(mesh.push_triangle([at, at + steps + 1, at + steps + 2], None));
                assert!(mesh.push_triangle([at, at + steps + 2, at + 1], None));
            }
        }
        mesh.set_material(Material::DEFAULT.shading(shading));
        MeshRef::new(mesh)
    };
    let meshes = [Shading::Flat, Shading::Gouraud, Shading::Unlit].map(ground);
    let mirrored = Transform::at(Vec3::new(5.0, 0.0, -4.0))
        .yawed(0.4)
        .scaled(Vec3::new(-1.0, 0.7, 1.0))
        .affine();
    let part = Part::record(|part| part.draw(&meshes[0], &Instance::new(mirrored).tagged(4)));
    let environment = Environment {
        fog: Fog::Linear {
            start: 5.0,
            end: 40.0,
        },
        ..Environment::DEFAULT
    };
    let mut kept = CpuBackend::new().splitting_small_frames();
    let mut recorder = Recorder::new();
    let spec = RenderSpec::new().frame();
    let cells = Size::new(60, 20);
    for step in 0..12_u32 {
        let t = f64::from(step);
        // Still for a moment, so that the part's pixels are kept as well.
        let turn = if (4..7).contains(&step) { 4.0 } else { t };
        let eye = Vec3::new(8.0 * libm::sin(turn * 0.3), 3.0, 9.0);
        let view = View::new(&Camera::new(eye, Vec3::ZERO), cells, 2.0).expect("a view");
        recorder.begin(&view, &environment);
        recorder.part(&part);
        for (number, mesh) in (1..).zip(&meshes) {
            let tint = (step % 3 == 0).then_some(Rgb::new(120, 200, 250));
            let mut still = Instance::IDENTITY.tagged(number);
            still.tint = tint;
            recorder.draw(mesh, &still);
            let moving = Transform::at(Vec3::new(t - 6.0, f64::from(number), 0.0)).affine();
            recorder.draw(mesh, &Instance::new(moving));
            recorder.draw_dithered(mesh, &Instance::new(mirrored), 0.5);
        }
        let scene = recorder.finish();
        let whole = CpuBackend::new().render(&scene, &spec).expect("drawn");
        let drawn = kept.render(&scene, &spec).expect("drawn");
        assert_eq!(drawn.frame(), whole.frame(), "step {step}");
        if step < 4 {
            assert_eq!(drawn.stats(), whole.stats(), "step {step}");
        }
        let (count, bytes) = kept.standing_meshes();
        assert_eq!(count, if step == 0 { 0 } else { 4 }, "step {step}");
        assert_eq!(bytes > 0, step > 0);
    }
    recorder.begin_blank(cells, [1, 2], &environment);
    let nothing = recorder.finish();
    for _ in 0..=120 {
        kept.render(&nothing, &spec).expect("drawn");
    }
    assert_eq!(kept.standing_meshes(), (0, 0));
}
