//! A page that fills memory outside its script heap (elements, attributes, text, canvases,
//! frames, blobs, console messages) is held to its page memory bound on either script engine:
//! its scripts stop, the process stays within a few times the bound, and what the page showed
//! still renders.
//!
//! Each page runs in its own child process, so the resident set is its own.

#![cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]

use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, ResourceLimits, Viewport};

const MIB: u64 = 1 << 20;
/// The page memory bound of every page (the script heap keeps its larger default).
const BOUND: u64 = 48 * MIB;
/// What the test process and the engine take anyway, with room for what pages derive from
/// their documents (styles, boxes) and for garbage the script heap has not collected.
const GROWTH: u64 = 6 * BOUND;

/// How long a page may run before it counts as hanging, on a machine however busy.
const HANGS: Duration = Duration::from_secs(900);

/// How a page's scripts must end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Stopped at the page memory bound.
    Stopped,
    /// Not stopped: what the page does is held to less than the bound, or freed.
    Runs,
}

const PAGES: &[(&str, End, &str)] = &[
    (
        "attributes",
        End::Stopped,
        "const v = R('x', 1e6); for (let i = 0; ; i++) document.body.setAttribute('a' + i, v + i);",
    ),
    (
        "attributes of detached elements",
        End::Stopped,
        "const v = R('x', 1e6), k = []; for (let i = 0; ; i++) { const e = document.createElement('p'); e.title = v + i; k.push(e); }",
    ),
    (
        "attribute names",
        End::Stopped,
        "for (let i = 0; ; i++) { const n = 'a' + R('b', 1e5) + i; document.body.setAttribute(n, ''); document.body.removeAttribute(n); }",
    ),
    (
        "class changes no layout reads",
        End::Stopped,
        "const v = R('x', 1e6); for (let i = 0; ; i++) document.body.className = v + i % 2;",
    ),
    (
        "style attributes",
        End::Stopped,
        "const v = R('color:red;', 1e4), k = []; for (;;) { const e = document.createElement('p'); e.setAttribute('style', v); k.push(e); }",
    ),
    (
        "text",
        End::Stopped,
        "const p = document.createElement('p'), v = R('word ', 2e5); p.style.display = 'none'; document.body.append(p); for (;;) p.append(v);",
    ),
    (
        "one text growing",
        End::Stopped,
        "const t = document.createTextNode(''), v = R('word ', 1e6); for (;;) t.appendData(v);",
    ),
    (
        "elements",
        End::Stopped,
        "const d = document.createElement('div'); d.style.display = 'none'; document.body.append(d); for (;;) d.append(document.createElement('p'));",
    ),
    (
        "markup",
        End::Stopped,
        "const d = document.createElement('div'); d.innerHTML = R('<p><i>a</i>', 1e6);",
    ),
    (
        "markup that grows as it parses",
        End::Stopped,
        "let m = ''; for (let i = 0; i < 2e4; i++) m += '<p><b a' + i + '>x'; document.createElement('div').innerHTML = m;",
    ),
    (
        "listeners",
        End::Stopped,
        "const f = () => {}, v = R('x', 1e5); for (let i = 0; ; i++) document.body.addEventListener(v + i, f);",
    ),
    (
        "blobs",
        End::Stopped,
        "const b = new Blob([R('x', 1e6)]); for (;;) URL.createObjectURL(b);",
    ),
    (
        "navigations",
        End::Stopped,
        "const v = 'https://example.test/' + R('x', 1e6); for (let i = 0; ; i++) location.href = v + i;",
    ),
    (
        "frames",
        End::Stopped,
        "for (;;) { const f = document.createElement('iframe'); f.srcdoc = '<p>' + R('x', 1e5); document.body.append(f); f.contentWindow; }",
    ),
    #[cfg(feature = "canvas")]
    (
        "canvases",
        End::Stopped,
        "const k = []; for (;;) { const c = document.createElement('canvas'); c.width = c.height = 1000; c.getContext('2d').fillRect(0, 0, 9, 9); k.push(c); }",
    ),
    #[cfg(feature = "canvas")]
    (
        "canvas patterns",
        End::Stopped,
        "const c = document.createElement('canvas'); c.width = c.height = 1500; const g = c.getContext('2d'); g.fillRect(0, 0, 9, 9); for (;;) g.fillStyle = g.createPattern(c, 'repeat');",
    ),
    #[cfg(feature = "canvas")]
    (
        "a canvas path",
        End::Stopped,
        "const g = document.createElement('canvas').getContext('2d'); for (let i = 0; ; i++) g.lineTo(i % 300, i % 150);",
    ),
    (
        "console messages",
        End::Runs,
        "const v = R('x', 1e6); for (let i = 0; i < 300; i++) console.log(v + i);",
    ),
    (
        "blobs given back",
        End::Runs,
        "const b = new Blob([R('x', 1e6)]); for (let i = 0; i < 200; i++) URL.revokeObjectURL(URL.createObjectURL(b));",
    ),
    (
        "one attribute set again and again",
        End::Runs,
        "const v = R('x', 1e6); for (let i = 0; i < 200; i++) document.body.setAttribute('a', v + i);",
    ),
    (
        "frames taken out again",
        End::Runs,
        "let n = 0; (function next() { const f = document.createElement('iframe'); f.srcdoc = '<p>' + R('x', 1e5); document.body.append(f); f.contentWindow; setTimeout(() => { f.remove(); if (++n < 100) next(); }, 1); })();",
    ),
    (
        "frames nobody reads, taken out again",
        End::Runs,
        "let n = 0; (function next() { const f = document.createElement('iframe'); f.srcdoc = '<p>' + R('x', 1e5); f.onload = () => { f.remove(); if (++n < 100) next(); else document.title = 'done'; }; document.body.append(f); })();",
    ),
    (
        "elements dropped between turns",
        End::Runs,
        "const v = R('x', 1e6); let n = 0; (function next() { for (let i = 0; i < 5; i++) document.createElement('p').title = v + n + i; if (++n < 40) setTimeout(next, 16); else document.title = 'done'; })();",
    ),
];

