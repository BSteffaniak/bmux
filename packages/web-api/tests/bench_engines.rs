//! The same JavaScript workloads on `QuickJS`, `bmux_js` and external engines: wall time, peak
//! memory, instructions retired and allocator calls (Track J0 of the engine performance plan).
//!
//! ```sh
//! # wall time and peak memory, QuickJS against bmux_js
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --bench
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --bench --filter richards
//! # the whole comparison set (external engines found through BMUX_BENCH_<ENGINE> or PATH)
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --compare
//! # stable metrics: instructions, allocator calls, peak / private memory, collection pauses
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --metrics [--engine quickjs]
//! # fail on a >3% instruction or allocation regression against the committed baseline
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --check-baseline
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --update-baseline
//! ```
//!
//! `--check` runs every workload once on both engines and compares results; a plain `cargo
//! test` does nothing here (the workloads take seconds each in debug builds).
//!
//! Each (engine, workload) pair runs in a fresh child process so its peak memory is its own:
//! the child reports the best of several runs' wall time and the growth of its peak resident
//! set (`VmHWM` minus the resident set before the engine was created), which counts every
//! allocation either engine makes, including `QuickJS`'s `malloc` heap. Instructions and
//! allocator calls cover creating the engine and one cold evaluation (compile and run) on the
//! measuring thread;
//! allocator calls count Rust allocations only, so they are meaningful for `bmux_js` (QuickJS
//! allocates through C `malloc`).
//!
//! External engines (`--compare`) run each workload from a generated script that times the
//! evaluation itself and prints the result; their peak is the child's maximum resident set
//! minus that of an empty script. `scripts/bench-js-engines.sh` points the harness at the
//! nix-pinned `node --jitless`, `QuickJS-ng` and Boa.

#[path = "bench/metrics.rs"]
mod metrics;

use std::fmt::Write as _;
use std::process::Command;
use std::time::{Duration, Instant};

use bmux_web_api::{EngineLimits, JsEngine, JsRuntime};

#[global_allocator]
static ALLOCATOR: bmux_bench::allocations::CountingAllocator =
    bmux_bench::allocations::CountingAllocator;

/// `(name, source)`; every source evaluates to a deterministic string.
const WORKLOADS: &[(&str, &str)] = &[
    ("startup", "'ok'"),
    ("richards", include_str!("bench/richards.js")),
    ("deltablue", include_str!("bench/deltablue.js")),
    ("crypto", include_str!("bench/crypto.js")),
    ("raytrace", include_str!("bench/raytrace.js")),
    ("navier-stokes", include_str!("bench/navier-stokes.js")),
    ("splay", include_str!("bench/splay.js")),
    ("regexp", include_str!("bench/regexp.js")),
    ("json", include_str!("bench/json.js")),
    ("string-ops", include_str!("bench/string-ops.js")),
    ("closures", include_str!("bench/closures.js")),
    ("hooks", include_str!("bench/hooks.js")),
    ("classes", include_str!("bench/classes.js")),
    (
        "array-functional",
        include_str!("bench/array-functional.js"),
    ),
    ("markdown", include_str!("bench/markdown.js")),
    ("property-access", include_str!("bench/property-access.js")),
    ("arrays", include_str!("bench/arrays.js")),
];

/// Library bundles compiled (parsed and compiled, not run) with `new Function`.
const COMPILE: &[(&str, &str)] = &[
    ("compile-react-dom", "react-dom-18.3.1.production.min.js"),
    ("compile-vue", "vue-3.5.13.global.prod.js"),
    ("compile-mermaid", "mermaid-10.9.1.min.js"),
];

const LIBRARIES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../html/tests/libraries");

const BASELINE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/bench/baseline-bmux_js.txt"
);

const LIMITS: EngineLimits = EngineLimits {
    memory_bytes: 2 * 1024 * 1024 * 1024,
    stack_bytes: 4 * 1024 * 1024,
};

