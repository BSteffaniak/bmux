//! Load and layout times of the native backend against Blitz on the conformance pages.
//!
//! `cargo test --release -p bmux_html --features native,blitz --test bench_backends -- --ignored --nocapture`

#![cfg(all(feature = "native", feature = "blitz"))]

use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};

const PAGES: [(&str, &str); 4] = [
    ("guide", include_str!("fixtures/streaming/guide.html")),
    (
        "dashboard",
        include_str!("fixtures/streaming/dashboard.html"),
    ),
    (
        "long-article",
        include_str!("fixtures/streaming/long-article.html"),
    ),
    ("report", include_str!("fixtures/streaming/report.html")),
];

/// A large document: every page's body repeated.
fn large() -> String {
    let mut body = String::new();
    for _ in 0..100 {
        for (_, page) in PAGES {
            let start = page
                .find("<body")
                .map_or(0, |at| page[at..].find('>').map_or(0, |end| at + end + 1));
            let end = page.rfind("</body>").unwrap_or(page.len());
            body.push_str(&page[start..end]);
        }
    }
    format!("<!doctype html><html><head><title>Large</title></head><body>{body}</body></html>")
}

/// Median time of `runs` loads plus first layouts, and of relayouts at a new width.
fn measure(engine: &HtmlEngine, source: &str, runs: usize) -> (Duration, Duration) {
    let mut loads = Vec::new();
    let mut relayouts = Vec::new();
    for _ in 0..runs {
        let start = Instant::now();
        let document = engine.load(source, None, PagePolicy::default()).unwrap();
        let snapshot = document.layout(Viewport::new(100, 40));
        assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
        loads.push(start.elapsed());
        let start = Instant::now();
        let _ = document.layout(Viewport::new(70, 40));
        relayouts.push(start.elapsed());
    }
    loads.sort();
    relayouts.sort();
    (loads[runs / 2], relayouts[runs / 2])
}

#[test]
#[ignore = "benchmark"]
fn bench_native_against_blitz() {
    let large = large();
    let mut pages: Vec<(&str, &str)> = PAGES.to_vec();
    pages.push(("large", &large));
    // Warm up both engines (font registration, stylesheet parsing).
    for engine in [HtmlEngine::blitz(), HtmlEngine::native()] {
        let _ = measure(&engine, PAGES[0].1, 3);
    }
    println!(
        "{:<14} {:>12} {:>12} {:>12} {:>12}",
        "page", "blitz load", "native load", "blitz relay", "native relay"
    );
    for (name, source) in pages {
        let runs = if name == "large" { 5 } else { 21 };
        let blitz = measure(&HtmlEngine::blitz(), source, runs);
        let native = measure(&HtmlEngine::native(), source, runs);
        println!(
            "{name:<14} {:>12?} {:>12?} {:>12?} {:>12?}",
            blitz.0, native.0, blitz.1, native.1
        );
    }
}
