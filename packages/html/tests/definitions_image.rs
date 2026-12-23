//! Documents set up from the process's realm image of the prelude's definitions (track J5):
//! once a document on the frozen atom base captured them, later documents copy that realm
//! and run only the attach stage. A restored document behaves as one that ran the
//! definitions: its own URL, origin and `document`, the native bindings (wrappers, reflected
//! attributes, listeners), events, timers, and state of its own.
//!
//! `BMUX_JS_DEFINITIONS_IMAGE=0` turns images off; the expected strings are the same then.

#![cfg(all(feature = "bmux_js", feature = "native"))]

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};

fn load(source: &str, base: &str) -> bmux_html::Document {
    let document = HtmlEngine::native()
        .load(source, Some(base), PagePolicy::default())
        .expect("load");
    let _ = document.layout(Viewport::new(40, 10));
    document
}

fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

const PAGE: &str = "<!doctype html><title>t</title><p id=p class='a b'>hi</p><a id=l href=x>x</a>";

/// What a page sees of its platform.
const PROBE: &str = r"
    const out = [];
    const p = document.getElementById('p');
    out.push(location.href, origin, document.baseURI, document.title, p.textContent,
      p.classList.contains('b'), p === document.querySelector('#p'), p.parentNode === document.body);
    const l = document.getElementById('l');
    out.push(l.href, l.target === '', typeof l.onclick);
    l.target = '_top'; out.push(l.getAttribute('target'));
    let seen = 0;
    p.addEventListener('click', (e) => { seen += e.bubbles ? 2 : 1; });
    p.onclick = () => { seen += 10; };
    p.dispatchEvent(new Event('click', { bubbles: true }));
    p.click();
    out.push(seen);
    const q = document.createElement('section');
    q.innerHTML = '<b>1</b><i>2</i>';
    document.body.append(q);
    out.push(q.children.length, q.lastChild.tagName, document.body.children.length);
    out.push(typeof setTimeout, typeof requestAnimationFrame, typeof fetch, typeof customElements);
    out.push(new URL('y', location.href).href, history.length, performance.getEntriesByType('navigation').length);
    window.mark = (window.mark || 0) + 1;
    out.push(window.mark);
    out.join('|');
";

#[test]
fn restored_documents_behave_as_built_ones() {
    let first = load(PAGE, "https://app.test/one/");
    let expected = eval(&first, PROBE);
    assert!(
        expected.starts_with("https://app.test/one/|https://app.test|"),
        "{expected}"
    );
    // The second document freezes the atom base, the third (on it) captures, later ones
    // restore: each sees its own document and state.
    let mut documents = Vec::new();
    for i in 0..6 {
        let base = format!("https://app{i}.test/one/");
        let document = load(PAGE, &base);
        let seen = eval(&document, PROBE);
        assert_eq!(
            seen,
            expected.replace("https://app.test", &format!("https://app{i}.test")),
            "document {i}"
        );
        // A timer and a microtask run in the document's turn.
        eval(
            &document,
            "window.ticks = 0; setTimeout(() => { ticks += 1; }, 0); Promise.resolve().then(() => { ticks += 2; });",
        );
        documents.push(document);
    }
    for (i, document) in documents.iter().enumerate() {
        document
            .tick(std::time::Duration::from_millis(100))
            .expect("tick");
        assert_eq!(
            eval(document, "ticks + '|' + window.mark"),
            "3|1",
            "document {i}"
        );
    }
    let (restored, kept) = bmux_web_api::bmux_js::definitions_image_stats();
    let on = std::env::var_os("BMUX_JS_DEFINITIONS_IMAGE").is_none_or(|v| v != "0");
    if on {
        assert!(kept, "the definitions were captured");
        assert!(restored >= 2, "{restored} documents restored");
    } else {
        assert_eq!((restored, kept), (0, false));
    }
}
