//! Stable benchmark metrics shared by the engine benches (`bmux_web_api`'s workloads and
//! `bmux_html`'s page gates): instructions retired and allocator calls for one measured region,
//! peak and private resident memory, collection pauses, and a committed baseline that fails a
//! run regressing instructions or allocations by more than [`TOLERANCE`].
//!
//! Wall time on the shared development machine varies by tens of percent between runs, so it is
//! reported but never gated on; instruction and allocation counts of a single-threaded engine
//! run barely move between runs.

#![allow(dead_code)] // Each bench uses a different part.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use bmux_bench::allocations::{self, Allocations};
use bmux_bench::instructions::InstructionCounter;

/// The regression a baseline check tolerates (3%).
pub const TOLERANCE: f64 = 0.03;

/// What one measured region cost.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    /// User-space instructions retired on this thread (0 without a hardware counter).
    pub instructions: u64,
    /// Allocator calls (`alloc`, `alloc_zeroed`, `realloc`) on this thread.
    pub allocations: u64,
    /// Bytes those calls asked for.
    pub allocated_bytes: u64,
}

impl std::ops::Add for Sample {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            instructions: self.instructions + other.instructions,
            allocations: self.allocations + other.allocations,
            allocated_bytes: self.allocated_bytes + other.allocated_bytes,
        }
    }
}

/// Runs `work` and measures its instructions and allocator calls, on this thread and on every
/// thread it starts (a document's worker thread, for example): threads it started are waited
/// out before the last reading, because their instructions are counted when they exit.
pub fn measure<T>(work: impl FnOnce() -> T) -> (T, Sample) {
    let threads = thread_count();
    let counter = InstructionCounter::inherited();
    let before_alloc = allocations::process();
    let before = counter.as_ref().map_or(0, InstructionCounter::read);
    let value = work();
    let deadline = Instant::now() + Duration::from_secs(10);
    while thread_count() > threads && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let instructions = counter
        .as_ref()
        .map_or(0, |c| c.read().saturating_sub(before));
    let Allocations { count, bytes } = allocations::process().since(before_alloc);
    (
        value,
        Sample {
            instructions,
            allocations: count,
            allocated_bytes: bytes,
        },
    )
}

/// Threads in this process (Linux; 0 elsewhere).
fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, Iterator::count)
}

/// One kibibyte-valued field of `/proc/self/status` (Linux; 0 elsewhere).
pub fn status_kib(field: &str) -> u64 {
    proc_field("/proc/self/status", field)
}

/// Private resident memory (clean plus dirty) of this process in KiB (Linux; 0 elsewhere).
pub fn private_kib() -> u64 {
    proc_field("/proc/self/smaps_rollup", "Private_Clean")
        + proc_field("/proc/self/smaps_rollup", "Private_Dirty")
}

fn proc_field(path: &str, field: &str) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix(field)?.strip_prefix(':')?;
                rest.trim().trim_end_matches("kB").trim().parse().ok()
            })
        })
        .unwrap_or(0)
}

/// Collection pauses observed in this process (`bmux_js` only).
#[derive(Clone, Copy, Debug, Default)]
pub struct Pauses {
    /// Collections.
    pub count: usize,
    /// Median pause.
    pub median: Duration,
    /// Longest pause.
    pub max: Duration,
    /// All pauses together.
    pub total: Duration,
}

thread_local! {
    static PAUSE_START: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Pauses from every thread (a document collects on its worker thread).
static PAUSES: std::sync::Mutex<Vec<Duration>> = std::sync::Mutex::new(Vec::new());

fn pauses() -> std::sync::MutexGuard<'static, Vec<Duration>> {
    PAUSES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(feature = "bmux_js")]
fn observe(event: bmux_web_api::bmux_js::CollectionEvent) {
    match event {
        bmux_web_api::bmux_js::CollectionEvent::Started => {
            PAUSE_START.with(|s| s.set(Some(Instant::now())));
        }
        bmux_web_api::bmux_js::CollectionEvent::Finished { .. } => {
            if let Some(start) = PAUSE_START.with(std::cell::Cell::take) {
                let pause = start.elapsed();
                pauses().push(pause);
            }
        }
    }
}

/// Starts timing `bmux_js` collections (a no-op in builds without it).
pub fn observe_pauses() {
    #[cfg(feature = "bmux_js")]
    let _ = bmux_web_api::bmux_js::set_collection_observer(observe);
}

