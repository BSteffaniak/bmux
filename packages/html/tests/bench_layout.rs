//! Deterministic counts of layout and paint (Track S of the engine performance plan): per
//! page and case, the instructions retired and allocator calls of one layout step, split by
//! stage (layout, fragment tree, display items, projection, metadata; `other` is the rest:
//! styles, the root window, snapshot dressing), and of whole-document queries. Counts do not
//! depend on machine load, so they gate regressions where wall times cannot.
//!
//! ```sh
//! # counts per page and case
//! cargo test --release -p bmux_html --features native --test bench_layout -- --metrics
//! # fail on a >3% regression of a case's instructions or allocator calls (and by more than
//! # 200 K instructions or 200 calls) against tests/bench/baseline-layout.txt (stage splits
//! # are printed, not gated; run every case: a filter changes what runs before a case)
//! cargo test --release -p bmux_html --features native --test bench_layout -- --check-baseline
//! cargo test --release -p bmux_html --features native --test bench_layout -- --update-baseline
//! # wall-clock medians of the same steps (not a gate; machine load moves them)
//! cargo test --release -p bmux_html --features native --test bench_layout -- --wall [--steps 12]
//! ```
//!
//! `--filter TEXT` keeps the cases whose name contains it. The cases:
//!
//! * `relayout/PAGE/alternating`: layouts alternating between 120 and 100 columns (a width
//!   laid out before), and `relayout/PAGE/new-width`: a layout at a width not seen before
//!   (60, 61, ...), each finished as a host idles (the rest of a progressive layout, a tick)
//!   outside the count. Pages: the docs page, synthetic docs pages of about 2 000 and 20 000
//!   elements (content in a scroll pane; `flex1` with `flex: 1` panes), a 20 000 element page
//!   the root scrolls, and that page with `content-visibility: auto` sections; `-window`
//!   pages lay out against a root window of the first 40 rows.
//! * `relayout/multicol-2k/...`: the same steps on a page of about 2 000 elements in a
//!   three-column multi-column container (column content is laid out whole and balanced).
//!   `relayout/multicol-spanners-2k/...` (alternating, new-width and edit, run last): the
//!   same with every tenth heading spanning the columns (sixteen column sets).
//! * `print/PAGE/a4`: printing (`Document::paginate`) on A4 pages of 8x16 px cells: print
//!   styles, a layout of its own and fragmentation onto pages, each page painted. Pages:
//!   the docs page and the root-scrolled page of about 2 000 elements.
//! * `relayout/PAGE/edit`: a small change per step (a heading's text alternating between a
//!   short and a longer, wrapping one), then a layout at the same width. Pages: the
//!   root-scrolled page of about 2 000 elements and the multi-column pages.
//! * `query/PAGE/QUERY-cold` right after a layout at a new width, and `-warm` again with
//!   nothing changed: find (one match, many), focus steps, a fragment anchor, `links_in`.
//!
//! Layouts run on one thread (`Document::set_layout_threads(1)`) so counts repeat exactly;
//! the counter is inherited by threads a layout starts all the same.

#![allow(clippy::cast_precision_loss)] // Counts far below 2^52.

#[path = "bench/pages.rs"]
mod pages;

use std::fmt::Write as _;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use bmux_bench::allocations;
use bmux_bench::instructions::InstructionCounter;
use bmux_html::models::{CellPixels, CellRect, Viewport};
use bmux_html::{Document, PrintSetup};
use bmux_layout::probe::Stage;

use pages::{DOCS, content_visible, load, root_scrolled, synthetic_docs};

#[global_allocator]
static ALLOCATOR: allocations::CountingAllocator = allocations::CountingAllocator;

/// A regression beyond this fraction of the baseline fails `--check-baseline`...
const TOLERANCE: f64 = 0.03;

/// ... when it is also more than this many instructions or allocator calls: the smallest
/// cases (a warm query of 20 K instructions) and the whole-document searches (whose first
/// run after a layout varies by about 150 allocator calls from process to process) move by
/// less without any change.
const FLOOR: (u64, u64) = (200_000, 200);

