//! A page's decoded script code stays with its bytes in the process's code cache (`bmux_js`):
//! documents opened one after another run it without decoding it again, it counts against the
//! cache's bound at about what it takes, and it goes with its entry. One test, alone in its
//! process: the cache, its bound and the heap counters are the process's.

#![cfg(all(feature = "bmux_js", feature = "native"))]

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_bench::allocations::live_bytes;
use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};
use bmux_web_api::bmux_js::{code_cache_bytes, code_cache_limit, set_code_cache_limit};

#[global_allocator]
static ALLOCATOR: bmux_bench::allocations::CountingAllocator =
    bmux_bench::allocations::CountingAllocator;

/// Functions decoded from code-cache bytes, and compiled from source, on any thread.
static DECODES: AtomicUsize = AtomicUsize::new(0);
static COMPILES: AtomicUsize = AtomicUsize::new(0);

fn count(phase: &'static str, start: bool) {
    match phase {
        "js-lazy-decode" if start => DECODES.fetch_add(1, Ordering::Relaxed),
        "js-lazy-compile" if start => COMPILES.fetch_add(1, Ordering::Relaxed),
        _ => 0,
    };
}

const FUNCTIONS: usize = 1500;

/// A page whose script calls each of its functions; `version` makes another script of it.
fn page(version: usize) -> String {
    let mut script = String::new();
    for i in 0..FUNCTIONS {
        let _ = writeln!(
            script,
            "function f{i}(a, b) {{ const o = {{ name{i}: a, other: b, text: 'a constant too \
             long to be a name {i}' }}; if (o.name{i} > 3) {{ return [o.other, {i}.5]; }} \
             return o.text.length + (() => a + b)(); }} f{i}({i}, 2);"
        );
    }
    format!("<!doctype html><p>x</p><script>{script} window.version = {version};</script>")
}

/// Opens the page, checks it ran, and closes it; how many functions it decoded and compiled.
fn turn(source: &str, version: usize) -> (usize, usize) {
    let before = (
        DECODES.load(Ordering::Relaxed),
        COMPILES.load(Ordering::Relaxed),
    );
    let document = HtmlEngine::native()
        .load(source, Some("https://app.test/"), PagePolicy::default())
        .expect("load");
    let _ = document.layout(Viewport::new(40, 10));
    assert_eq!(
        document.evaluate("String(window.version)").expect("eval"),
        version.to_string()
    );
    // Torn down before the next one opens: its code reached the cache.
    document.close().expect("close");
    (
        DECODES.load(Ordering::Relaxed) - before.0,
        COMPILES.load(Ordering::Relaxed) - before.1,
    )
}

#[test]
fn documents_one_after_another_run_the_kept_code_until_it_is_evicted() {
    bmux_web_api::probe::install(count);
    let first = page(1);
    // The process's first documents compile the script, then load it (its names' atoms settle
    // once documents start from the prelude's image).
    assert!(turn(&first, 1).1 >= FUNCTIONS);
    let mut decoded = Vec::new();
    for _ in 0..5 {
        decoded.push(turn(&first, 1).0);
    }
    assert!(decoded[0] >= FUNCTIONS, "{decoded:?}");
    // From then on a document decodes nothing, though none was open before it.
    let (steady_bytes, steady_live) = (code_cache_bytes(), live_bytes());
    for _ in 0..3 {
        assert_eq!(turn(&first, 1), (0, 0), "{decoded:?}");
    }
    assert_eq!(code_cache_bytes(), steady_bytes);
    assert!(live_bytes() <= steady_live + 16 * 1024);

    // Another script in a cache with no room for both: the first one's code goes, freeing about
    // what it counted.
    let limit = code_cache_limit();
    let second = page(2);
    turn(&second, 2);
    turn(&second, 2);
    turn(&second, 2);
    let (counted, live) = (code_cache_bytes(), live_bytes());
    let one = counted - steady_bytes;
    set_code_cache_limit(counted - one / 2);
    let (counted, freed) = (counted - code_cache_bytes(), live - live_bytes());
    assert!(counted > 1024 * 1024, "{counted} counted");
    assert!(
        freed <= counted && counted <= freed + freed / 8,
        "counted {counted}, freed {freed}"
    );
    // The second one's stayed; the first is compiled again.
    assert_eq!(turn(&second, 2), (0, 0));
    set_code_cache_limit(limit);
    assert!(turn(&first, 1).1 >= FUNCTIONS);

    // No room for anything: nothing is kept, and every document compiles.
    turn(&first, 1);
    set_code_cache_limit(0);
    assert_eq!(code_cache_bytes(), 0);
    let live = live_bytes();
    for _ in 0..3 {
        assert!(turn(&first, 1).1 >= FUNCTIONS);
        assert_eq!(code_cache_bytes(), 0);
    }
    let now = live_bytes();
    assert!(now <= live + 64 * 1024, "{now} bytes live, {live} before");
}
