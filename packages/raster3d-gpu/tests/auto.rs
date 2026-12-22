//! What draws, as the settings say and as devices come and go. As `conformance.rs`'s tests,
//! these need a software Vulkan driver.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_gpu::policy::{AdapterSelector, Backend, Consumer, Layer, Settings, gpu_request};
use bmux_gpu::{ContextOptions, GpuContext, RetryPolicy, SharedGpu, Unavailable, wgpu};
use bmux_raster3d_gpu::{AutoBackend, GpuBackend};
use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePixelFormat;
use bmux_tui_components::raster3d::{
    CellOptions, CpuBackend, Recorder, RenderBackend, RenderError, RenderSpec, SceneList, Wait,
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
    // Cells are the CPU's, bit for bit.
    let cells = RenderSpec::new().cells(CellOptions::new()).stream(1);
    let (ours, reference) = (
        backend.render(&scene(2), &cells).expect("drawn"),
        CpuBackend::new().render(&scene(2), &cells).expect("drawn"),
    );
    assert_eq!(ours.cells(), reference.cells());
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
