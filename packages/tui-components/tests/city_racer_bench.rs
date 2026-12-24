//! The city racer's frame benchmark for `scripts/perf-render.py` (bench `racer`): a fixed seed,
//! a scripted driver and a fixed clock, so every run draws the same frames. Ignored by default:
//!
//! ```text
//! cargo test --release -p bmux_tui_components \
//!     --features bar-chart,dialog,menu,plane,progress-bar,raster3d,sparkline \
//!     --test city_racer_bench \
//!     racer_metrics -- --ignored --nocapture
//! ```
//!
//! Each scenario drives a race (5 rivals, 40 traffic cars) at speed behind the chase camera at
//! 200 x 60 cells, 30 warm-up frames and 120 measured at 30 frames a second, and reports per
//! frame the `step` phase (the simulation steps due: `Racer::frame`) and the `draw` phase
//! (rendering the 3D view, painting its cells, the HUD and minimap, and the terminal's diff and
//! output), with the bytes written:
//!
//! - `racer/drive`: the default options (true colour, quantized to 4);
//! - `racer/drive-dithered`: the 256-colour palette dithered in motion too;
//! - `racer/drive-pixels`: frames prepared for a presenter that draws pictures, so the view is
//!   also drawn at 8 x 16 pixels per cell and staged as an image (no terminal output);
//! - `racer/night-pixels`: the same at night, with point lights and lit windows.
//!
//! See docs/development/raster3d-and-city-racer.md (R5).

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

// The benchmark uses part of the core's and the front end's API.
#[allow(dead_code)]
#[path = "../examples/city_racer/game/mod.rs"]
mod game;
#[allow(dead_code)]
#[path = "../examples/city_racer/racer/mod.rs"]
mod racer;

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use bmux_bench::metrics::{PhaseRecorder, Probe, Report, Scenario};
use bmux_keyboard::csi_u::KeyEventKind;
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::damage::Damage;
use bmux_tui::geometry::Rect;
use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
use bmux_tui::presentation::PresentationState;
use bmux_tui::terminal::Terminal;
use bmux_tui_components::raster3d::{CpuBackend, Palette};

use racer::look::TimeOfDay;
use racer::{Options, Racer};

// Allocations are counted in this test binary: the metrics report them per frame.
#[global_allocator]
static ALLOCATOR: bmux_bench::allocations::CountingAllocator =
    bmux_bench::allocations::CountingAllocator;

const AREA: Rect = Rect::new(0, 0, 200, 60);
/// Frames before a scenario's metrics are taken (scripts/perf-render.py assumes 30).
const WARMUP: usize = 30;
const FRAMES: usize = 150;
/// One frame at 30 frames a second, on the fixed clock.
const FRAME: Duration = Duration::from_nanos(33_333_333);

/// How a scenario's frames reach their presenter.
#[derive(Clone, Copy)]
enum Presenter {
    /// A terminal, cells only.
    Terminal,
    /// A presenter that draws pictures: the view is also staged as an image.
    Pixels,
}

const SCENARIOS: [(&str, Presenter); 4] = [
    ("racer/drive", Presenter::Terminal),
    ("racer/drive-dithered", Presenter::Terminal),
    ("racer/drive-pixels", Presenter::Pixels),
    ("racer/night-pixels", Presenter::Pixels),
];