/// Instructions retired and allocator calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    instructions: u64,
    allocations: u64,
}

impl Counts {
    /// This thread's counts so far: its instructions (with those of the threads it
    /// started and joined, a layout's pool) and its allocator calls (layouts here run on
    /// one thread; other threads, such as a dropped document's tearing down, never count).
    fn now() -> Self {
        thread_local! {
            static COUNTER: Option<InstructionCounter> = InstructionCounter::inherited();
        }
        Self {
            instructions: COUNTER.with(|c| c.as_ref().map_or(0, InstructionCounter::read)),
            allocations: allocations::current().count,
        }
    }

    const fn since(self, earlier: Self) -> Self {
        Self {
            instructions: self.instructions.saturating_sub(earlier.instructions),
            allocations: self.allocations.saturating_sub(earlier.allocations),
        }
    }

    const fn add(self, other: Self) -> Self {
        Self {
            instructions: self.instructions + other.instructions,
            allocations: self.allocations + other.allocations,
        }
    }
}

/// Stage accounting, on the page's thread: the stages under way (with their counts at the
/// start and what their nested stages took), each stage's own counts so far and the jobs
/// (whole requests) that ended with what they took.
struct Stages {
    on: bool,
    open: Vec<(Stage, Counts, Counts)>,
    own: [Counts; Stage::ALL.len()],
    jobs: u32,
    total: Counts,
}

static STAGES: Mutex<Stages> = Mutex::new(Stages {
    on: false,
    open: Vec::new(),
    own: [Counts {
        instructions: 0,
        allocations: 0,
    }; Stage::ALL.len()],
    jobs: 0,
    total: Counts {
        instructions: 0,
        allocations: 0,
    },
});

static ENDED: Condvar = Condvar::new();

fn hook(stage: Stage, start: bool) {
    let now = Counts::now();
    let mut stages = STAGES.lock().unwrap();
    if !stages.on {
        return;
    }
    if start {
        stages.open.push((stage, now, Counts::default()));
    } else if let Some((open, at, nested)) = stages.open.pop() {
        assert_eq!(open, stage, "stages nest");
        let took = now.since(at);
        let slot = Stage::ALL.iter().position(|&s| s == stage).unwrap();
        stages.own[slot] = stages.own[slot].add(took.since(nested));
        if let Some(parent) = stages.open.last_mut() {
            parent.2 = parent.2.add(took);
        }
        if stage == Stage::Job {
            stages.jobs += 1;
            stages.total = stages.total.add(took);
            ENDED.notify_all();
        }
    }
}

/// What a case measured: the counts per step and each stage's own counts per step.
struct Measured {
    name: String,
    total: Counts,
    stages: [Counts; Stage::ALL.len()],
}

/// Count `work` (summed over the calls until [`Collect::finish`]).
#[derive(Default)]
struct Collect {
    total: Counts,
    stages: [Counts; Stage::ALL.len()],
    steps: u64,
    times: Vec<Duration>,
}

impl Collect {
    /// Count `work`: the page jobs it runs (one, a document call).
    fn run<T>(&mut self, work: impl FnOnce() -> T) -> T {
        {
            let mut stages = STAGES.lock().unwrap();
            stages.on = true;
            stages.open.clear();
            stages.own = [Counts::default(); Stage::ALL.len()];
            stages.jobs = 0;
            stages.total = Counts::default();
        }
        let started = Instant::now();
        let value = work();
        self.times.push(started.elapsed());
        // The page thread replies before its job ends: wait for the end.
        let mut stages = ENDED
            .wait_while(STAGES.lock().unwrap(), |stages| {
                stages.jobs == 0 || !stages.open.is_empty()
            })
            .unwrap();
        stages.on = false;
        for (sum, own) in self.stages.iter_mut().zip(stages.own) {
            *sum = sum.add(own);
        }
        self.total = self.total.add(stages.total);
        self.steps += 1;
        value
    }

