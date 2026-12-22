//! Layered painting on the native backend: scrolling moves layers, and the snapshot a scroll
//! step produces is the one a full repaint of the scrolled document produces.
//!
//! Every page here is scrolled through a script of offsets (each scroll container in turn,
//! then several together), and each step's snapshot is compared with a full repaint: a fresh
//! document laid out at the same offsets. Painted items a clip hides entirely (no row in
//! common with it) are left out of both.

#![cfg(feature = "native")]

use std::fmt::Write as _;

use bmux_html::models::{CellRect, LayoutSnapshot, PagePolicy, ScriptPolicy, Viewport};
use bmux_html::{Document, HtmlEngine};

const VIEWPORT: Viewport = Viewport::new(80, 24);

fn policy() -> PagePolicy {
    PagePolicy {
        script: ScriptPolicy::Off,
        ..PagePolicy::default()
    }
}

fn load(source: &str) -> Document {
    HtmlEngine::native()
        .load(source, None, policy())
        .expect("load")
}

/// The bmux.dev docs layout: a one-viewport document whose sidebar and content column
/// scroll.
fn docs_page(sidebar: usize, sections: usize) -> String {
    let mut html = String::from(
        r#"<!DOCTYPE html><html style="height:100%"><head><title>Docs</title></head>
<body style="height:100%;overflow:auto;margin:0">
<div id="app" style="display:flex;flex-direction:column;overflow-x:hidden;overflow-y:auto;position:relative;width:100%;height:100%">
<header style="display:flex;padding-top:12px;padding-bottom:12px;border-bottom:1px solid #333"><a href="/">bmux</a> <a href="/docs">Docs</a></header>
<main style="display:flex;flex-direction:column;min-height:0;flex-grow:1;flex-shrink:1">
<div style="display:flex;position:relative;min-height:0;flex-grow:1;flex-shrink:1">
<aside id="sidebar" style="overflow-y:auto;width:160px;min-width:160px;border-right:1px solid #333">"#,
    );
    for index in 0..sidebar {
        let _ = write!(
            html,
            "<a href=\"/docs/page-{index}\" style=\"display:block\">Sidebar {index}</a>"
        );
    }
    html.push_str(
        r##"</aside><div id="content" style="overflow-y:auto;min-height:0;flex-grow:1;flex-shrink:1"><div style="overflow-x:auto"><p><a href="#section-12">Jump to 12</a></p>"##,
    );
    for index in 0..sections {
        let _ = write!(
            html,
            "<h2 id=\"section-{index}\">Section {index}</h2><p>Paragraph {index}a with \
             <a href=\"#s{index}\">a link</a> and <code>code</code></p>\
             <p id=\"p{index}\">Paragraph {index}b <button>Press {index}</button> \
             <input value=\"field {index}\"></p>"
        );
    }
    html.push_str("</div></div></div></main></div></body></html>");
    html
}