fn options(name: &str) -> Options {
    match name {
        "racer/drive-dithered" => Options {
            palette: Palette::Xterm256 { dither: true },
            dither_in_motion: true,
            ..Options::default()
        },
        "racer/night-pixels" => Options {
            time: TimeOfDay::Night,
            ..Options::default()
        },
        _ => Options::default(),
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
    let target = race.line.point(index + 7);
    let steer = game::traffic::pursue(player, target);
    let wanted = race.line.speed(index + 3) * 0.8;
    let speed = player.forward_speed();
    [
        speed < wanted,
        speed > wanted + 3.0,
        steer > 0.08,
        steer < -0.08,
    ]
}

struct Run {
    step: PhaseRecorder,
    draw: PhaseRecorder,
    draw_times: Vec<Duration>,
    bytes_out: usize,
    measured: u64,
    live_growth: i64,
}

/// Drive `name` once, drawing on at most `threads` threads (as many as it likes, if unset).
fn run_once(name: &str, presenter: Presenter, threads: Option<NonZeroUsize>) -> Run {
    let probe = Probe::new();
    let mut racer = Racer::driving(options(name));
    if let Some(threads) = threads {
        racer.draw_with(Box::new(CpuBackend::new().threads(threads)));
    }
    let mut now = Instant::now();
    let _ = racer.start(now);
    // A terminal that reports releases (kitty's protocol): the Enter that started the race.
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
    let mut terminal = Terminal::new(Vec::new(), AREA);
    let mut presentation = PresentationState::new(AREA);
    presentation
        .set_picture_capabilities(PictureCapabilities::native(NativeProjections::Projective));
    let codes = [KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right];
    let mut held = [false; 4];
    let (mut step, mut draw) = (PhaseRecorder::default(), PhaseRecorder::default());
    let mut draw_times = Vec::new();
    let (mut bytes_out, mut measured, mut live_after_warmup) = (0, 0, 0);
    for frame in 0..FRAMES {
        if frame == WARMUP {
            live_after_warmup = bmux_bench::allocations::live_bytes();
        }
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
        let ((), stepped) = probe.measure(|| {
            let _ = racer.frame(now);
        });
        terminal.writer_mut().clear();
        let started = Instant::now();
        let (written, drawn) = probe.measure(|| match presenter {
            Presenter::Terminal => {
                terminal.draw(|cx| racer.render(cx, AREA)).expect("draw");
                terminal.writer().len()
            }
            Presenter::Pixels => {
                let prepared = presentation
                    .prepare(Damage::Full, |cx| racer.render(cx, AREA))
                    .expect("a frame");
                assert_ne!(prepared.image_scene().placements().len(), 0);
                0
            }
        });
        let draw_time = started.elapsed();
        if frame < WARMUP {
            continue;
        }
        measured += 1;
        bytes_out += written;
        step.record(stepped);
        draw.record(drawn);
        draw_times.push(draw_time);
    }
    let live_growth = i64::try_from(bmux_bench::allocations::live_bytes()).unwrap_or(i64::MAX)
        - i64::try_from(live_after_warmup).unwrap_or(i64::MAX);
    Run {
        step,
        draw,
        draw_times,
        bytes_out,
        measured,
        live_growth,
    }
}

fn measure(name: &str, presenter: Presenter) -> Option<Scenario> {
    if !bmux_bench::metrics::selected(name) {
        return None;
    }
    // The probe counts this thread's instructions: all of them only if it draws alone.
    let mut run = run_once(name, presenter, Some(NonZeroUsize::MIN));
    for _ in 1..bmux_bench::metrics::repeats() {
        let repeat = run_once(name, presenter, Some(NonZeroUsize::MIN));
        assert_eq!(
            run.bytes_out, repeat.bytes_out,
            "{name}: bytes written differ between repeats"
        );
        run.step
            .fold_repeat(&repeat.step)
            .unwrap_or_else(|error| panic!("{name} step: {error}"));
        run.draw
            .fold_repeat(&repeat.draw)
            .unwrap_or_else(|error| panic!("{name} draw: {error}"));
    }
    Some(Scenario {
        name: name.to_owned(),
        frames: run.measured,
        phases: BTreeMap::from([
            ("step".to_owned(), run.step.finish()),
            ("draw".to_owned(), run.draw.finish()),
        ]),
        output_bytes_per_frame: u64::try_from(run.bytes_out).unwrap_or(u64::MAX)
            / run.measured.max(1),
        live_growth_bytes: run.live_growth,
    })
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn racer_metrics() {
    let report = Report {
        scenarios: SCENARIOS
            .iter()
            .filter_map(|(name, presenter)| measure(name, *presenter))
            .collect(),
    };
    for scenario in &report.scenarios {
        println!(
            "{}: step {:?}, draw {:?} per frame, {} bytes out, live growth {} bytes",
            scenario.name,
            scenario.phases["step"],
            scenario.phases["draw"],
            scenario.output_bytes_per_frame,
            scenario.live_growth_bytes
        );
    }
    report.write_and_check();
}

/// Wall time per frame of each scenario's draw, for comparing builds and SIMD levels on one
/// machine (`scripts/bench-kernels.sh`): the metrics above count one thread's instructions, which
/// says nothing about how fast they run or what other threads do.
#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn racer_times() {
    println!("| scenario | tier | min ms/frame | median ms/frame | p99 ms/frame |");
    println!("| --- | --- | ---: | ---: | ---: |");
    for (name, presenter) in SCENARIOS {
        if bmux_bench::metrics::selected(name) {
            let [min, median, p99] = times(name, presenter, None);
            let tier = bmux_cpu_dispatch::tier_name();
            println!("| {name} | {tier} | {min:.2} | {median:.2} | {p99:.2} |");
        }
    }
}

/// Wall time per frame of each scenario's draw by the number of threads drawing it.
#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn racer_threads() {
    println!("| scenario | threads | min ms/frame | median ms/frame | p99 ms/frame |");
    println!("| --- | ---: | ---: | ---: | ---: |");
    for (name, presenter) in SCENARIOS {
        if !bmux_bench::metrics::selected(name) {
            continue;
        }
        for threads in [1, 2, 4, 6, 8, 12, 16] {
            let [min, median, p99] = times(name, presenter, NonZeroUsize::new(threads));
            println!("| {name} | {threads} | {min:.2} | {median:.2} | {p99:.2} |");
        }
    }
}

/// The least, the middle and the 99th percentile time of `name`'s draws, in milliseconds.
fn times(name: &str, presenter: Presenter, threads: Option<NonZeroUsize>) -> [f64; 3] {
    let mut times = Vec::new();
    for _ in 0..3 {
        times.extend(run_once(name, presenter, threads).draw_times);
    }
    times.sort_unstable();
    [0, times.len() / 2, times.len() * 99 / 100].map(|at| times[at].as_secs_f64() * 1e3)
}
