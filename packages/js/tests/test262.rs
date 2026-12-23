//! A test262 runner for the vendored subset in `tests/test262.bundle.gz` (rebuilt by
//! `tools/bundle_test262.rs`).
//!
//! ```sh
//! cargo test -p bmux_js --test test262                       # 1-in-16 sample vs the baseline
//! cargo test -p bmux_js --release --test test262 -- --all    # every vendored test
//! cargo test -p bmux_js --test test262 -- --update-baseline  # record passing tests
//! cargo test -p bmux_js --test test262 -- --filter built-ins/JSON --verbose
//! cargo test -p bmux_js --test test262 -- --parse-only       # syntax / early errors only
//! BMUX_JS_GC_STRESS=16384 cargo test -p bmux_js --release --test test262 -- --all
//! BMUX_JS_TEST262_WHY=1 cargo test -p bmux_js --test test262 -- --filter built-ins/JSON  # errors
//! BMUX_JS_REALM_IMAGE=1 cargo test -p bmux_js --release --test test262 -- --all  # copied realms
//! ```
//!
//! `BMUX_JS_GC_STRESS=<bytes>` collects after every that many allocated bytes, which turns
//! missing GC roots into failures. `BMUX_JS_REALM_IMAGE=1` runs every test on a frozen atom
//! base, so (but for the first) in a realm copied from the process's realm image.
//!
//! The run fails when a test listed in `tests/test262-baseline.txt` no longer passes, so the
//! baseline only ever lists tests that really pass.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use bmux_js::parser::{ParseOptions, parse};
use bmux_js::{Runtime, RuntimeOptions};

#[derive(Debug, Default)]
struct Meta {
    includes: Vec<String>,
    flags: BTreeSet<String>,
    features: Vec<String>,
    negative_phase: Option<String>,
    negative_type: Option<String>,
}

fn parse_list(value: &str) -> Vec<String> {
    let v = value.trim();
    let v = v
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(v);
    v.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_meta(src: &str) -> Meta {
    let mut meta = Meta::default();
    let Some(start) = src.find("/*---") else {
        return meta;
    };
    let Some(end) = src[start..].find("---*/") else {
        return meta;
    };
    let yaml = &src[start + 5..start + end];
    let mut current_list: Option<&str> = None;
    let mut in_negative = false;
    // Some tests use CR-only line terminators.
    for line in yaml.split(['\n', '\r']) {
        let trimmed = line.trim();
        if let Some(item) = trimmed.strip_prefix("- ") {
            match current_list {
                Some("includes") => meta.includes.push(item.trim().to_string()),
                Some("flags") => {
                    meta.flags.insert(item.trim().to_string());
                }
                Some("features") => meta.features.push(item.trim().to_string()),
                _ => {}
            }
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if in_negative && indented {
            match key {
                "phase" => meta.negative_phase = Some(value.to_string()),
                "type" => meta.negative_type = Some(value.to_string()),
                _ => {}
            }
            continue;
        }
        if indented {
            continue;
        }
        in_negative = key == "negative";
        current_list = None;
        match key {
            "includes" | "flags" | "features" => {
                if value.is_empty() {
                    current_list = Some(match key {
                        "includes" => "includes",
                        "flags" => "flags",
                        _ => "features",
                    });
                } else {
                    let items = parse_list(value);
                    match key {
                        "includes" => meta.includes = items,
                        "flags" => meta.flags = items.into_iter().collect(),
                        _ => meta.features = items,
                    }
                }
            }
            _ => {}
        }
    }
    meta
}

fn is_fixture(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|n| n.contains("_FIXTURE"))
}

/// Reads the bundle: gzip of repeated `u32 path length, path, u32 data length, data` (little
/// endian), in the order the tests are run.
fn load_bundle() -> Vec<(String, String)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/test262.bundle.gz");
    let gz = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let raw =
        switchy_deflate::decompress(switchy_deflate::Format::Gzip, &gz, 1 << 30).expect("bundle");
    let mut out = Vec::new();
    let mut i = 0;
    let take = |i: &mut usize| -> Vec<u8> {
        let n = u32::from_le_bytes(raw[*i..*i + 4].try_into().expect("length")) as usize;
        let v = raw[*i + 4..*i + 4 + n].to_vec();
        *i += 4 + n;
        v
    };
    while i < raw.len() {
        let name = String::from_utf8(take(&mut i)).expect("path");
        let data = String::from_utf8(take(&mut i)).expect("utf-8 test source");
        out.push((name, data));
    }
    out
}

