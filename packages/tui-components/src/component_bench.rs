//! Component frame benchmark: what a frame of components costs through the terminal presenter's
//! path ([`bmux_tui::terminal::Terminal::draw`]: paint, then encode), with the picture cache and
//! without it. Ignored by default:
//!
//! ```text
//! cargo test --release -p bmux_tui_components --features all --lib \
//!     component_bench::component_metrics -- --ignored --nocapture
//! ```
//!
//! Each scenario draws 200x60 frames of composition components and reports the `render` phase
//! (the whole draw) per frame. Scenarios, each also run with the cache turned off (`/no-cache`):
//!
//! - `components/static-ticker`: a screen of 58 styled text rows and a panel of cards that do
//!   not change, and one ticker row that changes every frame: the mostly static screen.
//! - `components/all-change`: every row changes every frame: nothing repeats.
//! - `components/period-2` and `components/period-3`: every row changes every second (third)
//!   frame, as when two damage sources take turns: the worst case for the cache's warm-up,
//!   which must back off rather than record content it never gets to draw.
//! - `components/plane-pan`: 120 cards placed on a plane that pans by one column each frame,
//!   cards cut by the frame's edges included: the same content at new places.
//!
//! See docs/development/render-performance.md and docs/development/plane-foundation-plan.md.

use std::collections::BTreeMap;

use bmux_bench::metrics::{PhaseRecorder, Probe, Report, Scenario};
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::composition::{Column, TextBlock};
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRegion;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::cache::PictureCacheConfig;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::terminal::Terminal;
use bmux_tui::text::{Line, Span, Text};

// Allocations are counted in this test binary: the metrics below report them per frame.
#[global_allocator]
static ALLOCATOR: bmux_bench::allocations::CountingAllocator =
    bmux_bench::allocations::CountingAllocator;

const COLS: u16 = 200;
const ROWS: u16 = 60;
const FRAMES: usize = 300;
/// Frames before a scenario's metrics are taken (scripts/perf-render.py assumes 30).
const WARMUP: usize = 30;
const CARDS: usize = 120;

/// What changes between a scenario's frames.
#[derive(Clone, Copy)]
enum Change {
    /// One ticker row.
    Ticker,
    /// Every row.
    All,
    /// Every row, every this many frames.
    Period(usize),
    /// Where the cards are.
    Pan,
}

const SCENARIOS: [(&str, Change); 5] = [
    ("components/static-ticker", Change::Ticker),
    ("components/all-change", Change::All),
    ("components/period-2", Change::Period(2)),
    ("components/period-3", Change::Period(3)),
    ("components/plane-pan", Change::Pan),
];

/// A small boxed item with a title and a hit region, with a stable identity and revision.
struct Card {
    id: LayoutId,
    title: String,
}

impl Component for Card {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(20, 5)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = u16::try_from(layout.size.width).unwrap_or(0);
        let height = u16::try_from(layout.size.height).unwrap_or(0);
        let border = Style::new().fg(Color::Indexed(75));
        cx.fill(
            LocalRect::new(0, 0, width, height),
            " ",
            Style::new().bg(Color::Rgb(20, 24, 36)),
        );
        for x in 0..i32::from(width) {
            cx.set_cell(x, 0, "─", border);
            cx.set_cell(x, i64::from(height) - 1, "─", border);
        }
        cx.write_line(
            LocalRect::new(2, 1, width.saturating_sub(4), 1),
            &Line::from_spans([Span::styled(
                self.title.as_str(),
                Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
            )]),
        );
        cx.replace_ascii_run(2, 3, b"materialized", Style::new().fg(Color::Green));
        cx.push_hit(HitRegion::new(
            self.id.as_str().to_owned(),
            Rect::new(0, 0, width, height),
        ));
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(
            u64::try_from(self.title.len()).unwrap_or(0),
            self.title.bytes().fold(0, |hash, byte| {
                hash.wrapping_mul(31).wrapping_add(u64::from(byte))
            }),
        )
    }
}

/// Row `row` of the text, styled like highlighted code, varied by `seed`.
fn text_row(row: usize, seed: usize) -> Text {
    let words = [
        "fn", "paint", "layout", "cx", "frame", "style", "let", "match", "picture",
    ];
    let colors = [
        Color::Cyan,
        Color::Yellow,
        Color::Green,
        Color::Magenta,
        Color::White,
    ];
    let spans: Vec<Span> = (0..18)
        .map(|word| {
            let index = (row * 7 + word * 3 + seed) % words.len();
            Span::styled(
                format!("{} ", words[index]),
                Style::new().fg(colors[(row + word + seed) % colors.len()]),
            )
        })
        .collect();
    Text {
        lines: vec![Line::from_spans(spans)],
    }
}

struct Bench {
    terminal: Terminal<Vec<u8>>,
    change: Change,
}

impl Bench {
    fn new(change: Change, cached: bool) -> Self {
        let mut terminal = Terminal::new(Vec::new(), Rect::new(0, 0, COLS, ROWS));
        // The default configuration as release builds have it (debug builds verify instead of
        // drawing), or no cache.
        terminal.set_picture_cache(cached.then_some(PictureCacheConfig {
            verify: false,
            ..PictureCacheConfig::DEFAULT
        }));
        Self { terminal, change }
    }

