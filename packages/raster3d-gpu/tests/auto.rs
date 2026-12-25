//! What draws, as the settings say and as devices come and go. As `conformance.rs`'s tests,
//! these need a software Vulkan driver.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_gpu::policy::{AdapterSelector, Backend, Consumer, Layer, Settings, gpu_request};
use bmux_gpu::{ContextOptions, GpuContext, RetryPolicy, SharedGpu, Unavailable, wgpu};
use bmux_raster3d_gpu::{AutoBackend, GpuBackend, GpuProvider};
use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePixelFormat;
use bmux_tui_components::raster3d::{
    Backend as Wanted, BackendProvider, BackendRequest, CellEncoder, CellEncoding, CellFrame,
    CellOptions, CpuBackend, Dither, DrawnView, Effect, Fallback, FrameBuffer, Output,
    PaintOptions, Palette, Raster3d, Recorder, RenderBackend, RenderError, RenderSpec, SceneList,
    TargetCapabilities, Wait,
};

const LONG: Duration = Duration::from_secs(120);

/// Retries at once, a few times.
const EAGER: RetryPolicy = RetryPolicy {
    first: Duration::ZERO,
    longest: Duration::ZERO,
    attempts: 3,
    stable: Duration::from_secs(3600),
};

fn shared() -> &'static SharedGpu {
    Box::leak(Box::new(SharedGpu::new(EAGER)))
}

fn settings(backend: Backend) -> Settings {
    Settings::default().layer(Layer {
        source: "test".into(),
        backend: Some(backend),
        adapter: Some(AdapterSelector::parse("software")),
        ..Layer::default()
    })
}

fn auto(shared: &'static SharedGpu, backend: Backend) -> AutoBackend {
    AutoBackend::on(shared, &settings(backend), EAGER)
}

fn scene(seed: u64) -> Arc<SceneList> {
    let mut recorder = Recorder::new();
    support::scene(seed, Size::new(40, 16), [1, 2]).record(&mut recorder);
    recorder.finish()
}

const FRAME: RenderSpec = RenderSpec::new().frame();

/// Break the device `shared` has given out.
fn lose(shared: &SharedGpu) {
    let context: GpuContext = shared.current().expect("in use");
    context.device().destroy();
    let started = Instant::now();
    while !context.is_lost() {
        assert!(started.elapsed() < LONG, "never lost");
        let _ = context.device().poll(wgpu::PollType::Poll);
        std::thread::yield_now();
    }
}

#[test]
fn the_cpu_draws_at_once_and_the_gpu_when_it_is_ready() {
    if support::skipped() {
        return;
    }
    let mut backend = auto(shared(), Backend::Gpu);
    let first = backend.render(&scene(1), &FRAME).expect("drawn");
    let reference = CpuBackend::new().render(&scene(1), &FRAME).expect("drawn");
    if !backend.info().gpu {
        assert_eq!(first.frame(), reference.frame());
    }
    assert!(backend.settle(LONG));
    backend.render(&scene(1), &FRAME).expect("drawn");
    let info = backend.info();
    assert!(info.gpu, "{info:?}");
    let report = backend.report();
    assert!(report.adapter.is_some(), "{report}");
    assert_eq!(report.streams[&0].why, "backend = \"gpu\"");
    // Cells whose errors are diffused are the CPU's, and it says why.
    let options = CellOptions::new()
        .paint(PaintOptions {
            palette: Palette::Ansi16,
            quantize: 0,
        })
        .dither(Dither::ErrorDiffusion);
    let cells = RenderSpec::new().cells(options).stream(1);
    let (ours, reference) = (
        backend.render(&scene(2), &cells).expect("drawn"),
        CpuBackend::new().render(&scene(2), &cells).expect("drawn"),
    );
    assert_eq!(ours.cells(), reference.cells());
    let choice = backend.report().streams[&1].clone();
    assert!(
        !choice.gpu && choice.why.contains("error diffusion"),
        "{choice:?}"
    );
    assert!(backend.report().streams[&0].gpu);
}

