//! The city racer's frames on the GPU: as the CPU draws them, and how long both take.
//!
//! The test is as `conformance.rs`'s. The benchmark is ignored by default:
//!
//! ```text
//! BMUX_RASTER3D_GPU=ADAPTER cargo test --release -p bmux_raster3d_gpu --test racer \
//!     bench -- --ignored --nocapture
//! ```
//!
//! `bench_cells` does the same for terminal cells.
//!
//! It drives a race by a script on a fixed clock, by day and by night, and draws the views the
//! game asked for as images again and again: on the CPU on 8 threads and on 16, and on the GPU
//! with a readback and without. Times are what the caller waits for one frame, in ms. Then it
//! says what `AutoBackend` picks on this machine with no settings.

// The tests use part of the core's and the front end's API.
#[allow(dead_code)]
#[path = "../../tui-components/examples/city_racer/game/mod.rs"]
mod game;
#[allow(dead_code)]
#[path = "../../tui-components/examples/city_racer/racer/mod.rs"]
mod racer;
mod support;

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bmux_gpu::policy::Settings;
use bmux_gpu::wgpu;
use bmux_keyboard::csi_u::KeyEventKind;
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_raster3d_gpu::{AutoBackend, GpuBackend, GpuRaster3d, SceneTargets, Wanted};
use bmux_tui::damage::Damage;
use bmux_tui::geometry::Rect;
use bmux_tui::image::ImagePixelFormat;
use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
use bmux_tui::presentation::PresentationState;
use bmux_tui_components::raster3d::{
    BackendInfo, CellEncoding, CellOptions, CpuBackend, RenderBackend, RenderError, RenderSpec,
    Rendered, SceneList, Ticket, Wait,
};
use racer::look::TimeOfDay;
use racer::{Options, Racer};
use support::{context, disagreement};

/// One frame at 30 frames a second, on the fixed clock.
const FRAME: Duration = Duration::from_nanos(33_333_333);

/// The CPU backend, keeping the scenes it is given to draw as images.
#[derive(Debug, Default)]
struct Keeping {
    cpu: CpuBackend,
    kept: Arc<Mutex<Vec<Arc<SceneList>>>>,
}

impl RenderBackend for Keeping {
    fn info(&self) -> BackendInfo {
        self.cpu.info()
    }

    fn supports(&self, spec: &RenderSpec) -> Result<(), RenderError> {
        self.cpu.supports(spec)
    }

    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError> {
        if spec.image.is_some() {
            self.kept.lock().expect("kept").push(Arc::clone(scene));
        }
        self.cpu.submit(scene, spec)
    }

    fn collect(&mut self, ticket: Ticket, wait: Wait) -> Result<Option<Rendered>, RenderError> {
        self.cpu.collect(ticket, wait)
    }
}

/// The keys a scripted driver holds: throttle and brake toward 80% of the racing line's speed,
/// left and right toward a point on it ahead.
fn wanted_keys(racer: &Racer) -> [bool; 4] {
    let world = racer.world();
    let player = world.player();
    let Some(race) = world.race() else {
        return [false; 4];
    };
    let index = race.line.nearest(player.pos, 0, race.line.points.len());
    let steer = game::traffic::pursue(player, race.line.point(index + 7));
    let wanted = race.line.speed(index + 3) * 0.8;
    let speed = player.forward_speed();
    [
        speed < wanted,
        speed > wanted + 3.0,
        steer > 0.08,
        steer < -0.08,
    ]
}

/// The views of a race at `time` on `area`: one every 10 frames of 120, from the start.
fn drive(time: TimeOfDay, area: Rect) -> Vec<Arc<SceneList>> {
    let density = Options::default().pixel_density.expect("some");
    views(time, area, density, |frame| frame % 10 == 0)
}

