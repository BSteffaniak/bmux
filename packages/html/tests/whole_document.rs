//! Whole-document queries on a windowed page: with a root window, the native backend lays
//! out progressively (the root's flow stops below the window) and skips
//! `content-visibility: auto` contents off it. Every query over the whole document must
//! still answer as it does on the same page laid out whole.

#![cfg(all(feature = "native", feature = "quickjs"))]

use std::fmt::Write as _;

use bmux_html::models::{CellPixels, CellRect, PagePolicy, Viewport};
use bmux_html::{Document, HtmlEngine, PrintSetup, SnapshotOffsets};

const VIEWPORT: Viewport = Viewport::new(60, 20);

/// Sections, every other one `content-visibility: auto`, each with an anchor, a link and
/// a button; a pane with its own lines; a target near the end.
fn source() -> String {
    let mut body = String::from(
        "<!DOCTYPE html><style>.cv { content-visibility: auto; contain-intrinsic-size: auto \
         3em } p { margin: 0 }</style><body style='margin:0'>\
         <div id=pane style='height:4em;overflow:auto'>",
    );
    for index in 0..30 {
        let _ = write!(
            body,
            "<p>Pane line {index} <a href='#p{index}'>pane{index}</a></p>"
        );
    }
    body.push_str("</div>");
    for index in 0..300 {
        let class = if index % 2 == 0 { "cv" } else { "" };
        let _ = write!(
            body,
            "<section class='{class}' id=s{index}><h2 style='margin:0'>Heading {index}</h2>\
             <p>Text {index} with a <a id=a{index} href='#s{index}'>link {index}</a> and \
             <button id=b{index}>button {index}</button> needle{index}x.</p></section>"
        );
    }
    body.push_str("<p id=target>The far target</p></body>");
    body
}

fn load(window: bool) -> Document {
    let document = HtmlEngine::native()
        .load(&source(), None, PagePolicy::default())
        .unwrap();
    if window {
        document.set_root_window(Some(0..20)).unwrap();
    }
    // One layout, as a host's first frame: progressive (a document laid out with scripts
    // goes on while scripts or skipped contents change it), with skipped contents.
    let snapshot = document.layout(VIEWPORT);
    assert!(snapshot.error.is_none());
    document
}

/// Every whole-document query's answer, as text.
fn answers(document: &Document) -> Vec<String> {
    let mut out = Vec::new();
    let found = document.find_all("needle250x").unwrap();
    out.push(format!("find_all {found:?}"));
    let all = document.find_all("needle").unwrap();
    out.push(format!("find_all count {}", all.len()));
    let anchor = document.anchor("#s280").unwrap();
    out.push(format!("anchor {anchor:?}"));
    out.push(format!(
        "anchor pane {:?}",
        document.anchor("#target").unwrap()
    ));
    let mut from = None;
    for step in 0..3 {
        let next = document.focus_step(from, true).unwrap();
        out.push(format!("focus_step back {step} {next:?}"));
        from = next.map(|next| next.focusable.node);
    }
    let first = document.focus_step(None, false).unwrap();
    out.push(format!("focus_step {first:?}"));
    let snapshot = document.full_snapshot(SnapshotOffsets::Origin).unwrap();
    let snapshot = snapshot.expect("native snapshots");
    out.push(format!(
        "full_snapshot rows {} runs {} links {} focusables {} anchors {}",
        snapshot.rows,
        snapshot.runs.len(),
        snapshot.links.len(),
        snapshot.focusables.len(),
        snapshot.anchors.len()
    ));
    out.push(format!(
        "full_snapshot texts {:?}",
        snapshot
            .runs
            .iter()
            .filter(|run| run.text.contains("Text 29") || run.text.contains("ing 290"))
            .map(|run| (run.origin, run.text.clone()))
            .collect::<Vec<_>>()
    ));
    let target = document.with_page(|hosted| {
        let page = hosted.page.borrow();
        page.element_by_id("b290").expect("button")
    });
    let target = target.unwrap();
    out.push(format!(
        "focus_target {:?}",
        document.focus_target(target).unwrap()
    ));
    let rows = snapshot
        .runs
        .iter()
        .find(|run| run.text.contains("Text 270"))
        .map_or(0, |run| run.origin.row);
    let links = document.links_in(CellRect::new(0, rows, 60, 3)).unwrap();
    out.push(format!("links_in {links:?}"));
    out.push(format!(
        "script geometry {}",
        document
            .evaluate(
                "const t = document.getElementById('target'); const r = t.getBoundingClientRect(); \
                 const a = document.getElementById('a260'); \
                 [r.top, r.height, t.offsetTop, t.offsetHeight, a.offsetLeft, a.clientWidth, \
                 document.documentElement.scrollHeight, document.getElementById('pane').scrollHeight].join(',')"
            )
            .unwrap()
    ));
    document
        .evaluate("document.getElementById('s240').scrollIntoView()")
        .unwrap();
    out.push(format!(
        "scroll_into_view {:?}",
        document.take_reveal().unwrap()
    ));
    out.push(format!(
        "scroll_into_view pane {}",
        document
            .evaluate("document.getElementById('pane').lastElementChild.scrollIntoView(); document.getElementById('pane').scrollTop")
            .unwrap()
    ));
    let pages = document
        .paginate(PrintSetup::a4(CellPixels::new(8, 16)))
        .unwrap()
        .expect("native paginates");
    out.push(format!(
        "paginate {} pages, last {:?}",
        pages.len(),
        pages.last().map(|page| page
            .snapshot
            .runs
            .iter()
            .map(|run| run.text.clone())
            .collect::<Vec<_>>())
    ));
    out
}

#[test]
fn every_whole_document_query_answers_as_on_the_page_laid_out_whole() {
    let whole = answers(&load(false));
    let windowed = answers(&load(true));
    assert_eq!(whole.len(), windowed.len());
    for (whole, windowed) in whole.iter().zip(&windowed) {
        assert_eq!(windowed, whole);
    }
    // The answers say something: a match, targets, geometry, pages.
    for (answer, absent) in whole
        .iter()
        .zip(["found: FindMatch", "count 300", "Some(", "Some("])
    {
        assert!(answer.contains(absent), "{answer}");
    }
    println!("{}", whole.join("\n"));
}