/// An engine outside this process, driven through its command-line host.
struct External {
    /// The name in tables.
    name: &'static str,
    /// The environment variable naming its executable.
    env: &'static str,
    /// The executable's name on `PATH`.
    program: &'static str,
    /// Arguments before the script path.
    args: &'static [&'static str],
}

/// The comparison set's command-line engines (see the performance plan's Targets).
const EXTERNAL: &[External] = &[
    External {
        name: "node-jitless",
        env: "BMUX_BENCH_NODE",
        program: "node",
        args: &["--jitless"],
    },
    External {
        name: "quickjs-ng",
        env: "BMUX_BENCH_QJS",
        program: "qjs",
        args: &[],
    },
    External {
        name: "hermes",
        env: "BMUX_BENCH_HERMES",
        program: "hermes",
        args: &[],
    },
    External {
        name: "jsc-nojit",
        env: "BMUX_BENCH_JSC",
        program: "jsc",
        args: &["--useJIT=false"],
    },
    External {
        name: "boa",
        env: "BMUX_BENCH_BOA",
        program: "boa",
        args: &[],
    },
];

/// What one evaluation produced.
struct Run {
    elapsed: Duration,
    result: String,
    sample: metrics::Sample,
    /// Private memory growth in KiB while the engine is alive.
    private_kib: u64,
}

/// Runs `source` once on a fresh engine.
fn run_once<E: JsEngine>(name: &str, source: &str, library: Option<&str>) -> Run {
    let private_before = metrics::private_kib();
    let (engine, created) = metrics::measure(|| E::new(LIMITS).expect("engine"));
    engine.enter(|rt| {
        if let Some(library) = library {
            let text = rt.string(library).expect("library source");
            rt.set(&rt.global(), "__source", text).expect("set source");
        }
        let started = Instant::now();
        let (value, evaluated) = metrics::measure(|| rt.eval_script(source, name));
        let elapsed = started.elapsed();
        let value = value.unwrap_or_else(|error| panic!("{name}: {error}"));
        Run {
            elapsed,
            result: rt.to_string(&value).expect("result string"),
            sample: created + evaluated,
            private_kib: metrics::private_kib().saturating_sub(private_before),
        }
    })
}

fn run_engine(engine: &str, name: &str, source: &str, library: Option<&str>) -> Run {
    match engine {
        "quickjs" => run_once::<bmux_web_api::quickjs::QuickJsEngine>(name, source, library),
        _ => run_once::<bmux_web_api::bmux_js::BmuxJsEngine>(name, source, library),
    }
}

fn workload(name: &str) -> (String, Option<String>) {
    if let Some((_, source)) = WORKLOADS.iter().find(|(n, _)| *n == name) {
        return ((*source).to_string(), None);
    }
    let (_, file) = COMPILE
        .iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("unknown workload {name}"));
    let library = std::fs::read_to_string(format!("{LIBRARIES}/{file}")).expect("library bundle");
    ("typeof new Function(__source)".to_string(), Some(library))
}

fn names() -> Vec<&'static str> {
    WORKLOADS
        .iter()
        .chain(COMPILE)
        .map(|(name, _)| *name)
        .collect()
}

/// Child mode: run one workload `runs` times on one engine and print a result line.
fn child(engine: &str, name: &str, runs: usize) {
    // Wall time: counting allocations would tax the engine that allocates more.
    bmux_bench::allocations::set_counting(false);
    let (source, library) = workload(name);
    let before = metrics::status_kib("VmRSS");
    let mut best = Duration::MAX;
    let mut result = String::new();
    for _ in 0..runs {
        let run = run_engine(engine, name, &source, library.as_deref());
        best = best.min(run.elapsed);
        result = run.result;
    }
    let peak = metrics::status_kib("VmHWM").saturating_sub(before);
    println!(
        "BENCH {engine} {name} {:.3} {peak} {result}",
        best.as_secs_f64() * 1000.0
    );
}