/// Joins `dir` and a relative module specifier, resolving `.` and `..`.
fn resolve(dir: &str, spec: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for p in spec.split('/') {
        match p {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

struct Args {
    update: bool,
    filter: Option<String>,
    verbose: bool,
    parse_only: bool,
    trace: bool,
    all: bool,
}

fn args() -> Args {
    let mut out = Args {
        update: false,
        filter: None,
        verbose: false,
        parse_only: false,
        trace: false,
        all: std::env::var_os("BMUX_JS_TEST262_ALL").is_some(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--update-baseline" => out.update = true,
            "--filter" => out.filter = it.next(),
            "--verbose" => out.verbose = true,
            "--parse-only" => out.parse_only = true,
            "--trace" => out.trace = true,
            "--all" => out.all = true,
            _ => {}
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Pass,
    Fail,
}

fn group_of(rel: &str) -> String {
    let parts: Vec<&str> = rel.split('/').collect();
    // test/<language|built-ins>/<dir>
    parts
        .iter()
        .skip(1)
        .take(2)
        .copied()
        .collect::<Vec<_>>()
        .join("/")
}

struct Harness {
    files: Rc<BTreeMap<String, String>>,
}

impl Harness {
    fn include(&self, name: &str) -> String {
        self.files
            .get(&format!("harness/{name}"))
            .cloned()
            .unwrap_or_default()
    }
}

fn run_parse_only(src: &str, meta: &Meta, strict: bool) -> bool {
    let module = meta.flags.contains("module");
    let options = ParseOptions {
        module,
        strict: strict && !module,
        ..ParseOptions::default()
    };
    let arena = bmux_js::arena::Arena::new();
    let result = parse(src, &arena, options);
    match meta.negative_phase.as_deref() {
        Some("parse") => result.is_err(),
        _ => result.is_ok(),
    }
}

/// With `BMUX_JS_REALM_IMAGE`, the process's frozen atom base (so realms are copied from the
/// realm image the first runtime on it captures).
fn realm_image_base() -> Option<std::sync::Arc<bmux_js::atoms::AtomBase>> {
    static BASE: std::sync::OnceLock<Option<std::sync::Arc<bmux_js::atoms::AtomBase>>> =
        std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        std::env::var_os("BMUX_JS_REALM_IMAGE")
            .map(|_| std::sync::Arc::new(Runtime::new(RuntimeOptions::default()).freeze_atoms()))
    })
    .clone()
}

fn run_engine(src: &str, meta: &Meta, strict: bool, harness: &Harness, path: &str) -> bool {
    let module = meta.flags.contains("module");
    let is_async = meta.flags.contains("async");
    let raw = meta.flags.contains("raw");
    let stress = std::env::var("BMUX_JS_GC_STRESS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    let mut rt = Runtime::new(RuntimeOptions {
        max_steps: Some(200_000_000),
        max_heap_bytes: Some(512 * 1024 * 1024),
        // Stress runs return every empty region at each collection and fault on any stale
        // handle into one.
        protect_uncommitted_heap: stress.is_some() || cfg!(debug_assertions),
        // A real clock: some tests measure elapsed time with `Date.now()`.
        clock: Some(Box::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
        })),
        atom_base: realm_image_base(),
        ..RuntimeOptions::default()
    });
    if let Some(bytes) = stress {
        rt.set_gc_interval(Some(bytes));
    }
    rt.install_test262_host();
    if !raw {
        let mut prelude = harness.include("assert.js");
        prelude.push('\n');
        prelude.push_str(&harness.include("sta.js"));
        if is_async {
            prelude.push('\n');
            prelude.push_str(&harness.include("doneprintHandle.js"));
        }
        for inc in &meta.includes {
            prelude.push('\n');
            prelude.push_str(&harness.include(inc));
        }
        if let Err(e) = rt.eval_script(&prelude, "harness.js").map(|_| ()) {
            eprintln!("harness failed for {path}: {e}");
            return false;
        }
    }
    let code = if strict && !module {
        format!("'use strict';\n{src}")
    } else {
        src.to_string()
    };
    // Specifiers resolve against the importing module's directory, and modules are named by
    // their normalized path so a module imported again (also by the test itself) is one
    // instance.
    let dir = path.rsplit_once('/').map_or("", |(d, _)| d).to_string();
    let files = harness.files.clone();
    rt.set_module_loader(Box::new(move |specifier: &str, referrer: &str| {
        let base = referrer
            .rsplit_once('/')
            .map_or(dir.as_str(), |(d, _)| d)
            .trim_start_matches('/');
        let key = resolve(base, specifier);
        files
            .get(&key)
            .map(|s| (key.clone(), s.clone()))
            .ok_or_else(|| format!("cannot load {specifier}"))
    }));
    let result = if module {
        rt.eval_module(&code, path)
    } else {
        rt.eval_script(&code, path)
    };
    let result = result.map(|_| ()).and_then(|()| rt.run_jobs());
    if std::env::var_os("BMUX_JS_TEST262_WHY").is_some()
        && let Err(e) = &result
    {
        eprintln!("WHY {path} (strict {strict}): {e}");
    }
    match (&meta.negative_phase, result) {
        (Some(phase), Err(e)) => {
            let ty = meta.negative_type.as_deref().unwrap_or("");
            let matches_type = e.error_name() == ty;
            matches_type && (phase != "parse" || e.is_syntax_error())
        }
        (Some(_), Ok(())) => false,
        (None, Err(_)) => false,
        (None, Ok(())) => {
            if is_async {
                let out = rt.take_print_output();
                out.iter().any(|l| l.contains("Test262:AsyncTestComplete"))
                    && !out.iter().any(|l| l.contains("Test262:AsyncTestFailure"))
            } else {
                true
            }
        }
    }
}

