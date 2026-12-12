//! World benchmark: what a frame of a world of eight live surfaces costs through the terminal
//! presenter's path ([`Terminal::draw`]: layout, paint and encoding), with the picture cache
//! and without it. Ignored by default:
//!
//! ```text
//! cargo test --release -p bmux_tui_components --features all --lib \
//!     world_bench::world_metrics -- --ignored --nocapture
//! ```
//!
//! Eight panels of 48 x 16 cells (a bordered sheet of styled rows, declaring its revision) stand
//! on two rows of a gallery arc, all in perspective, in a 200 x 60 frame. Scenarios:
//!
//! - `orbit`: the camera orbits a little every frame, so every surface is resampled every
//!   frame; with the cache, each surface's picture is recorded once and reused (sources).
//! - `still`: the camera stands still; with the cache, the whole world is drawn from one
//!   picture.
//! - `face`: the camera faces one panel head-on and still, the others in perspective.
//!
//! The report gives per scenario the median and fastest frame, allocations and bytes allocated
//! per frame on this thread, and the cache's hits and recordings over the timed frames, and a
//! digest of the last frame's bytes, the same with and without the cache.

use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use bmux_tui::component::{
    Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::cache::PictureCacheConfig;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::terminal::Terminal;
use bmux_tui::text::{Line, Span};

use crate::world::{OrbitCamera, Placement, Surface, SurfaceId, Vec3, World};

const COLS: u16 = 200;
const ROWS: u16 = 60;
const PANEL: Size = Size::new(48, 16);
const SURFACES: u64 = 8;
const WARMUP: usize = 8;
const FRAMES: usize = 60;

/// A bordered sheet of styled rows.
struct Sheet {
    index: u64,
}

impl Component for Sheet {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        LayoutNode::leaf(
            LayoutId::new(format!("sheet.{}", self.index)),
            constraints.constrain(LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            )),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let area = layout.terminal_rect(0, 0);
        let tone = [
            Color::Rgb(110, 210, 140),
            Color::Rgb(120, 180, 255),
            Color::Rgb(240, 120, 150),
            Color::Rgb(230, 180, 90),
        ][usize::try_from(self.index % 4).unwrap_or(0)];
        let background = Style::new().bg(Color::Rgb(24, 26, 34));
        for y in 0..area.height {
            cx.replace_blanks(0, i64::from(y), area.width, background);
        }
        let border = background.fg(Color::Rgb(80, 86, 104));
        let horizontal = "─".repeat(usize::from(area.width.saturating_sub(2)));
        let last = i64::from(area.height) - 1;
        for (y, left, right) in [(0, "╭", "╮"), (last, "╰", "╯")] {
            cx.write_line(
                LocalRect::new(0, y, area.width, 1),
                &Line::from_spans(vec![
                    Span::styled(left, border),
                    Span::styled(horizontal.clone(), border),
                    Span::styled(right, border),
                ]),
            );
        }
        for y in 1..last {
            let text = format!(
                "{:>3}  stage {:02}  {:>6} jobs  {:>5.1}%",
                y,
                (self.index * 7 + u64::try_from(y).unwrap_or(0)) % 97,
                (y * 37 + 11) % 1000,
                f64::from(u16::try_from(y % 50).unwrap_or(0)) * 1.9,
            );
            cx.write_line(
                LocalRect::new(0, y, area.width, 1),
                &Line::from_spans(vec![
                    Span::styled("│ ", border),
                    Span::styled(
                        text,
                        background.fg(if y % 3 == 0 {
                            tone
                        } else {
                            Color::Rgb(210, 214, 224)
                        }),
                    ),
                ]),
            );
            cx.write_line(
                LocalRect::new(i32::from(area.width) - 1, y, 1, 1),
                &Line::from_spans(vec![Span::styled("│", border)]),
            );
        }
        cx.write_line(
            LocalRect::new(2, 0, area.width.saturating_sub(4), 1),
            &Line::from_spans(vec![Span::styled(
                format!(" panel {} ", self.index),
                background.fg(tone).add_modifier(Modifier::BOLD),
            )]),
        );
    }

    fn revision(&self) -> ComponentRevision {
        let mut hasher = std::hash::DefaultHasher::new();
        self.index.hash(&mut hasher);
        ComponentRevision::new(0, hasher.finish())
    }
}

/// The world: eight panels on two rows of an arc around a point in front of them.
fn world() -> World<'static> {
    let mut world = World::new("bench");
    for index in 0..SURFACES {
        let column = f64::from(u32::try_from(index % 4).unwrap_or(0));
        let row = f64::from(u32::try_from(index / 4).unwrap_or(0));
        let angle = ((column - 1.5) * 26.0).to_radians();
        let center = Vec3::new(
            10.0 * libm::sin(angle),
            row.mul_add(-3.4, 1.7),
            10.0f64.mul_add(-libm::cos(angle), 10.0),
        );
        world.push(Surface::component(
            SurfaceId(index),
            Placement::turned(center, -angle, 0.0, 0.0, 0.1),
            PANEL,
            Sheet { index },
        ));
    }
    world
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Orbit,
    Still,
    Face,
}

struct Bench {
    terminal: Terminal<Vec<u8>>,
    camera: OrbitCamera,
    scenario: Scenario,
    frame: u32,
}