/// An effect nobody has drawn yet is compiled and checked aside: no frame waits for it.
#[test]
fn a_new_effect_holds_up_no_frame() {
    if support::skipped() {
        return;
    }
    // Off by less than the check minds, which tells who drew.
    let effect = Effect::pixel(|pixel| pixel.color).wgsl(
        "fn $shade(pixel: Pixel) -> vec3<f32> { return abs(pixel.color - 1.0); }",
        [],
    );
    let mut recorder = Recorder::new();
    support::scene(1, Size::new(40, 16), [1, 2]).record(&mut recorder);
    recorder.effect(&effect);
    let scene = recorder.finish();
    let image = RenderSpec::new().image(ImagePixelFormat::Rgba8);
    let reference = CpuBackend::new().render(&scene, &image).expect("drawn");
    for setting in [Backend::Gpu, Backend::Auto] {
        let mut backend = auto(shared(), setting);
        assert!(backend.settle(LONG));
        let first = backend.render(&scene, &image).expect("drawn");
        assert_eq!(first.image(), reference.image(), "{setting:?}");
        assert!(backend.settle(LONG));
        let next = backend.render(&scene, &image).expect("drawn");
        let gpu = backend.report().streams[&0].gpu;
        assert!(gpu || setting == Backend::Auto, "{}", backend.report());
        assert_eq!(next.image() != reference.image(), gpu, "{setting:?}");
    }
}

#[test]
fn the_cpu_setting_never_looks_for_a_gpu() {
    let shared = shared();
    let mut backend = auto(shared, Backend::Cpu);
    assert!(backend.settle(Duration::ZERO));
    backend.render(&scene(1), &FRAME).expect("drawn");
    assert!(!backend.info().gpu);
    assert_eq!(backend.report().why, "backend = \"cpu\"");
    let checked = GpuBackend::checked(shared, &settings(Backend::Cpu));
    assert!(
        matches!(checked, Err(Unavailable::GivenUp(_))),
        "{checked:?}"
    );
    assert_eq!(shared.health(), bmux_gpu::Health::Unused);
}

/// Without being named, a software adapter is not used.
#[test]
fn software_adapters_are_only_used_when_asked_for() {
    let named = settings(Backend::Auto);
    let request = gpu_request(Consumer::Raster3d, &Settings::default()).expect("may use one");
    assert_eq!(request.class, bmux_gpu::policy::GpuClass::Hardware);
    let request = gpu_request(Consumer::Raster3d, &named).expect("may use one");
    assert!(request.adapter.is_some());
}

/// Each kind of view is drawn by both, and the faster keeps it, whichever that is.
#[test]
fn auto_measures_and_keeps_the_faster() {
    if support::skipped() {
        return;
    }
    let mut backend = auto(shared(), Backend::Auto);
    assert!(backend.settle(LONG));
    for (stream, format) in [(3, ImagePixelFormat::Rgba8), (4, ImagePixelFormat::Rgb8)] {
        let spec = RenderSpec::new().image(format).stream(stream);
        backend.render(&scene(3), &spec).expect("drawn");
        assert!(backend.settle(LONG));
        backend.render(&scene(3), &spec).expect("drawn");
        let choice = backend.report().streams[&stream].clone();
        let [cpu, gpu] = choice.times.expect("both were timed");
        assert_eq!(choice.gpu, gpu < cpu.mul_f64(0.9), "{choice:?}");
    }
}

/// A frame on its way when the device goes is drawn all the same, and the GPU comes back.
#[test]
fn a_lost_device_costs_no_frame() {
    if support::skipped() {
        return;
    }
    let shared = shared();
    let mut backend = auto(shared, Backend::Gpu);
    assert!(backend.settle(LONG));
    let tickets: Vec<_> = (0..3)
        .map(|seed| backend.submit(&scene(seed), &FRAME).expect("submitted"))
        .collect();
    lose(shared);
    for (seed, ticket) in (0..3).zip(tickets) {
        let drawn = backend.collect(ticket, Wait::Block).expect("drawn");
        let reference = CpuBackend::new()
            .render(&scene(seed), &FRAME)
            .expect("drawn");
        assert_eq!(drawn.expect("waited").frame(), reference.frame(), "{seed}");
    }
    assert!(!backend.info().gpu && backend.report().adapter.is_none());
    // The next frame looks again.
    backend.render(&scene(0), &FRAME).expect("drawn");
    assert!(backend.settle(LONG));
    backend.render(&scene(0), &FRAME).expect("drawn");
    assert!(backend.info().gpu, "{}", backend.report());
    // Lost again and again, it is given up.
    for _ in 0..3 {
        if shared.current().is_some() {
            lose(shared);
        }
        backend.render(&scene(0), &FRAME).expect("drawn");
        assert!(backend.settle(LONG));
    }
    backend.render(&scene(0), &FRAME).expect("drawn");
    assert!(backend.settle(Duration::ZERO));
    assert!(!backend.info().gpu, "{}", backend.report());
}

