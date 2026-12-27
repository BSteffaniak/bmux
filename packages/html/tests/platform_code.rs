//! The parts of the platform that a page runs on first use (requests, streams) are compiled once
//! for the process (`bmux_js`): later documents run the kept code, each in its own realm. One
//! test, alone in its process: the cache and the counters are the process's.

#![cfg(all(feature = "bmux_js", feature = "native"))]

use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};

/// Functions compiled from source, on any thread.
static COMPILES: AtomicUsize = AtomicUsize::new(0);

fn count(phase: &'static str, start: bool) {
    if start && phase == "js-lazy-compile" {
        COMPILES.fetch_add(1, Ordering::Relaxed);
    }
}

/// Reads a response in pieces, says what it found, and spoils everything it can reach.
const PAGE: &str = "<!doctype html><p>x</p><script>
    fetch('data:text/plain,hi').then(async (response) => {
        const reader = response.body.getReader();
        const { value } = await reader.read();
        const reached = [fetch, Response, ReadableStream, ReadableStream.prototype,
            Object.getPrototypeOf(reader), Object.getPrototypeOf(reader).read, XMLHttpRequest.prototype];
        window.found = [new TextDecoder().decode(value), response instanceof Response,
            response.body instanceof ReadableStream, reader.read.name,
            reached.filter((o) => o.spoiled).length].join();
        for (const object of reached) object.spoiled = true;
        ReadableStream.prototype.getReader = Object.getPrototypeOf(reader).read = fetch.call = () => { throw 1; };
        fetch = null;
    });
    </script>";

/// Opens the page, and gives what it found and how many functions it compiled.
fn turn() -> (String, usize) {
    let before = COMPILES.load(Ordering::Relaxed);
    let document = HtmlEngine::native()
        .load(PAGE, Some("https://app.test/"), PagePolicy::default())
        .expect("load");
    let _ = document.layout(Viewport::new(40, 10));
    for ms in 1..1000 {
        if document.evaluate("typeof window.found").expect("eval") == "string" {
            break;
        }
        document
            .tick(std::time::Duration::from_millis(ms))
            .expect("tick");
    }
    let found = document.evaluate("window.found").expect("eval");
    // Torn down before the next one opens: its code reached the cache.
    document.close().expect("close");
    (found, COMPILES.load(Ordering::Relaxed) - before)
}

#[test]
fn documents_share_the_platforms_code_and_nothing_else() {
    bmux_web_api::probe::install(count);
    let turns: Vec<_> = (0..8).map(|_| turn()).collect();
    for (found, _) in &turns {
        assert_eq!(found, "hi,true,true,read,0", "{turns:?}");
    }
    assert!(turns[0].1 > 50, "{turns:?}");
    assert_eq!(turns[7].1, 0, "{turns:?}");
}