/// Those of the frames that `wanted` picks of 120, at `density` pixels per cell.
fn views(
    time: TimeOfDay,
    area: Rect,
    density: [u16; 2],
    wanted_frame: impl Fn(u32) -> bool,
) -> Vec<Arc<SceneList>> {
    let keeping = Keeping::default();
    let kept = Arc::clone(&keeping.kept);
    let mut racer = Racer::driving(Options {
        time,
        pixel_density: Some(density),
        ..Options::default()
    });
    racer.draw_with(Box::new(keeping));
    let mut now = Instant::now();
    let _ = racer.start(now);
    let _ = racer.key(
        KeyStroke::simple(KeyCode::Enter),
        KeyEventKind::Release,
        now,
    );
    // Through the countdown.
    for _ in 0..90 {
        now += FRAME;
        let _ = racer.frame(now);
    }
    let mut presentation = PresentationState::new(area);
    presentation
        .set_picture_capabilities(PictureCapabilities::native(NativeProjections::Projective));
    let codes = [KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right];
    let mut held = [false; 4];
    for frame in 1..=120 {
        let wanted = wanted_keys(&racer);
        for (k, code) in codes.into_iter().enumerate() {
            if wanted[k] != held[k] {
                held[k] = wanted[k];
                let kind = if held[k] {
                    KeyEventKind::Press
                } else {
                    KeyEventKind::Release
                };
                let _ = racer.key(KeyStroke::simple(code), kind, now);
            }
        }
        now += FRAME;
        let _ = racer.frame(now);
        if wanted_frame(frame) {
            presentation
                .prepare(Damage::Full, |cx| racer.render(cx, area))
                .expect("a frame");
        }
    }
    let scenes = kept.lock().expect("kept").clone();
    assert!(scenes.len() >= 12, "{}", scenes.len());
    scenes
}

