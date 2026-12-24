//! The heap bound counts the memory scripts size outside the cell heap: dense element buffers,
//! sparse elements, `ArrayBuffer` stores, `Map` / `Set` tables and dictionary properties;
//! private elements are slots in the cell heap. A script hoarding any of them stops at the
//! bound promptly (not at
//! a turn or step budget), with the process's resident set near the bound.

use std::time::{Duration, Instant};

use bmux_js::{JsError, Runtime, RuntimeOptions};

/// The heap bound of every case.
const BOUND: usize = 16 << 20;

/// Scripts that keep everything they allocate.
const CASES: &[&str] = &[
    "const hoard = []; for (;;) hoard.push(new Array(1e5).fill(Math.random()));",
    "const hoard = []; for (;;) { const a = []; for (let i = 0; i < 1e4; i++) a.push(i + 0.5); hoard.push(a); }",
    "const a = []; for (let i = 0; ; i++) a[i] = i;",
    "const hoard = []; for (;;) { const a = []; for (let i = 0; i < 1e4; i++) a[i * 2000] = i; hoard.push(a); }",
    "const hoard = []; for (;;) hoard.push(new ArrayBuffer(1 << 20));",
    "const hoard = []; for (;;) hoard.push(new Float64Array(1 << 17));",
    "const m = new Map(); for (let i = 0; ; i++) m.set(i, i);",
    "const s = new Set(); for (let i = 0; ; i++) s.add(i);",
    "const o = {}; for (let i = 0; ; i++) o['k' + i] = i;",
    "const hoard = []; for (;;) hoard.push('x'.repeat(1 << 16) + hoard.length);",
    "class P { #a = 1; #b = 2; #c = 3; } const hoard = []; for (;;) hoard.push(new P());",
    "const hoard = []; for (;;) hoard.push(Array.from({ length: 1e4 }, (_, i) => i));",
    "const hoard = []; for (;;) hoard.push([...new Array(1e4).keys()]);",
    "const hoard = []; for (;;) { const p = new Promise(() => {}); p.then(() => {}); hoard.push(p); }",
    "const p = Promise.resolve(); for (;;) p.then(() => {});",
    "const hoard = []; async function f() { await new Promise(() => {}); } for (;;) hoard.push(f());",
    "const hoard = []; function* f() { yield 1; } for (;;) { const g = f(); g.next(); hoard.push(g); }",
    "const hoard = []; for (;;) hoard.push(hoard.push.bind(null, 1, 2, 3, 4, 5, 6, 7, 8));",
    "const hoard = []; for (;;) hoard.push(new RegExp('a(b|c)*d' + hoard.length));",
    "const hoard = []; for (;;) hoard.push(1n << 100000n);",
    "const hoard = []; for (;;) hoard.push(new Error('x'));",
];

/// The peak resident set of this process (`VmHWM`), in bytes.
fn peak_rss() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<usize>().ok())
        })
        .map_or(0, |kib| kib * 1024)
}

/// Runs case `BMUX_MEMORY_CASE` and prints how it ended, its time and its resident set's
/// growth (in a child process of the test, so the resident set is its own).
fn child(index: usize) {
    let mut rt = Runtime::new(RuntimeOptions {
        max_heap_bytes: Some(BOUND),
        ..RuntimeOptions::default()
    });
    let before = peak_rss();
    let started = Instant::now();
    let outcome = match rt.eval_script(CASES[index], "case.js") {
        Ok(_) => "ok".to_string(),
        Err(JsError::Terminated(t)) => format!("terminated {t:?}"),
        Err(e) => format!("error {}", e.error_name()),
    };
    let ms = started.elapsed().as_millis();
    let grown = peak_rss().saturating_sub(before);
    println!("OUTCOME {ms} {grown} {outcome}");
}

/// How a case ended, run in its own process: `(milliseconds, resident growth, outcome)`, or
/// `None` when it outlived the time limit (killed) or crashed.
fn run(index: usize) -> Option<(u128, usize, String)> {
    let exe = std::env::current_exe().ok()?;
    let mut process = std::process::Command::new(exe)
        .args([
            "--exact",
            "hoarding_scripts_stop_at_the_heap_bound",
            "--nocapture",
        ])
        .env("BMUX_MEMORY_CASE", index.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        if process.try_wait().ok()?.is_some() {
            break;
        }
        if started.elapsed() > Duration::from_secs(60) {
            let _ = process.kill();
            let _ = process.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut out = String::new();
    std::io::Read::read_to_string(process.stdout.as_mut()?, &mut out).ok()?;
    let line = out.lines().find_map(|l| l.strip_prefix("OUTCOME "))?;
    let mut parts = line.splitn(3, ' ');
    let ms = parts.next()?.parse().ok()?;
    let grown = parts.next()?.parse().ok()?;
    Some((ms, grown, parts.next()?.to_string()))
}

#[test]
fn hoarding_scripts_stop_at_the_heap_bound() {
    if let Some(index) = std::env::var("BMUX_MEMORY_CASE")
        .ok()
        .and_then(|i| i.parse().ok())
    {
        child(index);
        return;
    }
    // The bound must be what stops each case, promptly: within a second in an optimized
    // build (debug builds run the interpreter many times slower, so only the outcome and the
    // resident set are checked there). Four cases run at a time.
    let limit_ms = if cfg!(debug_assertions) {
        u128::MAX
    } else {
        1_000
    };
    let mut results = Vec::new();
    for batch in (0..CASES.len()).collect::<Vec<_>>().chunks(4) {
        let handles: Vec<_> = batch
            .iter()
            .map(|&index| std::thread::spawn(move || run(index)))
            .collect();
        results.extend(handles.into_iter().map(|h| h.join().ok().flatten()));
    }
    let mut failed = Vec::new();
    for (case, result) in CASES.iter().zip(results) {
        match &result {
            Some((ms, grown, outcome)) => {
                println!("{ms:>6} ms {:>6} MiB  {outcome:<24} {case}", grown >> 20);
            }
            None => println!("HUNG or crashed  {case}"),
        }
        let stopped = result.as_ref().is_some_and(|(ms, grown, outcome)| {
            outcome == "terminated HeapLimit" && *ms <= limit_ms && *grown <= 2 * BOUND
        });
        if !stopped {
            failed.push(*case);
        }
    }
    assert!(
        failed.is_empty(),
        "not stopped by the heap bound within {limit_ms} ms and {} MiB of growth: {failed:#?}",
        (2 * BOUND) >> 20
    );
}
