//! Views in a window that shares its GPU: textures it samples itself, over the CPU's cells.
//!
//! These need a software Vulkan driver (lavapipe), or the adapter `BMUX_RASTER3D_GPU` names;
//! `BMUX_GPU_TESTS=off` skips them.

#![cfg(feature = "gpu")]

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bmux_gpu::policy::{AdapterSelector, GpuClass, Layer, Settings};
use bmux_gpu::{ContextOptions, GpuContext, ReadbackRing, SharedGpu, SharedTexture, wgpu};
use bmux_raster3d::{
    Backend, Camera, DisplayCapabilities, Environment, FrameBuffer, Instance, Mesh, MeshRef,
    Raster3d, Raster3dBuilder, Report, Rgb, Shown, Vec3,
};
use bmux_raster3d_gpu::compare::compare;
use bmux_tui::buffer::Buffer;
use bmux_tui::capabilities::TerminalGraphics;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::gpu_layer::{GpuContextToken, PreparedLayer};
use bmux_tui::image::{ImageContribution, ImagePayload, ImagePixelFormat};
use bmux_tui::native_picture::PictureCapabilities;
use bmux_tui::paint::PaintCx;

const SCREEN: Rect = Rect::new(0, 0, 50, 14);
const SEATS: [Rect; 2] = [Rect::new(1, 1, 24, 10), Rect::new(26, 1, 20, 12)];
const LONG: Duration = Duration::from_secs(60);
const CELL: [u16; 2] = [8, 16];
const LAYER: &str = "a texture the window samples itself";

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// The tests share the process's GPU, and one of them loses it.
fn alone() -> Option<MutexGuard<'static, ()>> {
    static ONE: Mutex<()> = Mutex::new(());
    if variable("BMUX_GPU_TESTS").is_some_and(|value| value == "off") {
        return None;
    }
    Some(ONE.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Settings that name the adapter to test on, so that no other is opened.
fn settings() -> Settings {
    let adapter = variable("BMUX_RASTER3D_GPU").unwrap_or_else(|| "software".to_owned());
    Settings::default().layer(Layer {
        source: "test".to_owned(),
        adapter: Some(AdapterSelector::parse(&adapter)),
        ..Layer::default()
    })
}

/// The process's GPU, as a window's renderer asks for it.
fn window_gpu() -> GpuContext {
    let shared = SharedGpu::process();
    let request = settings().adapter_request(GpuClass::Any);
    let acquire = || {
        shared.reset();
        shared.acquire("test window", &request, &ContextOptions::default())
    };
    // The first may only notice that another test lost the last one.
    acquire()
        .or_else(|_| acquire())
        .expect("these tests need a software Vulkan driver (lavapipe); BMUX_GPU_TESTS=off skips")
}

fn token(context: &GpuContext) -> GpuContextToken {
    GpuContextToken::new(context.id().get())
}

fn builder() -> Raster3dBuilder {
    Raster3d::builder().settings(settings()).key("seat")
}

/// What a frame of the window holds.
struct Presented {
    buffer: Buffer,
    images: Vec<ImageContribution>,
    layers: Vec<PreparedLayer>,
    shown: Vec<Shown>,
}

/// Frame `step`, two views of one world, in a window sharing the context `gpu` names.
fn present(raster: &mut Raster3d, gpu: Option<GpuContextToken>, step: u32) -> Presented {
    let (low, high) = (Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
    let cube = MeshRef::new(Mesh::cuboid(low, high, Rgb::new(200, 80, 40)));
    let display = DisplayCapabilities::TRUE_COLOR.graphics(TerminalGraphics {
        presenter: true,
        cell: Some(CELL),
        ..TerminalGraphics::default()
    });
    let mut buffer = Buffer::empty(SCREEN);
    let mut frame = Frame::new(&mut buffer);
    frame.set_picture_capabilities(
        PictureCapabilities::CELLS_ONLY
            .with_display(Some(display))
            .with_shared_gpu(gpu),
    );
    let shown = {
        let cx = &mut PaintCx::new(&mut frame);
        let shown = raster.views(cx, |views| {
            for (seat, area) in (0_u32..).zip(SEATS) {
                let eye = Vec3::new(f64::from(step + 3 * seat).mul_add(0.4, 2.0), 3.0, 5.0);
                let camera = Camera::new(eye, Vec3::ZERO);
                views.add(area, &camera, &Environment::DEFAULT, |scene, _cx| {
                    scene.draw(&cube, &Instance::IDENTITY.tagged(seat + 1));
                });
            }
        });
        let shown = shown.expect("drawn");
        shown[0].cover(cx, [Rect::new(3, 2, 6, 1)]);
        shown
    };
    let (images, layers) = (frame.images().to_vec(), frame.gpu_layers());
    drop(frame);
    Presented {
        buffer,
        images,
        layers,
        shown,
    }
}

/// Have `raster` ready to draw on `gpu`. Until it is, the window is sent pixels.
fn prepare(raster: &mut Raster3d, gpu: &GpuContext) {
    let frame = present(raster, Some(token(gpu)), 0);
    assert!(frame.layers.is_empty() && frame.images.len() == SEATS.len());
    let report = raster.report().expect("drawn");
    assert!(
        about_images(&report).1.contains("being prepared"),
        "{report}"
    );
    assert!(raster.settle(LONG));
}

/// `width` x `height` RGBA pixels as a frame of colours alone.
fn pixels([width, height]: [u32; 2], bytes: &[u8]) -> FrameBuffer {
    let side = |side: u32| u16::try_from(side).expect("a view's");
    let mut frame = FrameBuffer::new();
    let (colors, _, _) = frame.buffers_mut(Size::new(side(width), side(height)));
    for (color, pixel) in colors.iter_mut().zip(bytes.as_chunks().0) {
        *color = u32::from_le_bytes(*pixel);
    }
    frame
}

/// What is in a texture now.
fn read(context: &GpuContext, shared: &SharedTexture) -> FrameBuffer {
    let mut encoder = context
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let mut ring = ReadbackRing::<1>::new(context, "test");
    let ticket = ring
        .copy_texture(&mut encoder, &shared.texture)
        .expect("free");
    let submission = context.queue().submit([encoder.finish()]);
    ring.submitted(&ticket, submission);
    let bytes = ring
        .wait(ticket, Duration::from_secs(60), |read| read.to_vec())
        .expect("read");
    pixels([shared.texture.width(), shared.texture.height()], &bytes)
}

fn source(layer: &PreparedLayer) -> &SharedTexture {
    layer.source().downcast_ref().expect("the agreed type")
}

fn image(shown: &Shown) -> FrameBuffer {
    let Some(ImagePayload::Pixels {
        bytes,
        width,
        height,
        format: ImagePixelFormat::Rgba8,
    }) = shown.image()
    else {
        panic!("an image: {:?}", shown.image());
    };
    pixels([*width, *height], bytes)
}

/// What was chosen for images, and why nothing better.
fn about_images(report: &Report) -> (String, String) {
    let choice = report.choice("image").expect("decided");
    let why = choice.rejected.first();
    (
        choice.chosen.clone(),
        why.map(ToString::to_string).unwrap_or_default(),
    )
}

/// The texture shows what the CPU's image does, the cells under it are the CPU's to the bit,
/// and a texture somebody holds stays as it is.
#[test]
fn a_window_samples_what_the_cpu_would_show() {
    let Some(_alone) = alone() else { return };
    let gpu = window_gpu();
    let mut raster = builder().build().expect("valid");
    let cpu = || builder().backend(Backend::CPU);
    let mut images = cpu().density(CELL).build().expect("valid");
    let mut cells = cpu()
        .output(bmux_raster3d::Output::AutoCells)
        .build()
        .expect("valid");
    let mut held: Vec<(PreparedLayer, FrameBuffer)> = Vec::new();
    prepare(&mut raster, &gpu);
    for step in 0..6 {
        let frame = present(&mut raster, Some(token(&gpu)), step);
        let expected = present(&mut images, None, step);
        assert_eq!(expected.images.len(), SEATS.len());
        assert!(expected.layers.is_empty());
        assert!(frame.images.is_empty(), "no pixel is sent: {step}");
        assert_eq!(frame.layers.len(), SEATS.len());
        for (seat, layer) in frame.layers.iter().enumerate() {
            assert_eq!(layer.context(), token(&gpu));
            assert_eq!(layer.key().as_str(), format!("seat-{seat}"));
            assert_eq!(source(layer).generation, layer.generation());
            let picture = read(&gpu, source(layer));
            let reference = image(&expected.shown[seat]);
            compare(&reference, &picture, |_, _| ())
                .and_then(|difference| difference.verdict())
                .unwrap_or_else(|error| panic!("step {step}, seat {seat}: {error}"));
            held.push((layer.clone(), picture));
        }
        // What was painted over the first view lies above its texture.
        let covered = Rect::new(3, 2, 6, 1);
        let visible = frame.layers[0].visible();
        assert!(!visible.is_empty());
        for part in visible {
            assert!(part.intersection(covered).is_empty(), "{part:?}");
        }
        let expected = present(&mut cells, None, step);
        assert_eq!(frame.buffer, expected.buffer, "step {step}");
        for (shown, seat) in frame.shown.iter().zip(1_u32..) {
            assert!(shown.image().is_none());
            let middle = shown.area().size();
            let tags = shown.tags(middle.width / 2, middle.height / 2);
            assert_eq!(tags, Some([seat, seat]), "what a pointer hits");
        }
        // Let the oldest go, as a window does whose GPU is done with it.
        if held.len() > 2 * SEATS.len() {
            held.drain(..SEATS.len());
        }
        for (layer, before) in &held {
            assert_eq!(&read(&gpu, source(layer)), before, "drawn into while held");
        }
    }
    let report = raster.report().expect("drawn");
    assert_eq!(about_images(&report).0, LAYER, "{report}");
    let why = &report.choice("backend").expect("a backend").why;
    assert!(
        why.contains("window's GPU"),
        "no program asked for the CPU: {report}"
    );
}

/// Without the GPU there are images instead, the report says why, and a new device is taken up.
#[test]
fn a_lost_or_unknown_gpu_is_done_without() {
    let Some(_alone) = alone() else { return };
    let gpu = window_gpu();
    let mut raster = builder().build().expect("valid");
    let instead = |raster: &mut Raster3d, token, why: &str| {
        present(raster, Some(token), 1);
        assert!(raster.settle(LONG));
        let frame = present(raster, Some(token), 1);
        assert!(frame.layers.is_empty());
        assert_eq!(frame.images.len(), SEATS.len(), "sent to the window");
        for shown in &frame.shown {
            assert!(shown.image().is_some() && shown.cells().is_some());
        }
        let report = raster.report().expect("drawn");
        let (chosen, rejected) = about_images(&report);
        assert_ne!(chosen, LAYER);
        assert!(rejected.contains(why), "{report}");
    };
    let layers = |raster: &mut Raster3d, gpu: &GpuContext| {
        prepare(raster, gpu);
        let frame = present(raster, Some(token(gpu)), 1);
        let report = raster.report().expect("drawn");
        assert_eq!(frame.layers.len(), SEATS.len(), "{report}");
        assert!(frame.images.is_empty());
    };
    let unknown = GpuContextToken::new(u64::MAX);
    instead(&mut raster, unknown, "not this process's");
    layers(&mut raster, &gpu);
    gpu.abandon("the test takes it away");
    // Noticed while drawing, and by a view that begins only now.
    instead(&mut raster, token(&gpu), "the test takes it away");
    let mut late = builder().build().expect("valid");
    instead(&mut late, token(&gpu), "was lost");
    let next = window_gpu();
    assert_ne!(token(&next), token(&gpu));
    layers(&mut raster, &next);
    layers(&mut late, &next);
}

/// Told that nobody looks under them, textures come alone; without the GPU there are cells.
#[test]
fn cells_nobody_sees_are_not_drawn() {
    let Some(_alone) = alone() else { return };
    let gpu = window_gpu();
    let mut full = builder().build().expect("valid");
    let mut bare = builder()
        .cells_under_textures(false)
        .build()
        .expect("valid");
    prepare(&mut full, &gpu);
    prepare(&mut bare, &gpu);
    let [expected, frame] =
        [&mut full, &mut bare].map(|raster| present(raster, Some(token(&gpu)), 2));
    assert_eq!(frame.layers.len(), SEATS.len());
    for (ours, theirs) in frame.layers.iter().zip(&expected.layers) {
        assert_eq!(read(&gpu, source(ours)), read(&gpu, source(theirs)));
        assert_eq!(ours.visible(), theirs.visible());
    }
    assert_eq!(frame.buffer, Buffer::empty(SCREEN));
    assert!(frame.shown.iter().all(|shown| shown.cells().is_none()));
    gpu.abandon("the test takes it away");
    let [expected, frame] =
        [&mut full, &mut bare].map(|raster| present(raster, Some(token(&gpu)), 3));
    assert!(frame.layers.is_empty() && frame.images.len() == SEATS.len());
    assert_eq!(frame.buffer, expected.buffer);
    assert_ne!(frame.buffer, Buffer::empty(SCREEN));
}

/// A preview is shown as any frame, and those after it are what they would be without it.
#[test]
fn a_preview_leaves_no_trace_in_a_window() {
    let Some(_alone) = alone() else { return };
    let gpu = window_gpu();
    let [mut plain, mut previewed] = [(); 2].map(|()| {
        let mut raster = builder().hold(6).build().expect("valid");
        prepare(&mut raster, &gpu);
        raster
    });
    let textures = |frame: &Presented| -> Vec<_> {
        let layers = frame.layers.iter();
        layers.map(|layer| read(&gpu, source(layer))).collect()
    };
    for step in 1..5 {
        let expected = present(&mut plain, Some(token(&gpu)), step);
        let frame = present(&mut previewed, Some(token(&gpu)), step);
        assert_eq!(frame.buffer, expected.buffer, "step {step}");
        let shown = textures(&frame);
        assert!(!shown.is_empty() && shown == textures(&expected));
        previewed.preview();
        let between = present(&mut previewed, Some(token(&gpu)), step + 20);
        let there = textures(&between);
        assert_eq!(there.len(), SEATS.len());
        assert_ne!(there, shown, "of another moment");
        assert_eq!(textures(&frame), shown, "still shown");
    }
}

/// A window on another adapter than the settings let draw scenes is sent pixels.
#[test]
fn an_adapter_that_may_not_draw_scenes_does_not() {
    let Some(_alone) = alone() else { return };
    let gpu = window_gpu();
    let named = Settings::default().layer(Layer {
        source: "test".to_owned(),
        adapter: Some(AdapterSelector::parse("no such adapter")),
        ..Layer::default()
    });
    let mut raster = builder().settings(named).build().expect("valid");
    prepare(&mut raster, &gpu);
    let frame = present(&mut raster, Some(token(&gpu)), 1);
    assert!(frame.layers.is_empty() && frame.images.len() == SEATS.len());
    let why = about_images(&raster.report().expect("drawn")).1;
    assert!(why.contains("may not draw scenes"), "{why}");
}