/// The pauses observed since the last call (and forgets them).
pub fn take_pauses() -> Pauses {
    let mut pauses = std::mem::take(&mut *pauses());
    pauses.sort_unstable();
    Pauses {
        count: pauses.len(),
        median: pauses.get(pauses.len() / 2).copied().unwrap_or_default(),
        max: pauses.last().copied().unwrap_or_default(),
        total: pauses.iter().sum(),
    }
}

/// Anonymous memory and the executable's pages over a measured run: what scales with documents
/// (the private, dirty memory a document adds, sampled at its peak) and what the binary costs once
/// per process (its resident pages, and those the loader dirtied applying relocations).
#[derive(Clone, Copy, Debug, Default)]
pub struct Memory {
    /// Peak growth of `RssAnon` (anonymous resident memory: the cell heap, `malloc`, stacks).
    pub anon_peak_kib: u64,
    /// The executable's resident pages at the end.
    pub exe_resident_kib: u64,
    /// The executable's copied-on-write pages at the end (relocated `.data.rel.ro`, `.got`, data).
    pub exe_dirty_kib: u64,
}

/// Samples `RssAnon` every millisecond on a thread of its own, started before the measured region
/// (so its instructions are not counted) and allocating nothing while it samples.
pub struct MemoryWatch {
    before: u64,
    peak: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// `RssAnon` in KiB, read into a stack buffer (no allocation; Linux, 0 elsewhere).
fn rss_anon_kib() -> u64 {
    use std::io::Read as _;
    let mut buffer = [0_u8; 4096];
    let Ok(mut file) = std::fs::File::open("/proc/self/status") else {
        return 0;
    };
    let mut len = 0;
    while len < buffer.len() {
        match file.read(&mut buffer[len..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => len += n,
        }
    }
    let text = &buffer[..len];
    let Some(at) = text.windows(8).position(|w| w == b"RssAnon:") else {
        return 0;
    };
    text[at + 8..]
        .iter()
        .skip_while(|b| !b.is_ascii_digit())
        .take_while(|b| b.is_ascii_digit())
        .fold(0, |n, b| n * 10 + u64::from(b - b'0'))
}

impl MemoryWatch {
    /// Starts sampling.
    pub fn start() -> Self {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let before = rss_anon_kib();
        let peak = std::sync::Arc::new(AtomicU64::new(before));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let thread = {
            let (peak, stop) = (peak.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    peak.fetch_max(rss_anon_kib(), Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        Self {
            before,
            peak,
            stop,
            thread: Some(thread),
        }
    }

    /// Stops sampling and reads the executable's pages.
    pub fn finish(mut self) -> Memory {
        use std::sync::atomic::Ordering;
        self.peak.fetch_max(rss_anon_kib(), Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let (exe_resident_kib, exe_dirty_kib) = executable_pages();
        Memory {
            anon_peak_kib: self
                .peak
                .load(Ordering::Relaxed)
                .saturating_sub(self.before),
            exe_resident_kib,
            exe_dirty_kib,
        }
    }
}

/// The executable's resident KiB and its copy-on-write (`Anonymous`) KiB, the pages the loader
/// wrote applying relocations, from `/proc/self/smaps`. (`Private_Dirty` would also count a
/// freshly linked binary's page-cache pages not yet written back.)
fn executable_pages() -> (u64, u64) {
    let (Ok(exe), Ok(smaps)) = (
        std::fs::read_link("/proc/self/exe"),
        std::fs::read_to_string("/proc/self/smaps"),
    ) else {
        return (0, 0);
    };
    let exe = exe.to_string_lossy();
    let (mut resident, mut dirty) = (0, 0);
    let mut inside = false;
    for line in smaps.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        if first.contains('-') && first.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            inside = line.ends_with(exe.as_ref());
            continue;
        }
        if !inside {
            continue;
        }
        let kib = |field: &str| {
            line.strip_prefix(field).and_then(|rest| {
                rest.trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
        };
        if let Some(n) = kib("Rss:") {
            resident += n;
        } else if let Some(n) = kib("Anonymous:") {
            dirty += n;
        }
    }
    (resident, dirty)
}

/// A child's measured region, as one line of text (`METRICS` followed by the fields).
pub fn metrics_line(
    name: &str,
    sample: Sample,
    peak_kib: u64,
    (private, retained): (u64, u64),
    gc: Pauses,
    memory: Memory,
) -> String {
    format!(
        "METRICS {name} {} {} {} {peak_kib} {private} {} {:.3} {:.3} {:.3} {retained} {} {} {}",
        sample.instructions,
        sample.allocations,
        sample.allocated_bytes,
        gc.count,
        gc.median.as_secs_f64() * 1000.0,
        gc.max.as_secs_f64() * 1000.0,
        gc.total.as_secs_f64() * 1000.0,
        memory.anon_peak_kib,
        memory.exe_resident_kib,
        memory.exe_dirty_kib,
    )
}

/// A parsed [`metrics_line`].
#[derive(Clone, Debug, Default)]
pub struct Metrics {
    pub name: String,
    pub sample: Sample,
    pub peak_kib: u64,
    pub private_kib: u64,
    /// Private memory still held once the engine (or document) is gone.
    pub retained_kib: u64,
    pub collections: usize,
    pub gc_median_ms: f64,
    pub gc_max_ms: f64,
    pub gc_total_ms: f64,
    /// See [`Memory`] (not gated).
    pub memory: Memory,
}

impl Metrics {
    /// Parses the `METRICS` line in a child's output.
    pub(crate) fn parse(stdout: &str) -> Option<Self> {
        let line = stdout.lines().find(|l| l.starts_with("METRICS "))?;
        let f: Vec<&str> = line.split(' ').collect();
        Some(Self {
            name: f.get(1)?.to_string(),
            sample: Sample {
                instructions: f.get(2)?.parse().ok()?,
                allocations: f.get(3)?.parse().ok()?,
                allocated_bytes: f.get(4)?.parse().ok()?,
            },
            peak_kib: f.get(5)?.parse().ok()?,
            private_kib: f.get(6)?.parse().ok()?,
            retained_kib: f.get(11).and_then(|v| v.parse().ok()).unwrap_or(0),
            collections: f.get(7)?.parse().ok()?,
            gc_median_ms: f.get(8)?.parse().ok()?,
            gc_max_ms: f.get(9)?.parse().ok()?,
            gc_total_ms: f.get(10)?.parse().ok()?,
            memory: Memory {
                anon_peak_kib: f.get(12).and_then(|v| v.parse().ok()).unwrap_or(0),
                exe_resident_kib: f.get(13).and_then(|v| v.parse().ok()).unwrap_or(0),
                exe_dirty_kib: f.get(14).and_then(|v| v.parse().ok()).unwrap_or(0),
            },
        })
    }
}

/// Prints the metrics table header.
pub fn print_header(engine: &str) {
    println!(
        "| workload ({engine}) | instructions (M) | allocator calls | allocated MiB | peak KiB | anon peak KiB | private KiB | retained KiB | collections | GC median / max ms | exe resident / dirty KiB |"
    );
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
}

/// Prints one metrics table row.
#[allow(clippy::cast_precision_loss)] // Counts far below 2^52.
pub fn print_row(m: &Metrics) {
    println!(
        "| {} | {:.1} | {} | {:.1} | {} | {} | {} | {} | {} | {:.2} / {:.2} | {} / {} |",
        m.name,
        m.sample.instructions as f64 / 1e6,
        m.sample.allocations,
        m.sample.allocated_bytes as f64 / f64::from(1 << 20),
        m.peak_kib,
        m.memory.anon_peak_kib,
        m.private_kib,
        m.retained_kib,
        m.collections,
        m.gc_median_ms,
        m.gc_max_ms,
        m.memory.exe_resident_kib,
        m.memory.exe_dirty_kib,
    );
}

/// A committed baseline: `name instructions allocations` per line, `#` comments.
pub fn read_baseline(path: &str) -> Vec<(String, u64, u64)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some((
                f.next()?.to_string(),
                f.next()?.parse().ok()?,
                f.next()?.parse().ok()?,
            ))
        })
        .collect()
}

/// Writes a baseline from measured metrics.
pub fn write_baseline(path: &str, header: &str, measured: &[Metrics]) {
    let mut text = String::new();
    for line in header.lines() {
        let _ = writeln!(text, "# {line}");
    }
    let _ = writeln!(text, "# name instructions allocator-calls");
    for m in measured {
        let _ = writeln!(
            text,
            "{} {} {}",
            m.name, m.sample.instructions, m.sample.allocations
        );
    }
    std::fs::write(path, text).expect("write baseline");
    println!("wrote {path}");
}

/// Compares measured metrics with a baseline; returns the regressions beyond [`TOLERANCE`]
/// (and prints every comparison).
#[allow(clippy::cast_precision_loss)] // Counts far below 2^52.
pub fn check_baseline(path: &str, measured: &[Metrics]) -> Vec<String> {
    let baseline = read_baseline(path);
    let mut regressions = Vec::new();
    println!("| workload | instructions vs baseline | allocator calls vs baseline |");
    println!("| --- | ---: | ---: |");
    for m in measured {
        let Some((_, instructions, allocations)) = baseline.iter().find(|(n, ..)| *n == m.name)
        else {
            println!("| {} | not in baseline | |", m.name);
            continue;
        };
        let change = |now: u64, then: u64| {
            if then == 0 {
                0.0
            } else {
                now as f64 / then as f64 - 1.0
            }
        };
        // A machine without a hardware counter measures 0 instructions: skip that check.
        let di = if m.sample.instructions == 0 {
            0.0
        } else {
            change(m.sample.instructions, *instructions)
        };
        let da = change(m.sample.allocations, *allocations);
        println!("| {} | {:+.2}% | {:+.2}% |", m.name, di * 100.0, da * 100.0);
        if di > TOLERANCE {
            regressions.push(format!(
                "{}: instructions {} -> {} ({:+.2}%)",
                m.name,
                instructions,
                m.sample.instructions,
                di * 100.0
            ));
        }
        if da > TOLERANCE {
            regressions.push(format!(
                "{}: allocator calls {} -> {} ({:+.2}%)",
                m.name,
                allocations,
                m.sample.allocations,
                da * 100.0
            ));
        }
    }
    regressions
}

/// Runs this binary as a child with `args` and returns its stdout (panics on failure).
pub fn run_child(args: &[&str]) -> String {
    let output = std::process::Command::new(std::env::current_exe().expect("bench binary"))
        .args(args)
        .output()
        .expect("child process");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "child {args:?} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// `(symbol, weight)` from `perf report --sort symbol --stdio -q` output: samples with `-n`, or
/// the cycles they stand for with `-F period,sym`.
pub fn parse_report(report: &str) -> Vec<(String, u64)> {
    report
        .lines()
        .filter_map(|line| {
            // `Overhead Samples Symbol` (`-n`) or `Period Symbol` (`-F period,sym`).
            let line = line.trim();
            let rest = line
                .split_once('%')
                .map_or(line, |(_, rest)| rest)
                .trim_start();
            let (count, symbol) = rest.split_once(char::is_whitespace)?;
            let count = count.parse().ok()?;
            let symbol = symbol
                .trim()
                .trim_start_matches("[.]")
                .trim_start_matches("[k]")
                .trim();
            // perf pads the symbol column and appends `-` columns.
            let symbol = symbol.split("   ").next().unwrap_or(symbol).trim();
            Some((symbol.to_string(), count))
        })
        .collect()
}

/// Per-subsystem grouping of profile samples: `(subsystem, percent)`, largest first. Symbol
/// names are matched by module path.
#[allow(clippy::cast_precision_loss)] // Sample counts far below 2^52.
pub fn group_profile(samples: &[(String, u64)]) -> Vec<(&'static str, f64)> {
    let total = samples.iter().map(|(_, n)| n).sum::<u64>().max(1) as f64;
    let mut groups: Vec<(&'static str, f64)> = Vec::new();
    for (symbol, count) in samples {
        let percent = *count as f64 * 100.0 / total;
        let group = subsystem(symbol);
        if let Some(entry) = groups.iter_mut().find(|(g, _)| *g == group) {
            entry.1 += percent;
        } else {
            groups.push((group, percent));
        }
    }
    groups.sort_by(|a, b| b.1.total_cmp(&a.1));
    groups
}

/// The subsystem a profiled symbol belongs to.
fn subsystem(symbol: &str) -> &'static str {
    // First match wins. `Runtime` methods live in several modules but demangle as
    // `<bmux_js::runtime::Runtime>::name`, so they are matched by name.
    const RULES: &[(&str, &[&str])] = &[
        (
            "allocator",
            &[
                "malloc",
                "_int_free",
                "cfree",
                "unlink_chunk",
                "realloc",
                "calloc",
                "__rust_alloc",
                "__rust_dealloc",
                "__rust_realloc",
                "CountingAllocator",
                "memalign",
                "RawVecInner>::finish_grow",
            ],
        ),
        (
            "memcpy/memset",
            &["memcpy", "memmove", "memset", "memcmp", "memchr"],
        ),
        (
            "parse",
            &["bmux_js::parser", "bmux_js::lexer", "bmux_js::ast"],
        ),
        ("compile", &["bmux_js::compiler", "bmux_js::bytecode"]),
        ("code cache", &["bmux_js::code_cache"]),
        (
            "gc",
            &[
                "bmux_js::heap",
                "sweep_names",
                "Runtime>::gc",
                "Runtime>::mark_roots",
                "Object>::trim",
            ],
        ),
        ("regexp", &["bmux_js::regexp", "builtins::regexp"]),
        (
            "strings",
            &[
                "bmux_js::string",
                "bmux_js::atoms",
                "builtins::string",
                "Value>::str",
            ],
        ),
        (
            "value representation",
            &[
                "bmux_js::value::",
                "[bmux_js::value::Val]",
                "bmux_js::host::Slot",
            ],
        ),
        (
            "property access",
            &[
                "bmux_js::object",
                "bmux_js::shape",
                "get_with_receiver",
                "ordinary_get",
                "ordinary_set",
                "ordinary_has",
                "define_own_property",
                "to_property_key",
                "set_prop",
                "get_prop",
                "get_elem",
                "set_elem",
                "global_ic",
                "for_in",
                "own_keys",
                "materialize_prototype",
            ],
        ),
        (
            "dispatch",
            &[
                "Runtime>::exec",
                "push_closure_frame",
                "Runtime>::run_frames",
                "Runtime>::pop_frame",
            ],
        ),
        (
            "native calls",
            &[
                "bmux_js::builtins",
                "call_native",
                "Runtime>::call",
                "Runtime>::construct",
                "host_fn",
            ],
        ),
        ("runtime (other)", &["bmux_js::"]),
        (
            "quickjs",
            &["JS_", "js_", "rquickjs", "__JS_", "lre_", "dbuf_"],
        ),
        ("dom bridge", &["bmux_web_api"]),
        ("dom", &["bmux_dom"]),
        ("html parse", &["bmux_html_parser"]),
        ("style", &["bmux_css"]),
        ("layout", &["bmux_layout", "bmux_text"]),
        (
            "paint",
            &[
                "bmux_paint",
                "bmux_raster",
                "bmux_canvas",
                "bmux_svg",
                "PaintSource",
            ],
        ),
        ("fonts", &["bmux_fonts", "std::path", "std::fs"]),
        (
            "worker handoff",
            &[
                "std::thread",
                "std::sync::mpmc",
                "run_worker",
                "Document>::next_wake",
            ],
        ),
        ("html host", &["bmux_html"]),
        (
            "hashing / collections",
            &["hashbrown", "core::hash", "alloc::collections"],
        ),
    ];
    for (group, needles) in RULES {
        if needles.iter().any(|n| symbol.contains(n)) {
            return group;
        }
    }
    "other"
}

/// A `CODE` line with `bmux_js`'s compiled code counters for this process (empty without
/// `bmux_js`): functions, instructions, instruction bytes, wide instructions, the rest of
/// the compiled form, and inline cache bytes allocated.
pub fn code_line(name: &str) -> String {
    #[cfg(feature = "bmux_js")]
    {
        let s = bmux_web_api::bmux_js::code_stats::read();
        format!(
            "CODE {name} {} {} {} {} {} {} {} {}",
            s.functions,
            s.instructions,
            s.code_bytes,
            s.wide,
            s.meta_bytes,
            s.feedback_bytes,
            s.placeholders,
            s.placeholder_bytes
        )
    }
    #[cfg(not(feature = "bmux_js"))]
    {
        let _ = name;
        String::new()
    }
}

/// Prints the `CODE` line of a child's output as a table row, if there is one.
pub fn print_code_row(stdout: &str) {
    let Some(line) = stdout.lines().find(|l| l.starts_with("CODE ")) else {
        return;
    };
    let f: Vec<&str> = line.split(' ').collect();
    let n = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    #[allow(clippy::cast_precision_loss)] // Display only.
    let per = if n(3) == 0 {
        0.0
    } else {
        n(4) as f64 / n(3) as f64
    };
    println!(
        "CODE {}: {} functions, {} instructions, {:.1} KiB instructions ({per:.2} bytes each, {} wide), {:.1} KiB tables, {:.1} KiB feedback; {} placeholders, {:.1} KiB",
        f.get(1).unwrap_or(&""),
        n(2),
        n(3),
        n(4) as f64 / 1024.0,
        n(5),
        n(6) as f64 / 1024.0,
        n(7) as f64 / 1024.0,
        n(8),
        n(9) as f64 / 1024.0,
    );
}