/// Sticky, fixed, z-index, opacity, clips, nested and horizontal scrollers, tables,
/// fieldsets, ellipses, tabs and wide characters inside scroll containers.
fn mixed_page() -> String {
    let mut rows = String::new();
    for index in 0..30 {
        let _ = write!(
            rows,
            "<tr><td style=\"border:1px solid #888\">Row {index}</td><td style=\"border:1px solid #888\">\
             <a href=\"/row/{index}\">open {index}</a></td></tr>"
        );
    }
    let mut lines = String::new();
    for index in 0..40 {
        let _ = writeln!(
            lines,
            "line {index}\tcol\t{}\t日本語テキスト {index} and a long tail that runs past the right edge of the box",
            index * 7
        );
    }
    let mut items = String::new();
    for index in 0..60 {
        let _ = write!(
            items,
            "<li id=\"item-{index}\" style=\"opacity:{}\">Item {index} <em>emphasis</em> \
             <span style=\"background:#ccf\">marked</span></li>",
            if index % 5 == 0 { "0.5" } else { "1" }
        );
    }
    format!(
        r#"<!DOCTYPE html><html><head><title>Mixed</title></head><body style="margin:0">
<div id="banner" style="position:fixed;top:0;right:0;width:120px;background:#fee;z-index:5">Fixed banner</div>
<div id="outer" style="height:320px;overflow:auto;border:1px solid black;position:relative">
  <h3 style="position:sticky;top:0;background:#eef;margin:0">Sticky heading</h3>
  <div style="position:absolute;top:40px;left:200px;width:150px;height:60px;background:#fcf;z-index:2">Above content</div>
  <div style="position:relative;z-index:-1;background:#efe">Below content</div>
  <ul>{items}</ul>
  <div id="inner" style="height:96px;overflow:auto;border:1px solid #444;margin:8px">
    <pre id="code" style="margin:0">{lines}</pre>
  </div>
  <div id="wide" style="overflow-x:auto;white-space:nowrap;width:300px">
    <span>Wide row of words that keeps on going and going past the scrollport edge 日本語 with more after it</span>
  </div>
  <p style="width:200px;overflow:hidden;white-space:nowrap;text-overflow:ellipsis">An ellipsized line of text that is much longer than its box</p>
  <div id="clipper" style="height:40px;overflow:hidden;background:#ffe">
    <p>Clipped one</p><p>Clipped two</p><p>Clipped three</p><p>Clipped four</p>
  </div>
  <fieldset><legend>Legend</legend><label>Name <input value="text"></label><input type="range" value="30"></fieldset>
  <table style="border-collapse:collapse">{rows}</table>
  <svg width="64" height="32"><title>A drawing</title><rect width="64" height="32" fill="red"/></svg>
  <img alt="An image that did not load" src="missing.png">
  <div style="position:sticky;bottom:0;background:#dfd">Sticky footer</div>
</div>
<div id="ellipsis-scroller" style="width:160px;overflow:auto;white-space:nowrap;text-overflow:ellipsis">Text directly inside a scroller that ellipsizes and scrolls horizontally too</div>
<p>After the scrollers</p>
</body></html>"#
    )
}

/// Scroll containers nested three deep, near the top of the document so their content
/// scrolls above the canvas.
fn nested_page() -> String {
    let mut body = String::new();
    for index in 0..25 {
        let _ = write!(
            body,
            "<p id=\"n{index}\"><a href=\"/n/{index}\">Nested {index}</a> text</p>"
        );
    }
    format!(
        r#"<!DOCTYPE html><html><body style="margin:0">
<div id="a" style="height:200px;overflow:auto">
  <p>Top of A</p>
  <div id="b" style="height:120px;overflow:auto;margin-left:16px">
    <p>Top of B</p>
    <div id="c" style="height:64px;overflow:auto;margin-left:16px">{body}</div>
    {body}
  </div>
  {body}
</div>
<p>Below</p></body></html>"#
    )
}

/// The page set: name and source.
fn pages() -> Vec<(&'static str, String)> {
    vec![
        ("docs", docs_page(40, 30)),
        ("mixed", mixed_page()),
        ("nested", nested_page()),
        (
            "bmuxdev",
            include_str!("fixtures/bmuxdev/docs.html").to_string(),
        ),
    ]
}

/// Offsets in px each scroll container is moved through, with 8 x 16 px cells.
const OFFSETS: [(f64, f64); 11] = [
    (0.0, 16.0),
    (0.0, 32.0),
    (0.0, 48.0),
    (0.0, 80.0),
    (0.0, 128.0),
    (0.0, 208.0),
    (0.0, 640.0),
    (24.0, 64.0),
    (80.0, 96.0),
    (0.0, 100_000.0),
    (0.0, 0.0),
];

/// Every scroll container of `document` (outermost first).
fn ports(document: &Document) -> Vec<bmux_html::ScrollPort> {
    document
        .with_page(|hosted| hosted.page.borrow().scroll_ports())
        .unwrap()
}

fn set_offset(document: &Document, node: bmux_html::models::NodeId, (x, y): (f64, f64)) {
    document
        .with_page(move |hosted| {
            let _ = hosted.page.borrow_mut().set_scroll_offset(node, x, y);
        })
        .unwrap();
}

/// The scroll script: each step is the offsets of every container, as (node, offset)
/// pairs applied in order.
fn script(document: &Document) -> Vec<Vec<(bmux_html::models::NodeId, (f64, f64))>> {
    let _ = document.layout(VIEWPORT);
    let nodes: Vec<_> = ports(document).iter().map(|port| port.node).collect();
    let mut steps = Vec::new();
    for &node in &nodes {
        for offset in OFFSETS {
            steps.push(vec![(node, offset)]);
        }
    }
    // Everything scrolled at once, then back.
    steps.push(nodes.iter().map(|&node| (node, (8.0, 48.0))).collect());
    steps.push(nodes.iter().map(|&node| (node, (0.0, 96.0))).collect());
    steps.push(nodes.iter().map(|&node| (node, (0.0, 0.0))).collect());
    steps
}

