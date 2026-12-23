//! Script listeners on native go through `bmux_dom`'s event dispatch: one path for host
//! events and script events, with capture / target / bubble, shadow retargeting, passive
//! defaults and `once`.

#![cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]

use bmux_html::HtmlEngine;
use bmux_html::models::{CellPoint, InputEvent, PagePolicy, Viewport};

const PAGE: &str = r#"<!DOCTYPE html><body>
<div id="outer"><button id="plain">Plain</button></div>
<x-widget id="widget" style="display: block"></x-widget>
<p id="handled" onclick="log.push('attribute:' + event.eventPhase)">Handled</p>
<script>
  window.log = [];
  const root = document.getElementById("widget").attachShadow({ mode: "open" });
  root.innerHTML = '<span id="inner">Inside the shadow tree</span>';
  const inner = root.getElementById("inner");
  document.addEventListener("click", (e) => {
    log.push("document:" + (e.target.id || e.target.nodeName) + ":" + e.composedPath().length);
  });
  document.body.addEventListener("click", (e) => log.push("body-capture:" + e.eventPhase), true);
  inner.addEventListener("click", (e) => log.push("inner:" + e.target.id + ":" + e.eventPhase));
  root.addEventListener("click", (e) => log.push("shadow-root:" + e.target.id));
  document.getElementById("outer").addEventListener("click", (e) => {
    log.push("outer:" + e.target.id);
    e.stopPropagation();
  });
  let onceCount = 0;
  document.getElementById("plain").addEventListener("ping", () => onceCount++, { once: true });
  window.addEventListener("wheel", (e) => { e.preventDefault(); log.push("wheel:" + e.defaultPrevented); });
  document.getElementById("handled").addEventListener("click", () => log.push("listener"));
  window.report = () => {
    const plain = document.getElementById("plain");
    plain.dispatchEvent(new Event("ping"));
    plain.dispatchEvent(new Event("ping"));
    const notCanceled = window.dispatchEvent(new WheelEvent("wheel", { cancelable: true }));
    return [onceCount, notCanceled].join(",");
  };
</script></body>"#;

/// The first cell of the element with `id` in the latest layout.
fn cell_of(document: &bmux_html::Document, id: &str) -> CellPoint {
    let id = id.to_string();
    document
        .with_page(move |hosted| {
            let page = hosted.page.borrow();
            let node = page.element_by_id(&id).expect("element");
            let rect = page.node_rect(node).expect("laid out");
            CellPoint::new(rect.col, rect.row)
        })
        .unwrap()
}

fn log(document: &bmux_html::Document) -> String {
    document.evaluate("log.join(' ')").unwrap()
}

#[test]
fn host_clicks_retarget_across_the_shadow_boundary() {
    let document = HtmlEngine::native()
        .load(PAGE, None, PagePolicy::default())
        .unwrap();
    let _ = document.layout(Viewport::new(60, 20));
    let at = cell_of(&document, "widget");
    document.dispatch(InputEvent::Click { point: at }).unwrap();
    let log = log(&document);
    // Inside the tree the real target; outside, the host. The composed path holds the
    // shadow tree's nodes (span, shadow root) as well as the document's.
    assert!(log.contains("body-capture:1"), "{log}");
    assert!(log.contains("inner:inner:2"), "{log}");
    assert!(log.contains("shadow-root:inner"), "{log}");
    assert!(log.contains("document:widget:"), "{log}");
    let path: usize = log
        .split(' ')
        .find_map(|entry| entry.strip_prefix("document:widget:"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        path >= 7,
        "span, shadow root, x-widget, body, html, document, window: {log}"
    );
}

#[test]
fn propagation_handlers_once_and_passive_defaults() {
    let document = HtmlEngine::native()
        .load(PAGE, None, PagePolicy::default())
        .unwrap();
    let _ = document.layout(Viewport::new(60, 20));
    let at = cell_of(&document, "plain");
    document.dispatch(InputEvent::Click { point: at }).unwrap();
    let log_text = log(&document);
    assert!(log_text.contains("outer:plain"), "{log_text}");
    assert!(
        !log_text.contains("document:plain"),
        "stopPropagation ends the bubble: {log_text}"
    );
    let at = cell_of(&document, "handled");
    document.dispatch(InputEvent::Click { point: at }).unwrap();
    let log_text = log(&document);
    // The attribute handler registered when the first click reached it (after the
    // listener added by the script) and ran at target.
    let listener = log_text.find("listener").expect(&log_text);
    let attribute = log_text.find("attribute:2").expect(&log_text);
    assert!(listener < attribute, "{log_text}");
    // `once` listeners run once; window wheel listeners are passive by default, so
    // preventDefault does nothing.
    assert_eq!(document.evaluate("report()").unwrap(), "1,true");
    assert!(log(&document).contains("wheel:false"));
}

#[test]
fn content_visibility_auto_reports_its_state_changes() {
    let mut page = String::from(
        "<!DOCTYPE html><style>section { content-visibility: auto; \
         contain-intrinsic-size: auto 2em }</style><body style='margin:0'>",
    );
    for index in 0..100 {
        page.push_str(&format!(
            "<section id=s{index}><p>Section {index}</p></section>"
        ));
    }
    page.push_str(
        "<script>window.log = []; for (const s of document.querySelectorAll('section')) \
         s.addEventListener('contentvisibilityautostatechange', (e) => log.push(e.target.id \
         + ':' + e.skipped + ':' + (e instanceof ContentVisibilityAutoStateChangeEvent) + ':' \
         + e.bubbles));</script></body>",
    );
    let document = HtmlEngine::native()
        .load(&page, None, PagePolicy::default())
        .unwrap();
    document.set_root_window(Some(0..20)).unwrap();
    for _ in 0..4 {
        let _ = document.layout(Viewport::new(60, 20));
    }
    let first = log(&document);
    assert!(first.contains("s0:false:true:false"), "{first}");
    assert!(first.contains("s90:true:true:false"), "{first}");
    assert_eq!(first.split(' ').count(), 100, "one each: {first}");
    document.evaluate("log.length = 0").unwrap();
    // The window moves down: the first sections skip, those it reaches show.
    document.set_root_window(Some(180..200)).unwrap();
    for _ in 0..4 {
        let _ = document.layout(Viewport::new(60, 20));
    }
    let moved = log(&document);
    assert!(moved.contains("s0:true"), "{moved}");
    assert!(moved.contains("s80:false"), "{moved}");
    assert!(
        !moved.contains("s50:"),
        "unchanged ones stay quiet: {moved}"
    );
    let constructed = document
        .evaluate("new ContentVisibilityAutoStateChangeEvent('x', { skipped: true }).skipped")
        .unwrap();
    assert_eq!(constructed, "true");
}