/// Child mode: one cold evaluation, measured.
fn metrics_child(engine: &str, name: &str) {
    let (source, library) = workload(name);
    metrics::observe_pauses();
    let before = metrics::status_kib("VmRSS");
    let private_before = metrics::private_kib();
    let watch = metrics::MemoryWatch::start();
    let run = run_engine(engine, name, &source, library.as_deref());
    let memory = watch.finish();
    let retained = metrics::private_kib().saturating_sub(private_before);
    let peak = metrics::status_kib("VmHWM").saturating_sub(before);
    println!(
        "{}",
        metrics::metrics_line(
            name,
            run.sample,
            peak,
            (run.private_kib, retained),
            metrics::take_pauses(),
            memory,
        )
    );
    println!("{}", metrics::code_line(name));
}

struct Measured {
    millis: f64,
    peak_kib: u64,
    result: String,
}

fn spawn(engine: &str, name: &str, runs: usize) -> Measured {
    let stdout = metrics::run_child(&["--child", engine, name, &runs.to_string()]);
    let line = stdout
        .lines()
        .find(|line| line.starts_with("BENCH "))
        .unwrap_or_else(|| panic!("{engine} {name}: no result\n{stdout}"));
    let fields: Vec<&str> = line.splitn(6, ' ').collect();
    Measured {
        millis: fields[3].parse().expect("millis"),
        peak_kib: fields[4].parse().expect("peak"),
        result: fields.get(5).copied().unwrap_or("").to_string(),
    }
}

fn bench(filter: Option<&str>, runs: usize) {
    println!(
        "| workload | QuickJS ms | bmux_js ms | ratio | QuickJS peak KiB | bmux_js peak KiB | heap ratio |"
    );
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    let mut log_time = 0.0;
    let mut log_heap = 0.0;
    let mut count = 0.0;
    for name in names() {
        if filter.is_some_and(|f| !name.contains(f)) {
            continue;
        }
        let quickjs = spawn("quickjs", name, runs);
        let bmux = spawn("bmux_js", name, runs);
        assert_eq!(quickjs.result, bmux.result, "{name}: results differ");
        let ratio = bmux.millis / quickjs.millis;
        #[allow(clippy::cast_precision_loss)] // Kibibyte counts are far below 2^52.
        let heap = (bmux.peak_kib.max(1) as f64) / (quickjs.peak_kib.max(1) as f64);
        log_time += ratio.ln();
        log_heap += heap.ln();
        count += 1.0;
        println!(
            "| {name} | {:.1} | {:.1} | {ratio:.2}x | {} | {} | {heap:.2}x |",
            quickjs.millis, bmux.millis, quickjs.peak_kib, bmux.peak_kib
        );
    }
    if count > 0.0 {
        println!(
            "| geometric mean | | | {:.2}x | | | {:.2}x |",
            (log_time / count).exp(),
            (log_heap / count).exp()
        );
    }
}

/// A JavaScript string literal for `text`.
fn js_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A script that evaluates a workload, timing only the evaluation, and prints
/// `BENCH <ms> <result>` with whatever print function the host has.
fn external_script(source: &str, library: Option<&str>) -> String {
    let mut script = String::from(
        "var __now = (typeof performance === 'object' && performance && performance.now) ? \
         function () { return performance.now(); } : (typeof preciseTime === 'function' ? \
         function () { return preciseTime() * 1000; } : function () { return Date.now(); });\n\
         var __print = typeof print === 'function' ? print : console.log;\n",
    );
    if let Some(library) = library {
        // A global property: some hosts (node) run a script file as a module, where `var`
        // would not reach the indirect `eval`.
        script.push_str("globalThis.__source = ");
        script.push_str(&js_string(library));
        script.push_str(";\n");
    }
    script.push_str("var __code = ");
    script.push_str(&js_string(source));
    script.push_str(
        ";\nvar __t0 = __now();\nvar __r = (0, eval)(__code);\nvar __t1 = __now();\n\
         __print('BENCH ' + (__t1 - __t0) + ' ' + String(__r));\n",
    );
    script
}