fn main() {
    // A test runner listing tests (`--list`, as nextest does) gets none: this harness runs
    // only on request, and any other output breaks the runner's listing.
    if std::env::args().any(|a| a == "--list") {
        return;
    }
    let args = args();
    let bundle = load_bundle();
    let order: Vec<String> = bundle
        .iter()
        .map(|(p, _)| p.clone())
        .filter(|p| p.starts_with("test/"))
        .collect();
    let files: Rc<BTreeMap<String, String>> = Rc::new(bundle.into_iter().collect());
    let baseline_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(if args.parse_only {
        "tests/test262-parse-baseline.txt"
    } else {
        "tests/test262-baseline.txt"
    });
    let baseline: BTreeSet<String> = std::fs::read_to_string(&baseline_path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    let harness = Harness {
        files: files.clone(),
    };
    let mut groups: BTreeMap<String, (u32, u32, u32)> = BTreeMap::new();
    let mut passing = BTreeSet::new();
    let mut regressions = Vec::new();
    let started = Instant::now();
    let mut slow: Vec<(Duration, String)> = Vec::new();
    // Without `--all` (or BMUX_JS_TEST262_ALL), run a deterministic 1-in-16 sample so the
    // default `cargo test` stays fast; the full run is the conformance gate.
    let sample = !(args.all || args.update || args.filter.is_some() || args.parse_only);
    let mut index = 0usize;
    for rel in &order {
        if is_fixture(rel) {
            continue;
        }
        let rel = rel.clone();
        index += 1;
        if sample && !index.is_multiple_of(16) {
            continue;
        }
        if let Some(f) = &args.filter
            && !rel.contains(f.as_str())
        {
            continue;
        }
        let src = files.get(&rel).cloned().unwrap_or_default();
        let meta = parse_meta(&src);
        if args.trace {
            eprintln!("RUN {rel}");
        }
        let t0 = Instant::now();
        let outcome = {
            let mut modes = Vec::new();
            if meta.flags.contains("module")
                || meta.flags.contains("raw")
                || meta.flags.contains("noStrict")
            {
                modes.push(false);
            } else if meta.flags.contains("onlyStrict") {
                modes.push(true);
            } else {
                modes.push(false);
                modes.push(true);
            }
            let ok = modes.iter().all(|&strict| {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if args.parse_only {
                        run_parse_only(&src, &meta, strict)
                    } else {
                        run_engine(&src, &meta, strict, &harness, &rel)
                    }
                }));
                r.unwrap_or(false)
            });
            if ok { Outcome::Pass } else { Outcome::Fail }
        };
        let dt = t0.elapsed();
        if dt > Duration::from_millis(500) {
            slow.push((dt, rel.clone()));
        }
        let g = groups.entry(group_of(&rel)).or_default();
        match outcome {
            Outcome::Pass => {
                g.0 += 1;
                passing.insert(rel.clone());
            }
            Outcome::Fail => {
                g.1 += 1;
                if args.verbose {
                    println!("FAIL {rel}");
                }
                if baseline.contains(&rel) {
                    regressions.push(rel.clone());
                }
            }
        }
    }
    let mut report = String::new();
    let (mut tp, mut tf) = (0, 0);
    for (g, (p, f, _s)) in &groups {
        tp += p;
        tf += f;
        let total = p + f;
        let pct = if total == 0 {
            100.0
        } else {
            f64::from(*p) * 100.0 / f64::from(total)
        };
        writeln!(report, "{g:<45} {p:>6} / {total:<6} {pct:>6.1}%").unwrap();
    }
    let total = tp + tf;
    let pct = if total == 0 {
        0.0
    } else {
        f64::from(tp) * 100.0 / f64::from(total)
    };
    writeln!(report, "{:<45} {tp:>6} / {total:<6} {pct:>6.1}%", "TOTAL").unwrap();
    println!("{report}");
    println!("elapsed: {:.1}s", started.elapsed().as_secs_f64());
    slow.sort();
    for (d, r) in slow.iter().rev().take(10) {
        println!("slow: {:.2}s {r}", d.as_secs_f64());
    }
    if args.update && args.filter.is_none() {
        let mut s = String::new();
        for p in &passing {
            s.push_str(p);
            s.push('\n');
        }
        std::fs::write(&baseline_path, s).unwrap();
        let summary = Path::new(env!("CARGO_MANIFEST_DIR")).join(if args.parse_only {
            "tests/test262-parse-summary.txt"
        } else {
            "tests/test262-summary.txt"
        });
        std::fs::write(summary, &report).unwrap();
        println!("baseline updated: {} passing", passing.len());
    }
    if !regressions.is_empty() {
        for r in &regressions {
            println!("REGRESSION {r}");
        }
        std::process::exit(1);
    }
}
