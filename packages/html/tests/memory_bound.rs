//! A page that hoards memory stops at its script memory bound promptly on `bmux_js`: the bound
//! counts the element buffers and other storage scripts size outside the engine's cell heap,
//! so the scripts stop within about a second and with the process's resident set within about
//! twice the bound (each page runs in its own child process, so the resident set is its own).

#![cfg(all(feature = "bmux_js", feature = "native"))]

use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, ResourceLimits};

/// The script memory bound of every page.
const BOUND: u64 = 48 * 1024 * 1024;

/// Pages whose scripts keep everything they allocate.
const PAGES: &[&str] = &[
    "const hoard = []; for (;;) hoard.push(new Array(1e5).fill(Math.random()));",
    "const m = new Map(); for (let i = 0; ; i++) m.set(i, { i });",
];

/// The resident set of this process: `(current, peak)` in bytes.
fn rss() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .map_or(0, |kib| kib * 1024)
    };
    (field("VmRSS:"), field("VmHWM:"))
}

/// Loads page `index` and prints how long its scripts ran, its resident growth and whether
/// the scripts were stopped for memory (in a child process of the test).
fn child(index: usize) {
    let policy = PagePolicy {
        limits: ResourceLimits {
            script_memory_bytes: BOUND,
            ..ResourceLimits::default()
        },
        ..PagePolicy::default()
    };
    let source = format!("<body><p>kept</p><script>{}</script></body>", PAGES[index]);
    let (before, _) = rss();
    let document = HtmlEngine::native()
        .load(&source, None, policy)
        .expect("load");
    // The scripts' turns may outlast `load`: the console is taken once they stopped.
    let console = document.take_console().unwrap_or_default();
    let stopped = !document.scripts_running().unwrap_or(true)
        && console.iter().any(|m| m.text.contains("memory"));
    let grown = rss().1.saturating_sub(before);
    println!("OUTCOME {grown} {stopped}");
}

/// How page `index` ended, in its own process: `(milliseconds, resident growth, stopped for
/// memory)`, or `None` when it outlived the time limit (killed) or crashed.
fn run(index: usize) -> Option<(u128, u64, bool)> {
    let exe = std::env::current_exe().ok()?;
    let mut process = std::process::Command::new(exe)
        .args([
            "--exact",
            "hoarding_pages_stop_at_the_memory_bound",
            "--nocapture",
        ])
        .env("BMUX_MEMORY_PAGE", index.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    while process.try_wait().ok()?.is_none() {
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
    let mut parts = line.split(' ');
    Some((
        started.elapsed().as_millis(),
        parts.next()?.parse().ok()?,
        parts.next()? == "true",
    ))
}

#[test]
fn hoarding_pages_stop_at_the_memory_bound() {
    if let Some(index) = std::env::var("BMUX_MEMORY_PAGE")
        .ok()
        .and_then(|i| i.parse().ok())
    {
        child(index);
        return;
    }
    // Debug builds run scripts many times slower than optimized ones; the bound, not the
    // script turn budget (10 s), must still be what stops them.
    let limit_ms = if cfg!(debug_assertions) { 5_000 } else { 1_000 };
    let mut failed = Vec::new();
    for (index, page) in PAGES.iter().enumerate() {
        let result = run(index);
        println!("{result:?} {page}");
        if !result
            .is_some_and(|(ms, grown, stopped)| stopped && ms <= limit_ms && grown <= 2 * BOUND)
        {
            failed.push(*page);
        }
    }
    assert!(
        failed.is_empty(),
        "not stopped by the memory bound within {limit_ms} ms and {} MiB: {failed:#?}",
        (2 * BOUND) >> 20
    );
}