    fn finish(mut self, name: String, report: &mut Report) {
        let per = |c: Counts| Counts {
            instructions: c.instructions / self.steps.max(1),
            allocations: c.allocations / self.steps.max(1),
        };
        report.measured.push(Measured {
            name: name.clone(),
            total: per(self.total),
            stages: self.stages.map(per),
        });
        self.times.sort();
        let median = self.times.get(self.times.len() / 2).copied();
        report.wall.push((name, median.unwrap_or_default()));
    }
}

#[derive(Default)]
struct Report {
    measured: Vec<Measured>,
    wall: Vec<(String, Duration)>,
}

struct Options {
    filter: Option<String>,
    steps: u16,
}

impl Options {
    /// Whether any of a page's cases (`prefix` followed by one of `cases`) is kept.
    fn wants(&self, prefix: &str, cases: &[&str]) -> bool {
        cases
            .iter()
            .any(|case| self.keeps(&format!("{prefix}{case}")))
    }

    fn keeps(&self, name: &str) -> bool {
        self.filter
            .as_ref()
            .is_none_or(|f| name.contains(f.as_str()))
    }
}

/// The relayout cases of one page.
fn relayout(name: &str, source: &str, window: bool, options: &Options, report: &mut Report) {
    let document = load(source);
    document.set_layout_threads(1).unwrap();
    if window {
        document.set_root_window(Some(0..40)).unwrap();
    }
    let _ = document.layout(Viewport::new(120, 40));
    let _ = document.layout(Viewport::new(100, 40));
    for (case, width) in [("alternating", None), ("new-width", Some(60_u16))] {
        let label = format!("relayout/{name}/{case}");
        if !options.keeps(&label) {
            continue;
        }
        let mut collect = Collect::default();
        for step in 0..options.steps {
            let cols = match width {
                None if step % 2 == 0 => 120,
                None => 100,
                Some(start) => start + step,
            };
            let snapshot = collect.run(|| document.layout(Viewport::new(cols, 40)));
            assert!(snapshot.error.is_none());
            idle(&document, cols, snapshot.pending, step);
        }
        collect.finish(label, report);
    }
}

/// As a host idles: the rest of a progressive layout (and content coming into view), then
/// a tick.
fn idle(document: &Document, cols: u16, mut pending: bool, step: u16) {
    for _ in 0..4 {
        if !pending {
            break;
        }
        pending = document.layout(Viewport::new(cols, 40)).pending;
    }
    document
        .tick(Duration::from_millis(u64::from(step)))
        .unwrap();
}

/// The whole-document query cases of one page.
fn queries(name: &str, source: &str, window: bool, options: &Options, report: &mut Report) {
    let document = load(source);
    document.set_layout_threads(1).unwrap();
    if window {
        document.set_root_window(Some(0..40)).unwrap();
    }
    let _ = document.layout(Viewport::new(120, 40));
    let queries: [(&str, &dyn Fn()); 6] = [
        ("find-one", &|| {
            assert_eq!(document.find_all("Section 1490").unwrap().len(), 1);
        }),
        ("find-many", &|| {
            assert!(document.find_all("link").unwrap().len() >= 1500);
        }),
        ("focus-first", &|| {
            let first = document.focus_step(None, false).unwrap().expect("first");
            let next = document
                .focus_step(Some(first.focusable.node), false)
                .unwrap();
            assert!(next.is_some());
        }),
        ("focus-last", &|| {
            assert!(document.focus_step(None, true).unwrap().is_some());
        }),
        ("anchor", &|| {
            assert!(document.anchor("#s1400").unwrap().is_some());
        }),
        ("links-in", &|| {
            let area = CellRect::new(0, 6000, 60, 40);
            assert!(!document.links_in(area).unwrap().is_empty());
        }),
    ];
    let mut cols = 60;
    for (query, run) in queries {
        let (cold_name, warm_name) = (
            format!("query/{name}/{query}-cold"),
            format!("query/{name}/{query}-warm"),
        );
        if !options.keeps(&cold_name) && !options.keeps(&warm_name) {
            continue;
        }
        let (mut cold, mut warm) = (Collect::default(), Collect::default());
        for step in 0..options.steps.div_ceil(2).max(1) {
            // A layout at a width not seen before, finished as a host idles.
            cols += 1;
            let pending = document.layout(Viewport::new(cols, 40)).pending;
            idle(&document, cols, pending, step);
            cold.run(run);
            warm.run(run);
        }
        cold.finish(cold_name, report);
        warm.finish(warm_name, report);
    }
}