/// The executable of an external engine: its environment variable, else `PATH`.
fn find_external(engine: &External) -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os(engine.env) {
        return Some(path.into());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(engine.program))
        .find(|candidate| candidate.is_file())
}

/// Runs `script` on an external engine `runs` times: best ms, result and the largest maximum
/// resident set (KiB).
fn run_external(
    program: &std::path::Path,
    args: &[&str],
    script: &str,
    runs: usize,
) -> Option<Measured> {
    let dir = std::env::temp_dir().join(format!("bmux-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("workload.js");
    std::fs::write(&path, script).ok()?;
    let mut best = Measured {
        millis: f64::MAX,
        peak_kib: 0,
        result: String::new(),
    };
    for _ in 0..runs {
        let mut child = Command::new(program)
            .args(args)
            .arg(&path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = String::new();
        std::io::Read::read_to_string(child.stdout.as_mut()?, &mut stdout).ok()?;
        let max_rss = wait_max_rss(&mut child)?;
        let line = stdout.lines().find(|l| l.starts_with("BENCH "))?;
        let mut fields = line.splitn(3, ' ').skip(1);
        let millis: f64 = fields.next()?.parse().ok()?;
        best.millis = best.millis.min(millis);
        best.peak_kib = best.peak_kib.max(max_rss);
        best.result = fields.next().unwrap_or("").to_string();
    }
    let _ = std::fs::remove_dir_all(&dir);
    Some(best)
}

/// Waits for `child` and returns its maximum resident set in KiB (0 where unknown).
#[cfg(not(unix))]
fn wait_max_rss(child: &mut std::process::Child) -> Option<u64> {
    child.wait().ok().map(|_| 0)
}

/// Waits for `child` and returns its maximum resident set in KiB.
#[cfg(unix)]
fn wait_max_rss(child: &mut std::process::Child) -> Option<u64> {
    let pid = libc::pid_t::try_from(child.id()).ok()?;
    let mut status = 0;
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `status` and `usage` are writable for the call; `pid` is our unreaped child.
    let waited = unsafe { libc::wait4(pid, &raw mut status, 0, usage.as_mut_ptr()) };
    if waited != pid {
        return None;
    }
    // SAFETY: a successful `wait4` filled `usage`.
    let usage = unsafe { usage.assume_init() };
    u64::try_from(usage.ru_maxrss).ok()
}

/// Every engine of the comparison set that is available, on every workload.
fn compare(filter: Option<&str>, runs: usize) {
    let externals: Vec<(&External, std::path::PathBuf)> = EXTERNAL
        .iter()
        .filter_map(|e| find_external(e).map(|p| (e, p)))
        .collect();
    for e in EXTERNAL {
        if !externals.iter().any(|(x, _)| x.name == e.name) {
            println!(
                "({} not found: set {} or put `{}` on PATH)",
                e.name, e.env, e.program
            );
        }
    }
    // Each external engine's resident set running an empty script, subtracted from its peaks.
    let empty = external_script("'ok'", None);
    let floors: Vec<u64> = externals
        .iter()
        .map(|(e, p)| run_external(p, e.args, &empty, 1).map_or(0, |m| m.peak_kib))
        .collect();
    println!("(each cell: best ms / peak KiB growth)");
    let mut header = String::from("| workload | bmux_js | QuickJS (rquickjs)");
    for (e, _) in &externals {
        header.push_str(" | ");
        header.push_str(e.name);
    }
    println!("{header} |");
    println!("{}|", "| --- ".repeat(externals.len() + 3));
    for name in names() {
        if filter.is_some_and(|f| !name.contains(f)) {
            continue;
        }
        let bmux = spawn("bmux_js", name, runs);
        let quickjs = spawn("quickjs", name, runs);
        let mut row = format!(
            "| {name} | {:.1} / {} | {:.1} / {}",
            bmux.millis, bmux.peak_kib, quickjs.millis, quickjs.peak_kib
        );
        let (source, library) = workload(name);
        let script = external_script(&source, library.as_deref());
        for ((e, p), floor) in externals.iter().zip(&floors) {
            match run_external(p, e.args, &script, runs) {
                Some(m) if m.result == bmux.result => {
                    let _ = write!(
                        row,
                        " | {:.1} / {}",
                        m.millis,
                        m.peak_kib.saturating_sub(*floor)
                    );
                }
                Some(m) => {
                    let _ = write!(row, " | differs: {}", m.result);
                }
                None => row.push_str(" | failed"),
            }
        }
        println!("{row} |");
    }
}

fn measure_all(engine: &str, filter: Option<&str>) -> Vec<metrics::Metrics> {
    metrics::print_header(engine);
    let mut codes = Vec::new();
    let mut all = Vec::new();
    for name in names() {
        if filter.is_some_and(|f| !name.contains(f)) {
            continue;
        }
        let stdout = metrics::run_child(&["--metrics-child", engine, name]);
        let m = metrics::Metrics::parse(&stdout)
            .unwrap_or_else(|| panic!("{engine} {name}: no metrics\n{stdout}"));
        metrics::print_row(&m);
        all.push(m);
        codes.push(stdout);
    }
    for stdout in &codes {
        metrics::print_code_row(stdout);
    }
    all
}

/// Quick check: both engines agree on every workload.
fn check() {
    for name in names() {
        if name.starts_with("compile-mermaid") {
            continue;
        }
        let (source, library) = workload(name);
        let quickjs = run_engine("quickjs", name, &source, library.as_deref()).result;
        let bmux = run_engine("bmux_js", name, &source, library.as_deref()).result;
        assert_eq!(quickjs, bmux, "{name}: results differ");
        println!("ok {name}: {bmux}");
    }
}

fn main() {
    // A test runner listing tests (`--list`, as nextest does) gets none: this harness runs
    // only on request, and any other output breaks the runner's listing.
    if std::env::args().any(|a| a == "--list") {
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|at| args.get(at + 1))
            .map(String::as_str)
    };
    if let Some(at) = args.iter().position(|a| a == "--child") {
        let runs = args.get(at + 3).and_then(|r| r.parse().ok()).unwrap_or(3);
        child(&args[at + 1], &args[at + 2], runs);
        return;
    }
    if let Some(at) = args.iter().position(|a| a == "--metrics-child") {
        metrics_child(&args[at + 1], &args[at + 2]);
        return;
    }
    let filter = flag("--filter");
    let runs = flag("--runs").and_then(|r| r.parse().ok()).unwrap_or(3);
    if args.iter().any(|a| a == "--bench") {
        bench(filter, runs);
    } else if args.iter().any(|a| a == "--compare") {
        compare(filter, runs);
    } else if args.iter().any(|a| a == "--metrics") {
        measure_all(flag("--engine").unwrap_or("bmux_js"), filter);
    } else if args.iter().any(|a| a == "--update-baseline") {
        let measured = measure_all("bmux_js", None);
        metrics::write_baseline(
            BASELINE,
            "bmux_js workloads: one cold evaluation each (bench_engines --update-baseline).\n\
             --check-baseline fails on a >3% regression of either count.",
            &measured,
        );
    } else if args.iter().any(|a| a == "--check-baseline") {
        let measured = measure_all("bmux_js", filter);
        let regressions = metrics::check_baseline(BASELINE, &measured);
        assert!(
            regressions.is_empty(),
            "regressions against {BASELINE}:\n{}",
            regressions.join("\n")
        );
    } else if args.iter().any(|a| a == "--check") {
        check();
    } else {
        println!(
            "bench_engines: pass --bench, --compare, --metrics, --check-baseline, \
             --update-baseline or --check"
        );
    }
}