/// A renderer that failed its check on an adapter is not used on it.
#[test]
fn a_failed_check_keeps_the_cpu() {
    if support::skipped() {
        return;
    }
    let shared = shared();
    let request = gpu_request(Consumer::Raster3d, &settings(Backend::Gpu)).expect("a GPU");
    let context = shared
        .acquire("raster3d", &request, &ContextOptions::default())
        .expect("a context");
    shared
        .self_check("raster3d", &context, |_| Err("wrong colours".into()))
        .expect_err("failed");
    let checked = GpuBackend::checked(shared, &settings(Backend::Gpu));
    assert!(
        matches!(checked, Err(Unavailable::CheckFailed(_))),
        "{checked:?}"
    );
    let mut backend = auto(shared, Backend::Gpu);
    assert!(backend.settle(LONG));
    backend.render(&scene(1), &FRAME).expect("drawn");
    let report = backend.report();
    assert!(
        !backend.info().gpu && report.why.contains("wrong colours"),
        "{report}"
    );
}

#[test]
fn frames_given_up_and_unknown_ones_are_unknown() {
    if support::skipped() {
        return;
    }
    let mut backend = auto(shared(), Backend::Gpu);
    assert!(backend.settle(LONG));
    let tickets: Vec<_> = (0..9)
        .map(|seed| backend.submit(&scene(seed), &FRAME).expect("submitted"))
        .collect();
    assert_eq!(
        backend.collect(tickets[0], Wait::Block).unwrap_err(),
        RenderError::UnknownTicket
    );
    let drawn = backend.collect(tickets[8], Wait::Block).expect("drawn");
    assert!(drawn.is_some());
    assert_eq!(
        backend.collect(tickets[8], Wait::Poll).unwrap_err(),
        RenderError::UnknownTicket
    );
}

#[test]
fn the_gpu_or_nothing_is_ready_at_once() {
    if support::skipped() {
        return;
    }
    let mut gpu = GpuBackend::checked(shared(), &settings(Backend::Gpu)).expect("a GPU");
    assert!(gpu.render(&scene(1), &FRAME).is_ok());
}

fn request(backend: Wanted, fallback: Fallback, setting: Backend) -> BackendRequest {
    BackendRequest {
        backend,
        settings: settings(setting),
        fallback,
    }
}

#[test]
fn the_provider_gives_what_was_asked_for() {
    if support::skipped() {
        return;
    }
    let shared = shared();
    let provider = GpuProvider::on(shared, EAGER);
    // The CPU, by the program or by the settings: no GPU is looked for.
    for (backend, setting) in [(Wanted::CPU, Backend::Gpu), (Wanted::Auto, Backend::Cpu)] {
        for fallback in [Fallback::Cpu, Fallback::Fail] {
            let request = request(backend.clone(), fallback, setting);
            let provided = provider.provide(&request).expect("always there");
            assert!(!provided.backend.info().gpu, "{provided:?}");
        }
    }
    assert_eq!(shared.health(), bmux_gpu::Health::Unused);
    // The GPU or nothing: ready at once, whether the program or the settings ask.
    for (backend, setting) in [
        (Wanted::Gpu(None), Backend::Cpu),
        (Wanted::Auto, Backend::Gpu),
    ] {
        let request = request(backend, Fallback::Fail, setting);
        let provided = provider.provide(&request).expect("a GPU");
        assert!(provided.backend.info().gpu, "{provided:?}");
    }
    let missing = Some(AdapterSelector::parse("no such adapter").expect("a name"));
    let nothing = request(Wanted::Gpu(missing.clone()), Fallback::Fail, Backend::Auto);
    let refused = provider.provide(&nothing).expect_err("no such adapter");
    assert!(matches!(refused, RenderError::Unsupported(_)), "{refused}");
    // With the CPU to stand in, it draws, whatever becomes of the GPU.
    let standing_in = request(Wanted::Gpu(missing), Fallback::Cpu, Backend::Auto);
    let mut provided = provider.provide(&standing_in).expect("the CPU at least");
    let drawn = provided.backend.render(&scene(1), &FRAME).expect("drawn");
    let reference = CpuBackend::new().render(&scene(1), &FRAME).expect("drawn");
    assert_eq!(drawn.frame(), reference.frame());
    assert!(provided.why.contains("the program asked"), "{provided:?}");
}