#[test]
fn the_racers_frames_are_the_cpus_within_tolerance() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context).expect("supported");
    let mut wrong = Vec::new();
    for (name, time) in [("drive", TimeOfDay::Day), ("night", TimeOfDay::Night)] {
        let scenes = drive(time, Rect::new(0, 0, 100, 34));
        for (index, scene) in scenes.iter().enumerate().step_by(3) {
            wrong.extend(disagreement(&mut gpu, scene, &format!("{name}-{index}")));
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}

/// What `AutoBackend` says it picks for `scene` with no settings.
fn left_alone(scene: &Arc<SceneList>, spec: &RenderSpec) -> String {
    let mut auto = AutoBackend::new(&Settings::default());
    for _ in 0..2 {
        auto.settle(Duration::from_secs(60));
        auto.render(scene, spec).expect("drawn");
    }
    auto.settle(Duration::from_secs(60));
    auto.report().to_string()
}

fn summary(mut times: Vec<Duration>) -> String {
    times.sort_unstable();
    let ms = |at: usize| times.get(at).map_or(0.0, |time| time.as_secs_f64() * 1e3);
    format!("min {:7.2}  median {:7.2}", ms(0), ms(times.len() / 2))
}

/// As [`timed`] once, at 30 frames a second: the CPU's threads and the GPU rest between frames, and
/// slow their clocks, as with a view that is shown.
fn paced(scenes: &[Arc<SceneList>], mut frame: impl FnMut(&Arc<SceneList>)) -> Vec<Duration> {
    let mut next = Instant::now();
    for scene in &scenes[..1] {
        frame(scene);
    }
    scenes
        .iter()
        .map(|scene| {
            next = (next + FRAME).max(Instant::now());
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
            let started = Instant::now();
            frame(scene);
            started.elapsed()
        })
        .collect()
}

/// The time of each frame of `rounds` over `scenes`, after one unmeasured.
fn timed(
    scenes: &[Arc<SceneList>],
    rounds: usize,
    mut frame: impl FnMut(&Arc<SceneList>),
) -> Vec<Duration> {
    for scene in scenes {
        frame(scene);
    }
    (0..rounds)
        .flat_map(|_| scenes)
        .map(|scene| {
            let started = Instant::now();
            frame(scene);
            started.elapsed()
        })
        .collect()
}

#[test]
#[ignore = "a benchmark"]
fn bench() {
    let Some(context) = context() else { return };
    let spec = RenderSpec::new().image(ImagePixelFormat::Rgba8);
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("load {}", load.trim());
    for (name, area) in [("1.5M", (200, 60)), ("4K", (480, 135))] {
        for (time_name, time) in [("drive", TimeOfDay::Day), ("night", TimeOfDay::Night)] {
            let scenes = drive(time, Rect::new(0, 0, area.0, area.1));
            let size = scenes[0].pixels();
            println!("{name} {time_name}: {} x {}", size.width, size.height);
            for threads in [8, 16] {
                let mut cpu = CpuBackend::new().threads(NonZeroUsize::new(threads).expect("some"));
                let times = timed(&scenes, 3, |scene| {
                    cpu.render(scene, &spec).expect("drawn");
                });
                println!("  cpu, {threads:2} threads       {}", summary(times));
                let times = paced(&scenes, |scene| {
                    cpu.render(scene, &spec).expect("drawn");
                });
                println!("    30 a second         {}", summary(times));
            }
            let mut gpu = GpuBackend::new(&context).expect("supported");
            let times = timed(&scenes, 3, |scene| {
                gpu.render(scene, &spec).expect("drawn");
            });
            println!("  gpu, read back        {}", summary(times));
            let times = paced(&scenes, |scene| {
                gpu.render(scene, &spec).expect("drawn");
            });
            println!("    30 a second         {}", summary(times));
            let mut renderer = GpuRaster3d::new(&context).expect("supported");
            let mut targets = SceneTargets::new(&context);
            let (mut on_gpu, mut recording) = (Vec::new(), Vec::new());
            let times = timed(&scenes, 3, |scene| {
                let started = Instant::now();
                let mut encoder = context
                    .device()
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                let wanted = Wanted {
                    scene: false,
                    shown: true,
                };
                renderer
                    .render_into(&mut encoder, scene, &mut targets, wanted)
                    .expect("drawn");
                let submission = context.queue().submit([encoder.finish()]);
                renderer.submitted(&submission);
                recording.push(started.elapsed());
                context
                    .device()
                    .poll(wgpu::PollType::Wait {
                        submission_index: Some(submission),
                        timeout: Some(Duration::from_secs(10)),
                    })
                    .expect("drawn");
                on_gpu.extend(renderer.gpu_time());
            });
            println!("  gpu, left there       {}", summary(times));
            println!("    of it the caller    {}", summary(recording));
            println!("    GPU timestamps      {}", summary(on_gpu));
            println!("  by default: {}", left_alone(&scenes[0], &spec));
        }
    }
}

/// How long cells take: every encoding by day and by night with 1, 4 and 8 samples to a pixel, 12
/// frames in a row, as a moving view changes, at 30 a second. A row each:
///
/// `cells time encoding samples | CPU on 8 threads | GPU, read whole | GPU, changes read | GPU, a
/// frame late | share of the bytes the changes are`, with min/median ms.
#[test]
#[ignore = "a benchmark"]
fn bench_cells() {
    let Some(context) = context() else { return };
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("load {}", load.trim());
    for area in [(40, 12), (80, 24), (200, 60), (400, 120)] {
        for (name, time) in [("day", TimeOfDay::Day), ("night", TimeOfDay::Night)] {
            for encoding in CellEncoding::ALL {
                let area = Rect::new(0, 0, area.0, area.1);
                let scenes = views(time, area, encoding.density(), |frame| frame > 108);
                for samples in [[1, 1], [2, 2], [2, 4]] {
                    let options = CellOptions::new().encoding(encoding);
                    let whole = RenderSpec::new().cells(options).samples(samples);
                    let changes = whole.cells(options.diff_readback(true));
                    let mut cpu = CpuBackend::new().threads(NonZeroUsize::new(8).expect("some"));
                    let on_cpu = paced(&scenes, |scene| {
                        cpu.render(scene, &whole).expect("drawn");
                    });
                    let mut gpu = GpuBackend::new(&context).expect("supported");
                    let read_whole = paced(&scenes, |scene| {
                        gpu.render(scene, &whole).expect("drawn");
                    });
                    let whole_bytes = gpu.cell_bytes_read();
                    let read_changes = paced(&scenes, |scene| {
                        gpu.render(scene, &changes).expect("drawn");
                    });
                    let bytes = gpu.cell_bytes_read() - whole_bytes;
                    let mut before = None;
                    let late = paced(&scenes, |scene| {
                        let next = gpu.submit(scene, &changes).expect("drawn");
                        if let Some(ticket) = before.replace(next) {
                            gpu.collect(ticket, Wait::Block).expect("drawn");
                        }
                    });
                    println!(
                        "{}x{} {name} {} {} | {} | {} | {} | {} | {}%",
                        area.width,
                        area.height,
                        encoding.name(),
                        samples[0] * samples[1],
                        short(on_cpu),
                        short(read_whole),
                        short(read_changes),
                        short(late),
                        bytes * 100 / whole_bytes,
                    );
                    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
                    println!("  by default: {}", left_alone(&scenes[0], &whole));
                    println!("  load {}", load.trim());
                }
            }
        }
    }
}

fn short(mut times: Vec<Duration>) -> String {
    times.sort_unstable();
    let ms = |at: usize| times.get(at).map_or(0.0, |time| time.as_secs_f64() * 1e3);
    format!("{:.2}/{:.2}", ms(0), ms(times.len() / 2))
}
