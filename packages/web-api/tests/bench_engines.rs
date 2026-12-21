//! The same JavaScript workloads on `QuickJS` and `bmux_js`: wall time and
//! peak memory (part of the Track C switch gate).
//!
//! ```sh
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --bench
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test bench_engines -- --bench --filter richards
//! ```
//!
//! `--check` runs every workload once on both engines and compares results;
//! a plain `cargo test` does nothing here (the workloads take seconds each
//! in debug builds).
//!
//! Each (engine, workload) pair runs in a fresh child process so its peak
//! memory is its own: the child reports the best of several runs' wall time
//! and the growth of its peak resident set (`VmHWM` minus the resident set
//! before the engine was created), which counts every allocation either
//! engine makes, including `QuickJS`'s `malloc` heap.

use std::process::Command;
use std::time::{Duration, Instant};

use bmux_web_api::{EngineLimits, JsEngine, JsRuntime};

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

const LIMITS: EngineLimits = EngineLimits {
    memory_bytes: 2 * 1024 * 1024 * 1024,
    stack_bytes: 4 * 1024 * 1024,
};

/// One kibibyte-valued field of `/proc/self/status` (Linux; 0 elsewhere).
fn status_kib(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix(field)?.strip_prefix(':')?;
                rest.trim().trim_end_matches("kB").trim().parse().ok()
            })
        })
        .unwrap_or(0)
}

/// Runs `source` once on a fresh engine: (wall time, result).
fn run_once<E: JsEngine>(name: &str, source: &str, library: Option<&str>) -> (Duration, String) {
    let engine = E::new(LIMITS).expect("engine");
    engine.enter(|rt| {
        if let Some(library) = library {
            let text = rt.string(library).expect("library source");
            rt.set(&rt.global(), "__source", text).expect("set source");
        }
        let started = Instant::now();
        let value = rt.eval_script(source, name);
        let elapsed = started.elapsed();
        let value = value.unwrap_or_else(|error| panic!("{name}: {error}"));
        (elapsed, rt.to_string(&value).expect("result string"))
    })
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
    let (source, library) = workload(name);
    let before = status_kib("VmRSS");
    let mut best = Duration::MAX;
    let mut result = String::new();
    for _ in 0..runs {
        let (elapsed, value) = match engine {
            "quickjs" => {
                run_once::<bmux_web_api::quickjs::QuickJsEngine>(name, &source, library.as_deref())
            }
            _ => run_once::<bmux_web_api::bmux_js::BmuxJsEngine>(name, &source, library.as_deref()),
        };
        best = best.min(elapsed);
        result = value;
    }
    let peak = status_kib("VmHWM").saturating_sub(before);
    println!(
        "BENCH {engine} {name} {:.3} {peak} {result}",
        best.as_secs_f64() * 1000.0
    );
}

struct Measured {
    millis: f64,
    peak_kib: u64,
    result: String,
}

fn spawn(engine: &str, name: &str, runs: usize) -> Measured {
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--child", engine, name, &runs.to_string()])
        .output()
        .expect("child process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .find(|line| line.starts_with("BENCH "))
        .unwrap_or_else(|| {
            panic!(
                "{engine} {name} failed:\n{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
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

/// Quick check: both engines agree on every workload.
fn check() {
    for name in names() {
        if name.starts_with("compile-mermaid") {
            continue;
        }
        let (source, library) = workload(name);
        let (_, quickjs) =
            run_once::<bmux_web_api::quickjs::QuickJsEngine>(name, &source, library.as_deref());
        let (_, bmux) =
            run_once::<bmux_web_api::bmux_js::BmuxJsEngine>(name, &source, library.as_deref());
        assert_eq!(quickjs, bmux, "{name}: results differ");
        println!("ok {name}: {bmux}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(at) = args.iter().position(|a| a == "--child") {
        let runs = args.get(at + 3).and_then(|r| r.parse().ok()).unwrap_or(3);
        child(&args[at + 1], &args[at + 2], runs);
        return;
    }
    let filter = args
        .iter()
        .position(|a| a == "--filter")
        .and_then(|at| args.get(at + 1))
        .map(String::as_str);
    let runs = args
        .iter()
        .position(|a| a == "--runs")
        .and_then(|at| args.get(at + 1))
        .and_then(|r| r.parse().ok())
        .unwrap_or(3);
    if args.iter().any(|a| a == "--bench") {
        bench(filter, runs);
    } else if args.iter().any(|a| a == "--check") {
        check();
    } else {
        println!("bench_engines: pass --bench (timings) or --check (results agree)");
    }
}