/// A raster on the GPU alone, whose frames are `latency` late.
fn raster(shared: &'static SharedGpu, latency: u8, fallback: Fallback) -> Raster3d {
    Raster3d::builder()
        .provider(GpuProvider::on(shared, EAGER))
        .settings(settings(Backend::Gpu))
        .fallback(fallback)
        .output(Output::Cells(CellEncoding::Quadrants))
        .diff_readback(true)
        .frame_latency(latency)
        .build(&TargetCapabilities::TRUE_COLOR)
        .expect("a GPU")
}

fn quadrants(seed: u64) -> impl FnMut([u16; 2]) -> Arc<SceneList> {
    move |density| {
        let mut recorder = Recorder::new();
        support::scene(seed, Size::new(40, 16), density).record(&mut recorder);
        recorder.finish()
    }
}

/// Late frames are the same frames, tags and all, only later.
#[test]
fn a_late_frame_is_whole() {
    if support::skipped() {
        return;
    }
    let shared = shared();
    let mut now = raster(shared, 0, Fallback::Fail);
    // The same scene twice, and then another.
    let expected: Vec<_> = (0..12)
        .map(|frame| {
            let drawn = now.draw(quadrants(frame / 2)).expect("drawn");
            Arc::clone(drawn.cells().expect("asked for"))
        })
        .collect();
    assert_ne!(expected[0], expected[2]);
    for latency in [1, 3] {
        let mut late = raster(shared, latency, Fallback::Fail);
        for frame in 0..12 {
            let drawn = late.draw(quadrants(frame / 2)).expect("drawn");
            let shows = usize::try_from(frame).expect("few");
            let shows = shows.saturating_sub(usize::from(latency));
            assert_eq!(drawn.cells(), Some(&expected[shows]), "{latency}: {frame}");
        }
        let last = late
            .settle()
            .expect("drawn")
            .expect("some are on their way");
        assert_eq!(last.cells(), expected.last());
    }
}

/// Cells on their way as changes when the device goes are drawn all the same, and those of the
/// next device start whole.
#[test]
fn cells_outlive_their_device() {
    if support::skipped() {
        return;
    }
    let shared = shared();
    let mut backend = auto(shared, Backend::Gpu);
    assert!(backend.settle(LONG));
    let options = CellOptions::new().diff_readback(true);
    let spec = RenderSpec::new().frame().cells(options);
    for _ in 0..2 {
        // One is collected, which those on their way build on.
        for seed in [0, 0, 1] {
            let drawn = backend.render(&scene(seed), &spec).expect("drawn");
            assert_own_cells(&drawn, &options);
        }
        assert!(backend.info().gpu, "{}", backend.report());
        let tickets: Vec<_> = (0..3)
            .map(|seed| backend.submit(&scene(seed), &spec).expect("submitted"))
            .collect();
        lose(shared);
        for (seed, ticket) in (0..3).zip(tickets) {
            let drawn = backend.collect(ticket, Wait::Block).expect("drawn");
            let reference = CpuBackend::new()
                .render(&scene(seed), &spec)
                .expect("drawn");
            assert_eq!(drawn.expect("waited").cells(), reference.cells(), "{seed}");
        }
        backend.render(&scene(0), &spec).expect("drawn");
        assert!(backend.settle(LONG));
    }
}

/// `drawn`'s cells are those of its frame.
fn assert_own_cells(drawn: &bmux_tui_components::raster3d::Rendered, options: &CellOptions) {
    let mut frame = FrameBuffer::clone(drawn.frame().expect("asked for"));
    let cells = frame.cells();
    let (colors, _, tags) = frame.buffers_mut(frame.pixels());
    let view = DrawnView {
        colors,
        tags,
        cells,
        samples: [1, 1],
    };
    let mut expected = CellFrame::default();
    CellEncoder::new()
        .encode(&view, options, None, &mut expected)
        .expect("fits");
    assert_eq!(**drawn.cells().expect("asked for"), expected);
}
