//! Input on the native backend reaches `bmux_dom`'s element state: `:focus` and `:hover`
//! restyle the page, and hit tests use the laid-out fragments.

#![cfg(feature = "native")]

use bmux_html::HtmlEngine;
use bmux_html::models::{
    CellPoint, InputEvent, LayoutSnapshot, Modifiers, PagePolicy, PointerAction, PointerButton,
    Viewport,
};

const PAGE: &str = "<style>button:focus { font-weight: bold } p:hover { text-decoration: underline }</style>\
    <button id=b>Press</button><p id=p>hover me</p><p>other</p>";

fn run<'a>(snapshot: &'a LayoutSnapshot, text: &str) -> &'a bmux_html::models::TextRun {
    snapshot
        .runs
        .iter()
        .find(|run| run.text.contains(text))
        .unwrap_or_else(|| panic!("{text}: {:?}", snapshot.runs))
}

#[test]
fn focus_and_hover_restyle_the_page() {
    let document = HtmlEngine::native()
        .load(PAGE, None, PagePolicy::default())
        .unwrap();
    let viewport = Viewport::new(40, 10);
    let snapshot = document.layout(viewport);
    assert!(!run(&snapshot, "Press").style.bold);
    assert!(!run(&snapshot, "hover me").style.underline);
    let button = run(&snapshot, "Press").origin;
    let outcome = document
        .dispatch(InputEvent::Click { point: button })
        .unwrap();
    assert!(outcome.focus.is_some());
    let snapshot = document.layout(viewport);
    assert!(
        run(&snapshot, "Press").style.bold,
        "{:?}",
        run(&snapshot, "Press")
    );
    let target = run(&snapshot, "hover me").origin;
    document
        .dispatch(InputEvent::Pointer {
            action: PointerAction::Move,
            point: target,
            button: PointerButton::Primary,
            modifiers: Modifiers::default(),
        })
        .unwrap();
    let snapshot = document.layout(viewport);
    assert!(run(&snapshot, "hover me").style.underline);
    assert!(!run(&snapshot, "other").style.underline);
    // Focus moves away again.
    document.dispatch(InputEvent::Focus { node: None }).unwrap();
    let snapshot = document.layout(viewport);
    assert!(!run(&snapshot, "Press").style.bold);
}

#[test]
fn hit_tests_find_the_element_under_a_cell() {
    let document = HtmlEngine::native()
        .load(
            "<div id=outer style=\"padding:16px 8px\"><span id=inner>word</span></div>",
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let snapshot = document.layout(Viewport::new(40, 10));
    let word = run(&snapshot, "word").origin;
    let inner = document.hit_test(word).unwrap().node.unwrap();
    let outer = document
        .hit_test(CellPoint::new(0, word.row))
        .unwrap()
        .node
        .unwrap();
    let ids = document
        .with_page(move |hosted| {
            let page = hosted.page.borrow();
            (page.attribute(inner, "id"), page.attribute(outer, "id"))
        })
        .unwrap();
    assert_eq!(ids, (Some("inner".into()), Some("outer".into())));
}
