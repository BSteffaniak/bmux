//! A page that hoards memory stops at its script memory bound promptly on `bmux_js`: the bound
//! counts the element buffers and other storage scripts size outside the engine's cell heap,
//! so the scripts stop within about a second and with the process's resident set within about
//! twice the bound (each page runs in its own child process, so the resident set is its own).
//!
//! Pages that once passed the bound by other ways (compiling, parsing, sorting, matching,
//! argument lists) are held to the resident set too, however they end, and every page must
//! still render and give its memory back once its scripts stopped.

#![cfg(all(feature = "bmux_js", feature = "native"))]

use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, ResourceLimits, Viewport};

/// The script memory bound of every page.
const BOUND: u64 = 48 * 1024 * 1024;

/// Pages whose scripts keep everything they allocate.
const PAGES: &[&str] = &[
    "const hoard = []; for (;;) hoard.push(new Array(1e5).fill(Math.random()));",
    "const m = new Map(); for (let i = 0; ; i++) m.set(i, { i });",
];

/// Pages that took from two to sixteen times a 256 MiB bound, each by a way that was not
/// counted, with sizes to match. What a page does after its error is up to it.
const PAGES_ONCE_PAST_IT: &[&str] = &[
    "let f = () => 1; for (let i = 0; i < 1e5; i++) f = f.bind(null, 1); f();",
    "const k = []; for (;;) k.push(Function('/*' + R('x', 1e5) + k.length + '*/ return () => 1')());",
    "const k = []; for (;;) k.push((0, eval)('/*' + R('x', 1e5) + k.length + '*/ (() => 1)'));",
    "const k = []; for (;;) k.push(Function('return [' + R('a+a,', 2e4) + k.length + ']'));",
    "Function(R('a;', 3e7));",
    "Function('return [' + R('1,', 3e7) + ']');",
    "Function('return () => {' + R('a;', 3e7) + '}')()();",
    "const s = document.createElement('script'); s.textContent = R('a;', 2e6); document.body.append(s);",
    "const b = new Array(2e6).fill('s'); const g = () => Reflect.apply(g, null, b); g();",
    "const b = new Array(1e6).fill('s'); (function f(...a) { f(...a); })(...b);",
    "const b = new Array(1e5).fill(1); let f = () => 1; for (let i = 0; i < 9000; i++) f = new Proxy(f.bind(null, ...b), {}); f();",
    "JSON.parse('[' + R('{},', 2e7) + '1]');",
    "new RegExp(R('[a-z]b|', 5e6));",
    "R('a', 3e5).replaceAll('a', '$`');",
    "R('a', 1e7).replace(/a/g, R('b', 50));",
    "const a = new Array(1.5e7).fill('x'); a.sort();",
    "const m = new Map(); for (let i = 0; i < 1e6; i++) { m.set(i, i); m.delete(i - 100); }",
    // And smaller sizes of the same, which fit until the engine works on them.
    "Function(R('a;', 1e6));",
    "Function('return [' + R('1,', 1e6) + ']')();",
    "JSON.parse('[' + R('{},', 1e6) + '1]');",
    "new RegExp(R('(a|b)*', 3e3)).exec(R('ab', 1e5));",
    "R('a', 1e5).replaceAll('a', '$`');",
];

/// The source of page `index` (of both lists), and whether its scripts hoard without end.
fn page(index: usize) -> (String, bool) {
    let (script, endless) = PAGES.get(index).map_or_else(
        || (PAGES_ONCE_PAST_IT[index - PAGES.len()], false),
        |script| (*script, true),
    );
    let source = format!(
        "<body><p>kept</p><script>const R = (s, n) => s.repeat(n); {script}</script><p>end</p></body>"
    );
    (source, endless)
}

/// The resident set of this process: `(current, peak)` in bytes.
fn rss() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    (field(&status, "VmRSS:"), field(&status, "VmHWM:"))
}

/// The field `name` of a process's status, in bytes (0 where there is none).
fn field(status: &str, name: &str) -> u64 {
    status
        .lines()
        .find_map(|l| l.strip_prefix(name))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map_or(0, |kib| kib * 1024)
}

/// The milliseconds that all threads of this process computed: other than the time that passed,
/// they do not depend on what else the machine does.
fn computed_ms() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // The name before may hold anything, but no `)` comes after it. Times are in hundredths.
    let fields = stat.rsplit(')').next().unwrap_or_default();
    let times = fields.split_whitespace().skip(11).take(2);
    times
        .filter_map(|time| time.parse::<u64>().ok())
        .sum::<u64>()
        * 10
}

/// Loads page `index` and prints the time it computed, its resident growth, what is left of
/// that when its scripts ended, whether they were stopped for memory, and whether the page
/// renders (in a child process of the test).
fn child(index: usize) {
    let policy = PagePolicy {
        limits: ResourceLimits {
            script_memory_bytes: BOUND,
            ..ResourceLimits::default()
        },
        ..PagePolicy::default()
    };
    let (source, _) = page(index);
    let (before, _) = rss();
    let document = HtmlEngine::native()
        .load(&source, None, policy)
        .expect("load");
    // The scripts' turns may outlast `load`: the console is taken once they stopped.
    let console = document.take_console().unwrap_or_default();
    let stopped = !document.scripts_running().unwrap_or(true)
        && console.iter().any(|m| m.text.contains("memory"));
    let snapshot = document.layout(Viewport::new(40, 10));
    let renders = ["kept", "end"]
        .iter()
        .all(|text| snapshot.runs.iter().any(|run| run.text.contains(text)));
    let (left, peak) = rss();
    println!(
        "OUTCOME {} {} {} {stopped} {renders}",
        computed_ms(),
        peak.saturating_sub(before),
        left.saturating_sub(before)
    );
}

/// How a page ended.
#[derive(Debug)]
struct Outcome {
    /// The time it computed.
    ms: u64,
    /// The peak of the resident set, less what it was before the page.
    grown: u64,
    /// The same once the scripts ended.
    left: u64,
    /// The scripts were stopped for memory.
    stopped: bool,
    renders: bool,
}

/// How page `index` ended, in its own process, or `None` when it outlived the time limit or
/// took far too much memory (killed) or crashed.
fn run(index: usize) -> Option<Outcome> {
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
        let status = std::fs::read_to_string(format!("/proc/{}/status", process.id()));
        let resident = field(&status.unwrap_or_default(), "VmRSS:");
        if started.elapsed() > Duration::from_secs(300) || resident > 16 * BOUND {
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
    Some(Outcome {
        ms: parts.next()?.parse().ok()?,
        grown: parts.next()?.parse().ok()?,
        left: parts.next()?.parse().ok()?,
        stopped: parts.next()? == "true",
        renders: parts.next()? == "true",
    })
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
    for index in 0..PAGES.len() + PAGES_ONCE_PAST_IT.len() {
        let (source, endless) = page(index);
        let result = run(index);
        println!("{result:?} {source}");
        let held = result.is_some_and(|page| {
            let ended = if endless {
                page.stopped && page.ms <= limit_ms && page.grown <= 2 * BOUND
            } else {
                page.ms <= 30 * limit_ms && page.grown <= 3 * BOUND
            };
            // What a page that ran to its end keeps is its own; the document of a stopped one
            // keeps the text its scripts put there.
            ended && page.renders && (!page.stopped || page.left < BOUND)
        });
        if !held {
            failed.push(source);
        }
    }
    assert!(
        failed.is_empty(),
        "not held to the memory bound of {} MiB: {failed:#?}",
        BOUND >> 20
    );
}
