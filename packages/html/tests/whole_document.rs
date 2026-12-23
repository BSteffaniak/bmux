//! Whole-document queries on a windowed page: with a root window, the native backend lays
//! out progressively (the root's flow stops below the window) and skips
//! `content-visibility: auto` contents off it. Every query over the whole document must
//! still answer as it does on the same page laid out whole.

#![cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]

use std::fmt::Write as _;

use bmux_html::models::{CellPixels, CellRect, PagePolicy, Viewport};
use bmux_html::{Document, HtmlEngine, PrintSetup, SnapshotOffsets, SnapshotRequest};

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
    let snapshot = document
        .snapshot(SnapshotRequest::whole(SnapshotOffsets::Origin))
        .unwrap();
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
    // The parts of the whole document a query asks for alone.
    for (label, request) in [
        ("markers", SnapshotRequest::markers(SnapshotOffsets::Origin)),
        (
            "containing",
            SnapshotRequest::containing("needle27", SnapshotOffsets::Origin),
        ),
        (
            "band",
            SnapshotRequest::band(200..230, SnapshotOffsets::Origin),
        ),
        (
            "metadata",
            SnapshotRequest::metadata(SnapshotOffsets::Current),
        ),
    ] {
        let part = document
            .snapshot(request)
            .unwrap()
            .expect("native snapshots");
        out.push(format!(
            "snapshot {label} runs {:?} links {} focusables {} anchors {}",
            part.runs
                .iter()
                .map(|run| (run.origin, run.text.clone()))
                .collect::<Vec<_>>(),
            part.links.len(),
            part.focusables.len(),
            part.anchors.len()
        ));
    }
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

/// Text where a block's runs differ from its laid-out text: soft hyphens, tabs, no-break
/// spaces, right-to-left text, an ellipsis, generated content, a block interrupting an
/// inline (two inline formatting contexts in one block), list markers and a scroll pane.
const TRICKY: &str = "<!DOCTYPE html><body style='margin:0'>\
    <p>ex\u{ad}ample hy\u{ad}phen\u{ad}ated words</p>\
    <pre>tab\tseparated\tcolumns</pre>\
    <p>no\u{a0}break space and two  spaces</p>\
    <p dir=rtl>\u{5e9}\u{5dc}\u{5d5}\u{5dd} mixed abc</p>\
    <div style='width:10em;overflow:hidden;white-space:nowrap;text-overflow:ellipsis'>\
    an ellipsized line that keeps going well past its box</div>\
    <p class=gen>generated</p><style>.gen::before { content: 'before ' } \
    .gen::after { content: ' after' }</style>\
    <div>inline start <span>outer <div>inner block</div> outer end</span> inline end</div>\
    <ol><li>first item</li><li>second item</li></ol>\
    <ul style='list-style-position:inside'><li>inside item</li></ul>\
    <div style='height:2em;overflow:auto'><p>pane one</p><p>pane two</p><p>pane three</p></div>\
    </body>";

/// Searching the text a query may be in finds what searching the whole document does.
#[test]
fn finding_in_the_text_that_may_match_finds_what_the_whole_document_does() {
    let document = HtmlEngine::native()
        .load(TRICKY, None, PagePolicy::default())
        .unwrap();
    let _ = document.layout(Viewport::new(30, 10));
    let whole = document
        .snapshot(SnapshotRequest::whole(SnapshotOffsets::Origin))
        .unwrap()
        .unwrap();
    for query in [
        "example",
        "ex ample",
        "hyphen",
        "phen ated",
        "tab",
        "tab separated",
        "separated col",
        "no break",
        "two spaces",
        "two  spaces",
        "abc",
        "mixed",
        "\u{5dc}",
        "ellipsized",
        "past its",
        "\u{2026}",
        "before gen",
        "generated after",
        "start outer",
        "outer inner",
        "inner block",
        "outer end inline",
        "first",
        "item",
        "inside item",
        "\u{2022}",
        "pane three",
        " ",
        "e",
        "zzz",
    ] {
        let expected = bmux_html::snapshot::find(&whole, query);
        let part = document
            .snapshot(SnapshotRequest::containing(query, SnapshotOffsets::Origin))
            .unwrap()
            .unwrap();
        assert_eq!(
            bmux_html::snapshot::find(&part, query),
            expected,
            "{query:?}"
        );
        // `find_all` gives each match where revealing it puts it.
        let found: Vec<_> = document
            .find_all(query)
            .unwrap()
            .into_iter()
            .map(|found| (found.found.context, found.found.source))
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|found| (found.context, found.source))
            .collect();
        assert_eq!(found, expected, "{query:?}");
    }
}
