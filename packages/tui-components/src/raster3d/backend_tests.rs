//! Tests of recorded scenes drawn by the CPU backend: its outputs against what
//! `FrameBuffer` paints and shows, the finish, tickets, and buffers used again.

use std::sync::Arc;

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui::paint::PaintCx;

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