fn child(index: usize) {
    let policy = PagePolicy {
        limits: ResourceLimits {
            page_memory_bytes: BOUND,
            // Far more than any page takes: the memory bound must be what stops it, also in a
            // debug build on a busy machine.
            script_turn_ms: 1_200_000,
            ..ResourceLimits::default()
        },
        ..PagePolicy::default()
    };
    let source = format!(
        "<body><p>kept</p><script>const R = (s, n) => s.repeat(n); {}</script><p>end</p></body>",
        PAGES[index].2
    );
    let before = resident("VmRSS:");
    let document = HtmlEngine::native()
        .load(&source, None, policy)
        .expect("load");
    let mut now = Duration::ZERO;
    while document.next_wake().unwrap_or_default().is_some() && now < Duration::from_secs(5) {
        now += Duration::from_millis(20);
        let _ = document.tick(now);
    }
    let messages = document.take_console().unwrap_or_default();
    let stopped = messages
        .iter()
        .any(|m| m.text.contains("page memory bound"));
    let other = messages
        .iter()
        .filter(|m| !m.text.contains("page memory bound") && !m.text.starts_with('x'))
        .map(|m| m.text.chars().take(240).collect::<String>())
        .collect::<Vec<_>>();
    let snapshot = document.layout(Viewport::new(40, 10));
    let renders = snapshot.runs.iter().any(|run| run.text.contains("kept"));
    println!(
        "OUTCOME {stopped} {renders} {} {} {other:?}",
        resident("VmHWM:").saturating_sub(before),
        document.peak_page_memory().unwrap_or_default(),
    );
}

/// A field of this process's status, in bytes.
fn resident(name: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .and_then(|value| {
            value
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map_or(0, |kib| kib * 1024)
}

/// What the child that runs page `index` printed, or why it was killed.
fn run(index: usize) -> Result<String, String> {
    let mut process = std::process::Command::new(std::env::current_exe().expect("a test binary"))
        .args([
            "--exact",
            "pages_are_held_to_their_memory_bound",
            "--nocapture",
        ])
        .env("BMUX_PAGE_MEMORY_PAGE", index.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let started = Instant::now();
    let status = format!("/proc/{}/statm", process.id());
    while process
        .try_wait()
        .map_err(|error| error.to_string())?
        .is_none()
    {
        let pages = std::fs::read_to_string(&status)
            .ok()
            .and_then(|text| text.split(' ').nth(1)?.parse::<u64>().ok())
            .unwrap_or(0);
        let killed = if pages * 4096 > 32 * BOUND {
            "took far too much memory"
        } else if started.elapsed() > HANGS {
            "ran far too long"
        } else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let _ = process.kill();
        let _ = process.wait();
        return Err(killed.to_string());
    }
    let mut out = String::new();
    if let Some(stdout) = process.stdout.as_mut() {
        std::io::Read::read_to_string(stdout, &mut out).map_err(|error| error.to_string())?;
    }
    out.lines()
        .find_map(|line| {
            line.split_once("OUTCOME ")
                .map(|(_, rest)| rest.to_string())
        })
        .map(|line| format!("{line} {} ms", started.elapsed().as_millis()))
        .ok_or_else(|| "crashed".to_string())
}

#[test]
fn pages_are_held_to_their_memory_bound() {
    if let Some(index) = std::env::var("BMUX_PAGE_MEMORY_PAGE")
        .ok()
        .and_then(|index| index.parse().ok())
    {
        child(index);
        return;
    }
    let mut failed = Vec::new();
    for (index, (name, end, _)) in PAGES.iter().enumerate() {
        let result = run(index);
        println!("{name}: {result:?}");
        let held = result.as_ref().is_ok_and(|line| {
            let mut parts = line.split(' ');
            let mut next = || parts.next().unwrap_or_default();
            let (stopped, renders) = (next() == "true", next() == "true");
            let grown = next().parse::<u64>().unwrap_or(u64::MAX);
            stopped == (*end == End::Stopped) && renders && grown <= GROWTH
        });
        if !held {
            failed.push((name, result));
        }
    }
    assert!(failed.is_empty(), "not held to the bound: {failed:#?}");
}

#[test]
fn a_document_without_scripts_is_cut_off() {
    let policy = PagePolicy {
        limits: ResourceLimits {
            page_memory_bytes: MIB,
            ..ResourceLimits::default()
        },
        ..PagePolicy::default()
    };
    let source = format!("<body><p>kept</p>{}", "<p>more</p>".repeat(50_000));
    let document = HtmlEngine::native()
        .load(&source, None, policy)
        .expect("load");
    assert!(document.peak_page_memory().expect("a count") < 2 * MIB);
    let console = document.take_console().expect("the console");
    assert!(
        console.iter().any(|m| m.text.contains("page memory bound")),
        "{console:?}"
    );
    let snapshot = document.layout(Viewport::new(40, 10));
    assert!(snapshot.runs.iter().any(|run| run.text.contains("kept")));
}