/// The rows a clip hides an item spanning `rows` from entirely.
fn hidden(rows: std::ops::Range<u32>, clip: Option<CellRect>) -> bool {
    let Some(clip) = clip else {
        return false;
    };
    let shown = clip.rows();
    if rows.is_empty() {
        !shown.contains(&rows.start)
    } else {
        rows.end <= shown.start || rows.start >= shown.end
    }
}

/// `snapshot` without the painted items their clips hide entirely, with its bands indexed
/// again.
fn culled(snapshot: &LayoutSnapshot) -> LayoutSnapshot {
    let mut out = snapshot.clone();
    out.boxes
        .retain(|item| !hidden(item.rect.rows(), item.clip));
    out.rules.retain(|rule| {
        let rows = match rule.axis {
            bmux_html::models::RuleAxis::Horizontal => rule.start.row..rule.start.row + 1,
            bmux_html::models::RuleAxis::Vertical => {
                rule.start.row..rule.start.row.saturating_add(rule.length)
            }
        };
        !hidden(rows, rule.clip)
    });
    out.runs
        .retain(|run| !hidden(run.origin.row..run.origin.row + 1, run.clip));
    out.islands
        .retain(|island| !hidden(island.rect.rows(), island.clip));
    bmux_html::snapshot::index_bands(&mut out, bmux_html::snapshot::DEFAULT_BAND_ROWS);
    out
}

/// Every step of every page's scroll script, culled, as text.
fn record(name: &str, source: &str) -> String {
    let document = load(source);
    let mut out = String::new();
    let snapshot = document.layout(VIEWPORT);
    let _ = writeln!(out, "== {name} initial\n{:#?}", culled(&snapshot));
    for (index, step) in script(&document).into_iter().enumerate() {
        for (node, offset) in step {
            set_offset(&document, node, offset);
        }
        let snapshot = document.layout(VIEWPORT);
        let _ = writeln!(out, "== {name} step {index}\n{:#?}", culled(&snapshot));
    }
    out
}

/// Writes every page's culled snapshots to `$LAYER_GOLDEN_OUT/<page>.txt`, to compare
/// renderers across a change: run it before and after and diff the directories.
#[test]
#[ignore = "migration aid"]
fn dump_layer_goldens() {
    let dir = std::env::var("LAYER_GOLDEN_OUT").expect("LAYER_GOLDEN_OUT");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, source) in pages() {
        std::fs::write(format!("{dir}/{name}.txt"), record(name, &source)).unwrap();
    }
}

/// A full repaint of `document` as it is scrolled: laid out from scratch (a viewport change
/// and back), so nothing from earlier paints is reused.
fn full_repaint(document: &Document) -> std::sync::Arc<LayoutSnapshot> {
    let _ = document.layout(VIEWPORT.with_color_scheme(bmux_html::models::ColorScheme::Dark));
    document.layout(VIEWPORT)
}

/// The first line where two snapshots' dumps differ, with some context.
fn first_difference(expected: &LayoutSnapshot, actual: &LayoutSnapshot) -> Option<String> {
    let expected = format!("{expected:#?}");
    let actual = format!("{actual:#?}");
    let line = expected
        .lines()
        .zip(actual.lines())
        .position(|(a, b)| a != b)
        .or_else(|| {
            (expected.lines().count() != actual.lines().count())
                .then(|| expected.lines().count().min(actual.lines().count()))
        })?;
    let context = |text: &str| {
        text.lines()
            .skip(line.saturating_sub(8))
            .take(12)
            .collect::<Vec<_>>()
            .join("\n")
    };
    Some(format!(
        "line {line}\n--- full repaint\n{}\n--- scrolled\n{}",
        context(&expected),
        context(&actual)
    ))
}