    fn render(&mut self, frame: usize) -> usize {
        self.terminal.writer_mut().clear();
        let change = self.change;
        let area = Rect::new(0, 0, COLS, ROWS);
        let render = |cx: &mut PaintCx<'_, '_>| match change {
            Change::Ticker | Change::All | Change::Period(_) => {
                let mut rows = Column::new().id("rows");
                for row in 0..usize::from(ROWS) - 2 {
                    let seed = match change {
                        Change::All => frame,
                        Change::Period(period) => frame / period,
                        Change::Ticker | Change::Pan => 0,
                    };
                    rows = rows.child(TextBlock::new(text_row(row, seed)).id(format!("row/{row}")));
                }
                rows = rows.child(
                    TextBlock::new(format!("ticker: frame {frame} of the static screen"))
                        .id("ticker"),
                );
                cx.paint_component(&rows, area);
            }
            Change::Pan => {
                let pan = i32::try_from(frame % 60).unwrap_or(0) - 30;
                for index in 0..CARDS {
                    let card = Card {
                        id: LayoutId::new(format!("card/{index}")),
                        title: format!("silver/sales/{index}"),
                    };
                    let column = i32::try_from(index % 12).unwrap_or(0) * 21 + pan;
                    let row = u16::try_from(index / 12).unwrap_or(0) * 6;
                    match u16::try_from(column) {
                        Ok(x) if x < COLS => {
                            cx.paint_component(&card, Rect::new(x, row, 20.min(COLS - x), 5));
                        }
                        _ => {}
                    }
                }
            }
        };
        self.terminal.draw(render).expect("draw bench frame");
        self.terminal.writer().len()
    }
}

struct Run {
    render: PhaseRecorder,
    bytes_out: usize,
    measured: u64,
    live_growth: i64,
}

fn run_once(change: Change, cached: bool) -> Run {
    let probe = Probe::new();
    let mut bench = Bench::new(change, cached);
    let mut render = PhaseRecorder::default();
    let (mut bytes_out, mut measured) = (0_usize, 0_u64);
    let mut live_after_warmup = 0;
    for frame in 0..FRAMES {
        if frame == WARMUP {
            live_after_warmup = bmux_bench::allocations::live_bytes();
        }
        let (written, cost) = probe.measure(|| bench.render(frame));
        if frame < WARMUP {
            continue;
        }
        measured += 1;
        bytes_out += written;
        render.record(cost);
    }
    let live_growth = i64::try_from(bmux_bench::allocations::live_bytes()).unwrap_or(i64::MAX)
        - i64::try_from(live_after_warmup).unwrap_or(i64::MAX);
    Run {
        render,
        bytes_out,
        measured,
        live_growth,
    }
}

fn measure(name: &str, change: Change, cached: bool) -> Option<Scenario> {
    if !bmux_bench::metrics::selected(name) {
        return None;
    }
    let mut run = run_once(change, cached);
    for _ in 1..bmux_bench::metrics::repeats() {
        let repeat = run_once(change, cached);
        assert_eq!(
            run.bytes_out, repeat.bytes_out,
            "{name}: bytes written differ between repeats"
        );
        run.render
            .fold_repeat(&repeat.render)
            .unwrap_or_else(|error| panic!("{name} render: {error}"));
    }
    Some(Scenario {
        name: name.to_owned(),
        frames: run.measured,
        phases: BTreeMap::from([("render".to_owned(), run.render.finish())]),
        output_bytes_per_frame: u64::try_from(run.bytes_out).unwrap_or(u64::MAX)
            / run.measured.max(1),
        live_growth_bytes: run.live_growth,
    })
}

fn metrics_report() -> Report {
    Report {
        scenarios: SCENARIOS
            .iter()
            .flat_map(|(name, change)| {
                [
                    measure(name, *change, true),
                    measure(&format!("{name}/no-cache"), *change, false),
                ]
            })
            .flatten()
            .collect(),
    }
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn component_metrics() {
    let report = metrics_report();
    for scenario in &report.scenarios {
        let render = &scenario.phases["render"];
        println!(
            "{}: {:?} per frame, {} bytes out",
            scenario.name, render, scenario.output_bytes_per_frame
        );
    }
    report.write_and_check();
}

/// Content that changes every two or three frames is recorded a few times while the warm-up
/// backs off, then not at all: it never pays a recording on most of its repeat frames.
#[test]
fn periodic_content_stops_recording() {
    for period in [2, 3] {
        let mut bench = Bench::new(Change::Period(period), true);
        for frame in 0..WARMUP {
            bench.render(frame);
        }
        let warm = bench.terminal.picture_cache_stats().expect("a cache");
        for frame in WARMUP..WARMUP * 4 {
            bench.render(frame);
        }
        let stats = bench.terminal.picture_cache_stats().expect("a cache");
        assert_eq!(
            (stats.recorded, stats.confirmed, stats.declined),
            (warm.recorded, warm.confirmed, warm.declined),
            "period {period}: {warm:?} then {stats:?}"
        );
    }
}

/// The cached and uncached runs of every scenario write the same bytes: the cache changes the
/// cost of a frame, never what it shows.
#[test]
fn cached_and_uncached_frames_write_the_same_bytes() {
    for (name, change) in SCENARIOS {
        let mut cached = Bench::new(change, true);
        let mut plain = Bench::new(change, false);
        for frame in 0..6 {
            cached.render(frame);
            plain.render(frame);
            assert_eq!(
                cached.terminal.writer(),
                plain.terminal.writer(),
                "{name} frame {frame}"
            );
        }
        let stats = cached.terminal.picture_cache_stats().expect("a cache");
        // Content that changes every frame is never drawn from a picture, nor recorded.
        match change {
            Change::All => {
                assert_eq!((stats.hits, stats.recorded), (0, 0), "{name}: {stats:?}");
            }
            Change::Period(_) => {}
            Change::Ticker | Change::Pan => assert!(stats.hits > 0, "{name}: {stats:?}"),
        }
        assert_eq!(stats.revision_mismatches, 0, "{name}: {stats:?}");
    }
}