impl Bench {
    fn new(scenario: Scenario, cached: bool) -> Self {
        let mut terminal = Terminal::new(Vec::new(), Rect::new(0, 0, COLS, ROWS));
        terminal.set_picture_cache(cached.then_some(PictureCacheConfig {
            verify: false,
            ..PictureCacheConfig::DEFAULT
        }));
        let viewport = Rect::new(0, 0, COLS, ROWS);
        let world = world();
        let mut camera = OrbitCamera {
            pitch: 0.2,
            ..OrbitCamera::DEFAULT
        };
        camera.fit(&world, viewport);
        if scenario == Scenario::Face {
            camera.face(&world, SurfaceId(1), viewport);
        }
        Self {
            terminal,
            camera,
            scenario,
            frame: 0,
        }
    }

    fn render(&mut self) {
        if self.scenario == Scenario::Orbit {
            // Back and forth over a few degrees, so the view stays comparable.
            let step = if (self.frame / 20).is_multiple_of(2) {
                0.004
            } else {
                -0.004
            };
            self.camera.orbit(step, 0.0);
        }
        self.frame += 1;
        let camera = self.camera.camera();
        let world = world();
        self.terminal.writer_mut().clear();
        self.terminal
            .draw(|cx| {
                let layout = world.layout(&camera, Rect::new(0, 0, COLS, ROWS));
                world.paint(cx, &layout);
            })
            .expect("drawn");
    }
}

/// FNV-1a of `bytes`.
fn digest(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

struct Measured {
    median: Duration,
    best: Duration,
    allocations: u64,
    bytes: u64,
    hits: u64,
    recorded: u64,
    digest: u64,
}

fn measure(scenario: Scenario, cached: bool) -> Measured {
    let mut bench = Bench::new(scenario, cached);
    for _ in 0..WARMUP {
        bench.render();
    }
    let before = bench.terminal.picture_cache_stats().unwrap_or_default();
    let mut times = Vec::with_capacity(FRAMES);
    let mut allocated = bmux_bench::allocations::Allocations::default();
    for _ in 0..FRAMES {
        let started = Instant::now();
        let ((), cost) = bmux_bench::allocations::measure(|| bench.render());
        times.push(started.elapsed());
        allocated += cost;
    }
    let after = bench.terminal.picture_cache_stats().unwrap_or_default();
    times.sort_unstable();
    let frames = u64::try_from(FRAMES).unwrap_or(1);
    Measured {
        median: times[FRAMES / 2],
        best: times[0],
        allocations: allocated.count / frames,
        bytes: allocated.bytes / frames,
        hits: after.hits - before.hits,
        recorded: after.recorded - before.recorded,
        digest: digest(bench.terminal.writer()),
    }
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn world_metrics() {
    for scenario in [Scenario::Orbit, Scenario::Still, Scenario::Face] {
        for cached in [true, false] {
            let m = measure(scenario, cached);
            println!(
                "world/{scenario:?}{}: median {:.3} ms, best {:.3} ms, {} allocations, {} bytes \
                 per frame, {} hits and {} recordings in {FRAMES} frames, digest {:016x}",
                if cached { "" } else { "/no-cache" },
                m.median.as_secs_f64() * 1e3,
                m.best.as_secs_f64() * 1e3,
                m.allocations,
                m.bytes,
                m.hits,
                m.recorded,
                m.digest,
            );
        }
    }
}

#[test]
fn unchanged_surfaces_replay_from_the_cache() {
    // Orbiting: every surface's picture is reused every frame, never recorded again.
    let mut bench = Bench::new(Scenario::Orbit, true);
    for _ in 0..WARMUP {
        bench.render();
    }
    let warm = bench.terminal.picture_cache_stats().expect("a cache");
    for _ in 0..10 {
        bench.render();
    }
    let orbit = bench.terminal.picture_cache_stats().expect("a cache");
    assert_eq!(orbit.recorded, warm.recorded, "{orbit:?}");
    assert!(orbit.hits >= warm.hits + 10 * SURFACES, "{orbit:?}");
    // Still, and still facing a panel head-on (painted as a cached child, so the world's
    // picture holds no nested picture): the whole world is one picture, drawn every frame.
    for scenario in [Scenario::Still, Scenario::Face] {
        let mut bench = Bench::new(scenario, true);
        for _ in 0..WARMUP {
            bench.render();
        }
        let warm = bench.terminal.picture_cache_stats().expect("a cache");
        for _ in 0..10 {
            bench.render();
        }
        let still = bench.terminal.picture_cache_stats().expect("a cache");
        assert_eq!(still.recorded, warm.recorded, "{scenario:?} {still:?}");
        assert_eq!(still.hits, warm.hits + 10, "{scenario:?} {still:?}");
    }
    // And both write what painting writes.
    for scenario in [Scenario::Orbit, Scenario::Still, Scenario::Face] {
        let mut cached = Bench::new(scenario, true);
        let mut plain = Bench::new(scenario, false);
        for frame in 0..12 {
            cached.render();
            plain.render();
            assert_eq!(
                cached.terminal.writer(),
                plain.terminal.writer(),
                "{scenario:?} frame {frame}"
            );
        }
    }
}
