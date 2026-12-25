//! Closing pages that took a lot of memory gives it back to the system, on either script engine.
//! (The only test of its process: the resident set is its own.)

#![cfg(all(
    feature = "native",
    any(feature = "bmux_js", feature = "quickjs"),
    target_os = "linux",
    target_env = "gnu"
))]

use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};

const MIB: u64 = 1 << 20;

/// The resident set of this process in bytes.
fn resident() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().trim_end_matches("kB").trim().parse().ok())
        .map_or(0, |kib: u64| kib * 1024)
}

const PAGES: u64 = 6;
/// What may stay: the few MiB each heap of the allocator may keep free.
const LEFT: u64 = PAGES * 5 * MIB;

#[test]
fn closed_pages_give_their_memory_back() {
    let engine = HtmlEngine::native();
    let open = |script: &str| {
        let source = format!("<body><p>shown</p><script>{script}</script></body>");
        let document = engine
            .load(&source, None, PagePolicy::default())
            .expect("load");
        let snapshot = document.layout(Viewport::new(40, 10));
        assert!(snapshot.runs.iter().any(|run| run.text.contains("shown")));
        document
    };
    // What the process keeps for all pages (fonts, tables) is there before measuring. This page
    // also frees a large block, after which glibc keeps more free memory unless told not to.
    drop(open(
        "for (let i = 0; i < 4; i++) new Uint8Array(3e7 + i).fill(1);",
    ));
    std::thread::sleep(Duration::from_millis(500));
    let before = resident();

    let pages: Vec<_> = (0..PAGES)
        .map(|_| {
            open("globalThis.kept = []; for (let i = 0; i < 15e4; i++) kept.push({ i, name: 'n' + i, of: [i] });")
        })
        .collect();
    let taken = resident().saturating_sub(before);
    assert!(taken > 64 * MIB, "the pages took {} MiB", taken / MIB);

    // Their threads end on their own time.
    drop(pages);
    let closed = Instant::now();
    let mut left = taken;
    while left > LEFT && closed.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
        left = resident().saturating_sub(before);
    }
    println!("took {} MiB, left {} MiB", taken / MIB, left / MIB);
    assert!(
        left <= LEFT,
        "of {} MiB the pages took, {} MiB stay",
        taken / MIB,
        left / MIB
    );
}
