//! Simulator-specific behavior: recorded DOM operations and determinism.

#![cfg(feature = "simulator")]

use std::sync::{Arc, Mutex};

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};
use bmux_html::simulator::{DomOperation, SimulatorOptions};

#[test]
fn dom_operations_are_recorded_in_order() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let engine = HtmlEngine::simulator_with(SimulatorOptions {
        log: Some(Arc::clone(&log)),
    });
    let document = engine
        .load(
            "<body><p id=\"a\">x</p></body>",
            None,
            PagePolicy::default(),
        )
        .unwrap();
    document
        .with_page(|hosted| {
            let mut page = hosted.page.borrow_mut();
            let target = page.element_by_id("a").unwrap();
            let span = page.create_element("SPAN");
            page.insert_before(target, span, None).unwrap();
            page.set_attribute(span, "class", "c").unwrap();
            page.remove(span).unwrap();
            page.release(span);
        })
        .unwrap();
    let operations = log.lock().unwrap().clone();
    let kinds: Vec<&str> = operations
        .iter()
        .map(|operation| match operation {
            DomOperation::CreateElement { tag, .. } => {
                assert_eq!(tag, "span");
                "create"
            }
            DomOperation::Insert { .. } => "insert",
            DomOperation::SetAttribute { name, value, .. } => {
                assert_eq!((name.as_str(), value.as_str()), ("class", "c"));
                "set"
            }
            DomOperation::Remove { .. } => "remove",
            DomOperation::Release { freed, .. } => {
                assert_eq!(*freed, 1);
                "release"
            }
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(kinds, ["create", "insert", "set", "remove", "release"]);
}

#[test]
fn layouts_are_deterministic() {
    let source = "<h1>T</h1><p>some <b>text</b> 中文 👍🏽</p><ul><li>a</li></ul><table border=1><tr><td>x</td><td>y</td></tr></table>";
    let first = HtmlEngine::simulator()
        .load(source, None, PagePolicy::default())
        .unwrap()
        .layout(Viewport::new(30, 10));
    let second = HtmlEngine::simulator()
        .load(source, None, PagePolicy::default())
        .unwrap()
        .layout(Viewport::new(30, 10));
    assert_eq!(first, second);
}

#[test]
fn streaming_documents_reload_their_source_in_full() {
    let document = HtmlEngine::simulator()
        .load_streaming(None, PagePolicy::default())
        .unwrap();
    document.update("<p>first</p><p>sec").unwrap();
    let partial = document.layout(Viewport::new(40, 10));
    assert!(partial.streaming);
    assert!(partial.runs.iter().any(|run| run.text.contains("sec")));
    document.update("<p>first</p><p>second</p>").unwrap();
    let complete = document.layout(Viewport::new(40, 10));
    assert!(complete.runs.iter().any(|run| run.text.contains("second")));
}

#[test]
fn backends_without_scroll_containers_leave_scrolling_to_the_host() {
    use bmux_html::models::{CellPoint, InputEvent, Modifiers, ScrollGranularity, ScrollRequest};
    let document = HtmlEngine::simulator()
        .load("<p>one</p><p>two</p>", None, PagePolicy::default())
        .unwrap();
    let snapshot = document.layout(Viewport::new(40, 10));
    assert!(snapshot.scroll_containers.is_empty());
    let outcome = document
        .dispatch(InputEvent::Wheel {
            point: CellPoint::new(0, 0),
            delta_cols: 0,
            delta_rows: 3,
            modifiers: Modifiers::default(),
        })
        .unwrap();
    assert_eq!(
        outcome.unconsumed_scroll,
        Some(ScrollRequest {
            delta_cols: 0,
            delta_rows: 3,
            granularity: ScrollGranularity::Line,
        })
    );
    let outcome = document
        .dispatch(InputEvent::Scroll {
            point: None,
            delta_cols: 0,
            delta_rows: -1,
            granularity: ScrollGranularity::Page,
        })
        .unwrap();
    assert_eq!(
        outcome.unconsumed_scroll.map(|request| request.delta_rows),
        Some(-1)
    );
}