/// A page: its name, its source and whether it lays out against a root window.
type Page = (&'static str, fn() -> String, bool);

/// A page to print: its name and its source.
type Printed = (&'static str, fn() -> String);

/// The query cases' names after their page.
const QUERIES: [&str; 12] = [
    "find-one-cold",
    "find-one-warm",
    "find-many-cold",
    "find-many-warm",
    "focus-first-cold",
    "focus-first-warm",
    "focus-last-cold",
    "focus-last-warm",
    "anchor-cold",
    "anchor-warm",
    "links-in-cold",
    "links-in-warm",
];

fn measure(options: &Options) -> Report {
    bmux_layout::probe::install(hook);
    let mut report = Report::default();
    let relayout_pages: [Page; 10] = [
        ("docs", || DOCS.to_string(), false),
        ("synthetic-2k", || synthetic_docs(150), false),
        ("synthetic-20k", || synthetic_docs(1500), false),
        ("synthetic-20k-window", || synthetic_docs(1500), true),
        // The shell's panes `flex: 1` (a definite flex basis) instead of `flex-grow: 1`.
        (
            "flex1-20k",
            || synthetic_docs(1500).replace("flex-grow:1", "flex:1"),
            false,
        ),
        (
            "flex1-20k-window",
            || synthetic_docs(1500).replace("flex-grow:1", "flex:1"),
            true,
        ),
        ("root-20k", || root_scrolled(1500), false),
        ("root-20k-window", || root_scrolled(1500), true),
        // The same sections, each `content-visibility: auto`.
        ("cv-20k", || content_visible(1500), false),
        ("cv-20k-window", || content_visible(1500), true),
    ];
    for (name, source, window) in relayout_pages {
        if options.wants(&format!("relayout/{name}/"), &["alternating", "new-width"]) {
            relayout(name, &source(), window, options, &mut report);
        }
    }
    for (name, window) in [("root-20k", false), ("root-20k-window", true)] {
        if options.wants(&format!("query/{name}/"), &QUERIES) {
            queries(name, &root_scrolled(1500), window, options, &mut report);
        }
    }
    // Fragmentation cases (after the others, so what runs before those stays the same).
    let multicol_pages: [Page; 2] = [
        ("multicol-2k", || multicol(150), false),
        ("multicol-2k-window", || multicol(150), true),
    ];
    for (name, source, window) in multicol_pages {
        if options.wants(&format!("relayout/{name}/"), &["alternating", "new-width"]) {
            relayout(name, &source(), window, options, &mut report);
        }
    }
    let print_pages: [Printed; 2] = [
        ("docs", || DOCS.to_string()),
        ("root-2k", || root_scrolled(150)),
    ];
    for (name, source) in print_pages {
        let label = format!("print/{name}/a4");
        if options.keeps(&label) {
            print_case(&label, &source(), options, &mut report);
        }
    }
    let edited_pages: [Page; 3] = [
        ("root-2k", || root_scrolled(150), false),
        ("multicol-2k", || multicol(150), false),
        ("multicol-2k-window", || multicol(150), true),
    ];
    for (name, source, window) in edited_pages {
        let label = format!("relayout/{name}/edit");
        if options.keeps(&label) {
            edit(&label, &source(), window, options, &mut report);
        }
    }
    // Column sets around direct spanners (after the others, as above).
    let spanned: [Page; 1] = [("multicol-spanners-2k", || multicol_spanners(150), false)];
    for (name, source, window) in spanned {
        if options.wants(&format!("relayout/{name}/"), &["alternating", "new-width"]) {
            relayout(name, &source(), window, options, &mut report);
        }
        let label = format!("relayout/{name}/edit");
        if options.keeps(&label) {
            edit(&label, &source(), window, options, &mut report);
        }
    }
    report
}

/// A small change per step: the heading of section 75 alternates between its own text and
/// a longer one wrapping over more lines (what follows it moves), then a layout at the
/// same width.
fn edit(label: &str, source: &str, window: bool, options: &Options, report: &mut Report) {
    let document = load(source);
    document.set_layout_threads(1).unwrap();
    if window {
        document.set_root_window(Some(0..40)).unwrap();
    }
    let _ = document.layout(Viewport::new(100, 40));
    let heading = document
        .with_page(|hosted| hosted.page.borrow().element_by_id("s75"))
        .unwrap()
        .expect("section 75");
    let mut collect = Collect::default();
    for step in 0..options.steps {
        let text = if step % 2 == 0 {
            "Section 75, edited: a longer heading that wraps over more lines than before"
        } else {
            "Section 75"
        };
        document
            .with_page(move |hosted| hosted.page.borrow_mut().set_text_content(heading, text))
            .unwrap()
            .expect("textContent");
        let snapshot = collect.run(|| document.layout(Viewport::new(100, 40)));
        assert!(snapshot.error.is_none());
        idle(&document, 100, snapshot.pending, step);
    }
    collect.finish(label.to_string(), report);
}

/// [`root_scrolled`]'s sections in a three-column multi-column container.
fn multicol(sections: usize) -> String {
    root_scrolled(sections)
        .replacen(
            "<body>",
            "<body><div style=\"columns:3;column-gap:16px\">",
            1,
        )
        .replacen("</body>", "</div></body>", 1)
}

/// [`multicol`] with every tenth section's heading spanning the columns (`column-span:
/// all`, a direct child of the container): sixteen column sets around fifteen spanners.
fn multicol_spanners(sections: usize) -> String {
    let mut page = multicol(sections);
    for index in (0..sections).step_by(10) {
        page = page.replacen(
            &format!("<h2 id=\"s{index}\">"),
            &format!("<h2 id=\"s{index}\" style=\"column-span:all\">"),
            1,
        );
    }
    page
}

/// Printing a page: one `paginate` per step, after a screen layout.
fn print_case(label: &str, source: &str, options: &Options, report: &mut Report) {
    let document = load(source);
    document.set_layout_threads(1).unwrap();
    let _ = document.layout(Viewport::new(120, 40));
    let mut collect = Collect::default();
    for _ in 0..options.steps {
        let pages = collect.run(|| {
            document
                .paginate(PrintSetup::a4(CellPixels::new(8, 16)))
                .unwrap()
                .expect("native paginates")
        });
        assert!(!pages.is_empty());
    }
    collect.finish(label.to_string(), report);
}

fn print(report: &Report) {
    println!(
        "| case | instructions | allocator calls | per stage (instructions K / allocator calls) |"
    );
    println!("| --- | ---: | ---: | --- |");
    for m in &report.measured {
        let mut stages = String::new();
        let mut rest = m.total;
        for (stage, counts) in Stage::ALL.iter().zip(m.stages) {
            if *stage != Stage::Job && counts != Counts::default() {
                let _ = write!(
                    stages,
                    "{} {}K/{} ",
                    stage.name(),
                    counts.instructions / 1000,
                    counts.allocations
                );
                rest = rest.since(counts);
            }
        }
        let _ = write!(
            stages,
            "other {}K/{}",
            rest.instructions / 1000,
            rest.allocations
        );
        println!(
            "| {} | {} | {} | {stages} |",
            m.name, m.total.instructions, m.total.allocations
        );
    }
}

fn baseline_path() -> String {
    format!(
        "{}/tests/bench/baseline-layout.txt",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// Baseline lines: `name instructions allocator-calls`, stages as `name/stage ...`.
fn baseline_lines(report: &Report) -> Vec<(String, Counts)> {
    let mut lines = Vec::new();
    for m in &report.measured {
        lines.push((m.name.clone(), m.total));
        for (stage, counts) in Stage::ALL.iter().zip(m.stages) {
            if *stage != Stage::Job && counts != Counts::default() {
                lines.push((format!("{}/{}", m.name, stage.name()), counts));
            }
        }
    }
    lines
}

fn write_baseline(report: &Report) {
    let mut text = String::from(
        "# Track S layout and paint gates: counts per step (bench_layout --update-baseline).\n\
         # --check-baseline fails on a >3% regression of a case's counts (by more than 200 K\n\
         # instructions or 200 allocator calls); stage lines (case/stage) are reported, not\n\
         # gated.\n\
         # name instructions allocator-calls\n",
    );
    for (name, counts) in baseline_lines(report) {
        let _ = writeln!(
            text,
            "{name} {} {}",
            counts.instructions, counts.allocations
        );
    }
    let path = baseline_path();
    std::fs::write(&path, text).expect("write baseline");
    println!("wrote {path}");
}

fn read_baseline() -> Vec<(String, Counts)> {
    let text = std::fs::read_to_string(baseline_path()).unwrap_or_default();
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let name = parts.next()?.to_string();
            let instructions = parts.next()?.parse().ok()?;
            let allocations = parts.next()?.parse().ok()?;
            Some((
                name,
                Counts {
                    instructions,
                    allocations,
                },
            ))
        })
        .collect()
}

/// Compare with the baseline (printing every line); the gated regressions.
fn check_baseline(report: &Report) -> Vec<String> {
    let baseline = read_baseline();
    let mut regressions = Vec::new();
    println!("| case | instructions vs baseline | allocator calls vs baseline |");
    println!("| --- | ---: | ---: |");
    let change = |now: u64, then: u64| {
        if then == 0 {
            if now == 0 { 0.0 } else { 1.0 }
        } else {
            now as f64 / then as f64 - 1.0
        }
    };
    for (name, counts) in baseline_lines(report) {
        let gated = name.matches('/').count() == 2;
        let Some((_, then)) = baseline.iter().find(|(n, _)| *n == name) else {
            println!("| {name} | not in baseline | |");
            continue;
        };
        // A machine without a hardware counter measures no instructions: skip that check.
        let di = if counts.instructions == 0 {
            0.0
        } else {
            change(counts.instructions, then.instructions)
        };
        let da = change(counts.allocations, then.allocations);
        let label = if gated {
            name.clone()
        } else {
            format!("&nbsp;&nbsp;{name}")
        };
        println!("| {label} | {:+.2}% | {:+.2}% |", di * 100.0, da * 100.0);
        if !gated {
            continue;
        }
        if di > TOLERANCE && counts.instructions > then.instructions + FLOOR.0 {
            regressions.push(format!(
                "{name}: instructions {} -> {} ({:+.2}%)",
                then.instructions,
                counts.instructions,
                di * 100.0
            ));
        }
        if da > TOLERANCE && counts.allocations > then.allocations + FLOOR.1 {
            regressions.push(format!(
                "{name}: allocator calls {} -> {} ({:+.2}%)",
                then.allocations,
                counts.allocations,
                da * 100.0
            ));
        }
    }
    regressions
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|at| args.get(at + 1))
            .cloned()
    };
    let has = |flag: &str| args.iter().any(|a| a == flag);
    // Test runners (cargo-nextest) list tests first; there are none here.
    if has("--list") {
        return;
    }
    let options = Options {
        filter: value("--filter"),
        steps: value("--steps")
            .and_then(|steps| steps.parse().ok())
            .unwrap_or(if has("--wall") { 10 } else { 4 }),
    };
    if !(has("--metrics") || has("--check-baseline") || has("--update-baseline") || has("--wall")) {
        println!(
            "bench_layout: pass --metrics, --check-baseline, --update-baseline or --wall \
             (see the file's documentation)"
        );
        return;
    }
    if InstructionCounter::new().is_none() {
        println!("bench_layout: no instruction counter here; allocator calls only");
    }
    let report = measure(&options);
    if has("--wall") {
        for (name, median) in &report.wall {
            println!("{name:<44} median {median:>10.2?}");
        }
        return;
    }
    print(&report);
    if has("--update-baseline") {
        write_baseline(&report);
    }
    if has("--check-baseline") {
        let regressions = check_baseline(&report);
        if !regressions.is_empty() {
            for regression in &regressions {
                eprintln!("regression: {regression}");
            }
            std::process::exit(1);
        }
        println!("no regression beyond {:.0}%", TOLERANCE * 100.0);
    }
}