#[test]
fn scroll_steps_match_a_full_repaint() {
    for (name, source) in pages() {
        let document = load(&source);
        let reference = load(&source);
        let steps = script(&document);
        let _ = reference.layout(VIEWPORT);
        let nodes: Vec<_> = ports(&document).iter().map(|port| port.node).collect();
        let reference_nodes: Vec<_> = ports(&reference).iter().map(|port| port.node).collect();
        assert_eq!(nodes.len(), reference_nodes.len(), "{name}");
        // The real page has many containers: every third step of its script is enough.
        let stride = if name == "bmuxdev" { 3 } else { 1 };
        for (index, step) in steps.into_iter().enumerate() {
            for (node, offset) in step {
                set_offset(&document, node, offset);
                let at = nodes.iter().position(|&n| n == node).unwrap();
                set_offset(&reference, reference_nodes[at], offset);
            }
            let scrolled = document.layout(VIEWPORT);
            if index % stride != 0 {
                continue;
            }
            let expected = full_repaint(&reference);
            if let Some(difference) = first_difference(&expected, &scrolled) {
                panic!("{name} step {index}: {difference}");
            }
        }
    }
}

/// Whether `rect` shows: inside the viewport and inside every scroll container around
/// `node` (cut to that container's own clip).
fn visible(
    document: &Document,
    snapshot: &LayoutSnapshot,
    node: bmux_html::models::NodeId,
    rect: CellRect,
) -> bool {
    let viewport = CellRect::new(0, 0, u32::from(VIEWPORT.cols), u32::from(VIEWPORT.rows));
    if rect.intersection(&viewport) != rect {
        return false;
    }
    let chain = document
        .with_page(move |hosted| hosted.page.borrow().scroll_ancestors(node))
        .unwrap()
        .unwrap_or_default();
    chain.iter().all(|container| {
        snapshot
            .scroll_containers
            .iter()
            .find(|c| c.node == *container)
            .is_some_and(|c| {
                let port = c.clip.map_or(c.rect, |clip| c.rect.intersection(&clip));
                rect.intersection(&port) == rect
            })
    })
}

/// The snapshot lists the links, anchors and focus targets of what the scrollports show
/// (with a margin), exactly as the whole document has them; what they scroll away is
/// left to the document's queries.
#[test]
fn snapshot_metadata_is_the_whole_documents_where_it_shows() {
    for (name, source) in pages() {
        let document = load(&source);
        let steps = script(&document);
        let stride = if name == "bmuxdev" { 3 } else { 1 };
        let mut checked = 0;
        for (index, step) in steps.into_iter().enumerate() {
            for (node, offset) in step {
                set_offset(&document, node, offset);
            }
            let snapshot = document.layout(VIEWPORT);
            if index % stride != 0 {
                continue;
            }
            let whole = document
                .snapshot(bmux_html::SnapshotRequest::whole(
                    bmux_html::SnapshotOffsets::Current,
                ))
                .unwrap()
                .unwrap();
            for anchor in &snapshot.anchors {
                assert!(
                    whole.anchors.contains(anchor),
                    "{name} step {index}: {anchor:?}"
                );
            }
            for focusable in &snapshot.focusables {
                assert!(
                    whole.focusables.contains(focusable),
                    "{name} step {index}: {focusable:?}"
                );
            }
            for anchor in &whole.anchors {
                if visible(&document, &snapshot, anchor.node, anchor.rect) {
                    checked += 1;
                    assert!(
                        snapshot.anchors.contains(anchor),
                        "{name} step {index}: {anchor:?}"
                    );
                }
            }
            for focusable in &whole.focusables {
                if visible(&document, &snapshot, focusable.node, focusable.rect) {
                    checked += 1;
                    assert!(
                        snapshot.focusables.contains(focusable),
                        "{name} step {index}: {focusable:?}"
                    );
                }
            }
            for link in &whole.links {
                let mine = snapshot
                    .links
                    .iter()
                    .find(|l| l.node == link.node && l.href == link.href);
                for rect in &link.rects {
                    if visible(&document, &snapshot, link.node, *rect) {
                        checked += 1;
                        assert!(
                            mine.is_some_and(|l| l.rects.contains(rect)),
                            "{name} step {index}: {link:?}"
                        );
                    }
                }
            }
            for link in &snapshot.links {
                let full = whole
                    .links
                    .iter()
                    .find(|l| l.node == link.node && l.href == link.href)
                    .unwrap();
                assert!(
                    link.rects.iter().all(|r| full.rects.contains(r)),
                    "{name} step {index}"
                );
            }
        }
        assert!(checked > 0, "{name}");
    }
}
