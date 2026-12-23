//! Long-lived documents offer the code they compiled while they live, and documents already
//! open pick it up instead of compiling it (bmux_js): a document that ran a while
//! (`bmux_web_api::platform::OFFER_AFTER` of its own time) offers once it compiled enough
//! (`OFFER_MIN_BYTES`), and a host can ask any time (`Document::offer_code`).

#![cfg(all(feature = "bmux_js", feature = "native"))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};

/// Functions compiled from source, on any thread.
static COMPILES: AtomicUsize = AtomicUsize::new(0);

fn count(phase: &'static str, start: bool) {
    if start && phase == "js-lazy-compile" {
        COMPILES.fetch_add(1, Ordering::Relaxed);
    }
}

/// A library whose big function (over the offer threshold by itself) and small one compile
/// on their first call.
fn page() -> String {
    let filler = "  // filler to make the body big\n".repeat(700);
    format!(
        "<!doctype html><p id=p>x</p><script>
function big(n) {{
{filler}  let s = 0; for (let i = 0; i < n; i++) s += i; return s;
}}
function small(n) {{ return n * 2; }}
window.ready = true;
</script>"
    )
}

fn load(source: &str) -> bmux_html::Document {
    let document = HtmlEngine::native()
        .load(source, Some("https://app.test/"), PagePolicy::default())
        .expect("load");
    let _ = document.layout(Viewport::new(40, 10));
    document
}

fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

fn compiles_in(work: impl FnOnce()) -> usize {
    let before = COMPILES.load(Ordering::Relaxed);
    work();
    COMPILES.load(Ordering::Relaxed) - before
}

#[test]
fn long_lived_documents_offer_and_open_ones_pick_it_up() {
    bmux_web_api::probe::install(count);
    let page = page();
    // A first document of the process compiles the page's script and offers it (its top
    // level); two more open beside it and load those bytes.
    let _warm = load(&page);
    let first = load(&page);
    let second = load(&page);
    // The first compiles `big` from source; before it ran long, nothing is offered.
    assert_eq!(compiles_in(|| assert_eq!(eval(&first, "big(4)"), "6")), 1);
    first.tick(Duration::from_millis(1)).expect("tick");
    // Ten seconds of its time later it offers what it compiled.
    first.tick(Duration::from_secs(11)).expect("tick");
    // The second picks `big` up from those bytes instead of compiling it.
    assert_eq!(compiles_in(|| assert_eq!(eval(&second, "big(5)"), "10")), 0);
    // What no one offered it compiles (`small`, below the threshold, and not asked for).
    assert_eq!(
        compiles_in(|| assert_eq!(eval(&second, "small(3)"), "6")),
        1
    );
    // A host may ask for an offer any time: the first offers `small` once it compiled it.
    assert_eq!(eval(&first, "small(1)"), "2");
    assert!(first.offer_code().expect("offer"));
    assert!(!first.offer_code().expect("offer again"));
    // A document opened now loads both compiled.
    let third = load(&page);
    assert_eq!(
        compiles_in(|| assert_eq!(eval(&third, "big(3) + small(2)"), "7")),
        0
    );
}
