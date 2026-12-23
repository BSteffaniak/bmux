//! Scroll containers on the native backend (CSS Overflow 3, CSSOM View).
//!
//! The fixture replicates <https://bmux.dev/docs>: a 100%-height `html` / `body` (whose
//! `overflow` propagates to the viewport), a full-height flex column that scrolls, and a
//! sidebar and a main content column that are their own scroll containers. The document is
//! exactly one viewport tall; all scrolling happens inside the containers.

#![cfg(feature = "native")]

use bmux_html::models::{
    Activation, CellPoint, CellRect, InputEvent, LayoutSnapshot, Modifiers, NodeId, PagePolicy,
    ScriptPolicy, ScrollContainer, ScrollGranularity, ScrollRequest, TextRun, Viewport,
};
use bmux_html::{Document, HtmlEngine, SnapshotOffsets, SnapshotRequest};

const VIEWPORT: Viewport = Viewport::new(80, 24);

/// The bmux.dev docs layout with `sidebar` sidebar links and `sections` content sections
/// (each a heading and two paragraphs), plus `extra` markup at the end of `<body>`.
fn docs_page(sidebar: usize, sections: usize, extra: &str) -> String {
    let mut html = String::from(
        r#"<!DOCTYPE html><html style="height:100%"><head><title>Docs</title></head>
<body style="height:100%;overflow:auto;margin:0">
<div id="app" style="display:flex;flex-direction:column;overflow-x:hidden;overflow-y:auto;position:relative;width:100%;height:100%">
<header style="display:flex;padding-top:12px;padding-bottom:12px;border-bottom:1px solid #333"><a href="/">bmux</a> <a href="/docs">Docs</a></header>
<main style="display:flex;flex-direction:column;min-height:0;flex-grow:1;flex-shrink:1">
<div id="docs-main" style="display:flex;position:relative;min-height:0;flex-grow:1;flex-shrink:1">
<aside id="sidebar" style="overflow-y:auto;width:160px;min-width:160px;border-right:1px solid #333">"#,
    );
    for index in 0..sidebar {
        html.push_str(&format!(
            "<a href=\"/docs/page-{index}\" style=\"display:block\">Sidebar {index}</a>"
        ));
    }
    html.push_str(
        r##"</aside><div id="content" style="overflow-y:auto;min-height:0;flex-grow:1;flex-shrink:1"><div id="docs-body" style="overflow-x:auto"><p><a href="#section-12">Jump to 12</a></p>"##,
    );
    for index in 0..sections {
        html.push_str(&format!(
            "<h2 id=\"section-{index}\">Section {index}</h2><p>Paragraph {index}a</p><p>Paragraph {index}b</p>"
        ));
    }
    html.push_str(
        r#"<p><a id="deep" href="/docs/deep">Deep link</a> <button id="deep-button">Deep button</button></p></div></div></div></main></div>"#,
    );
    html.push_str(extra);
    html.push_str("</body></html>");
    html
}

fn static_policy() -> PagePolicy {
    PagePolicy {
        script: ScriptPolicy::Off,
        ..PagePolicy::default()
    }
}

fn load(source: &str) -> Document {
    HtmlEngine::native()
        .load(source, None, static_policy())
        .expect("load")
}

fn element(document: &Document, id: &str) -> NodeId {
    let id = id.to_string();
    document
        .with_page(move |hosted| hosted.page.borrow().element_by_id(&id))
        .unwrap()
        .unwrap_or_else(|| panic!("no element"))
}

fn container(snapshot: &LayoutSnapshot, node: NodeId) -> &ScrollContainer {
    snapshot
        .scroll_containers
        .iter()
        .find(|container| container.node == node)
        .unwrap_or_else(|| {
            panic!(
                "{node} is no scroll container: {:?}",
                snapshot.scroll_containers
            )
        })
}

fn run<'a>(snapshot: &'a LayoutSnapshot, text: &str) -> &'a TextRun {
    snapshot
        .runs
        .iter()
        .find(|run| run.text.contains(text))
        .unwrap_or_else(|| panic!("no run {text}"))
}

/// Whether a run shows: inside its clip.
fn shows(run: &TextRun) -> bool {
    run.clip.is_none_or(|clip| clip.contains(run.origin))
}

fn wheel(point: CellPoint, delta_rows: i32) -> InputEvent {
    InputEvent::Wheel {
        point,
        delta_cols: 0,
        delta_rows,
        modifiers: Modifiers::default(),
    }
}

fn keyboard(delta_rows: i32, granularity: ScrollGranularity) -> InputEvent {
    InputEvent::Scroll {
        point: None,
        delta_cols: 0,
        delta_rows,
        granularity,
    }
}

/// A cell inside a container's scrollport.
fn inside(container: &ScrollContainer) -> CellPoint {
    CellPoint::new(container.rect.col + 1, container.rect.row + 1)
}

#[test]
fn the_document_is_one_viewport_tall() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(snapshot.rows, u32::from(VIEWPORT.rows));
    assert_eq!(snapshot.cols, u32::from(VIEWPORT.cols));
    let bands_end = snapshot.bands.last().map(|band| band.rows.end);
    assert_eq!(bands_end, Some(u32::from(VIEWPORT.rows)));
    let sidebar = container(&snapshot, element(&document, "sidebar"));
    let content = container(&snapshot, element(&document, "content"));
    // `overflow-y: auto` makes `overflow-x` compute to `auto` as well.
    assert!(sidebar.scrolls_y && sidebar.scrolls_x, "{sidebar:?}");
    assert!(content.scrolls_y, "{content:?}");
    assert!(sidebar.overflows() && content.overflows());
    assert!(content.extent.row > 100, "{content:?}");
    assert_eq!(content.offset, CellPoint::new(0, 0));
    // The app column scrolls too but has nothing to scroll; the body is not a scroll
    // container (its overflow went to the viewport).
    let app = container(&snapshot, element(&document, "app"));
    assert!(!app.overflows(), "{app:?}");
    let body = document
        .with_page(|hosted| {
            let page = hosted.page.borrow();
            page.query_selector_all("body").unwrap()[0]
        })
        .unwrap();
    assert!(snapshot.scroll_containers.iter().all(|c| c.node != body));
    // Content below the scrollports is clipped (left out of the snapshot), its links
    // with it.
    assert!(
        !snapshot
            .runs
            .iter()
            .any(|run| run.text.contains("Deep link") && shows(run))
    );
    assert!(
        snapshot
            .links
            .iter()
            .all(|link| !link.href.ends_with("/docs/deep") || link.rects.is_empty()),
        "{:?}",
        snapshot.links
    );
}

#[test]
fn the_wheel_scrolls_the_container_under_the_pointer() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let sidebar_node = element(&document, "sidebar");
    let content_node = element(&document, "content");
    let first = run(&snapshot, "Paragraph 0a").origin;
    let outcome = document.dispatch(wheel(first, 3)).unwrap();
    assert_eq!(outcome.unconsumed_scroll, None);
    assert!(!outcome.dirty.is_clean());
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(snapshot.rows, u32::from(VIEWPORT.rows));
    assert_eq!(
        container(&snapshot, content_node).offset,
        CellPoint::new(0, 3)
    );
    assert_eq!(
        container(&snapshot, sidebar_node).offset,
        CellPoint::new(0, 0)
    );
    let moved = run(&snapshot, "Paragraph 0a");
    assert_eq!(moved.origin.row + 3, first.row);
    // The sidebar scrolls on its own.
    let sidebar = container(&snapshot, sidebar_node).clone();
    let outcome = document.dispatch(wheel(inside(&sidebar), 2)).unwrap();
    assert_eq!(outcome.unconsumed_scroll, None);
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(
        container(&snapshot, sidebar_node).offset,
        CellPoint::new(0, 2)
    );
    assert_eq!(
        container(&snapshot, content_node).offset,
        CellPoint::new(0, 3)
    );
}

#[test]
fn scrolling_past_the_end_reports_unconsumed_scroll() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let content_node = element(&document, "content");
    let point = run(&snapshot, "Paragraph 0a").origin;
    // At the top, scrolling up has nowhere to go: the app column cannot scroll either, so
    // it comes back to the host.
    let outcome = document.dispatch(wheel(point, -3)).unwrap();
    assert_eq!(
        outcome.unconsumed_scroll,
        Some(ScrollRequest {
            delta_cols: 0,
            delta_rows: -3,
            granularity: ScrollGranularity::Line,
        })
    );
    assert!(outcome.dirty.is_clean(), "{outcome:?}");
    // A huge turn stops at the end.
    let outcome = document.dispatch(wheel(point, 10_000)).unwrap();
    assert_eq!(outcome.unconsumed_scroll, None);
    let snapshot = document.layout(VIEWPORT);
    let content = container(&snapshot, content_node);
    assert_eq!(content.offset, content.max_offset());
    assert!(shows(run(&snapshot, "Deep link")));
    // Then further turns chain past every container to the host.
    let point = inside(content);
    let outcome = document.dispatch(wheel(point, 3)).unwrap();
    assert_eq!(
        outcome.unconsumed_scroll.map(|request| request.delta_rows),
        Some(3)
    );
    // A horizontal turn the content cannot take is reported on its own axis.
    let outcome = document
        .dispatch(InputEvent::Wheel {
            point,
            delta_cols: 2,
            delta_rows: -1,
            modifiers: Modifiers::default(),
        })
        .unwrap();
    assert_eq!(
        outcome.unconsumed_scroll,
        Some(ScrollRequest {
            delta_cols: 2,
            delta_rows: 0,
            granularity: ScrollGranularity::Line,
        })
    );
    let snapshot = document.layout(VIEWPORT);
    let content = container(&snapshot, content_node);
    assert_eq!(content.offset.row + 1, content.max_offset().row);
}

#[test]
fn keyboard_scrolling_moves_the_main_scroller() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let content_node = element(&document, "content");
    let sidebar_node = element(&document, "sidebar");
    let port = container(&snapshot, content_node).rect;
    // Line: the largest scroll container that can move (the content, not the sidebar).
    let outcome = document
        .dispatch(keyboard(1, ScrollGranularity::Line))
        .unwrap();
    assert_eq!(outcome.unconsumed_scroll, None);
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(container(&snapshot, content_node).offset.row, 1);
    assert_eq!(container(&snapshot, sidebar_node).offset.row, 0);
    // Page: the scrollport less two rows.
    document
        .dispatch(keyboard(1, ScrollGranularity::Page))
        .unwrap();
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(
        container(&snapshot, content_node).offset.row,
        1 + port.height - 2
    );
    // Document: to the end. Then the next largest container that can still move (the
    // sidebar) is the main scroller, and once nothing can, the host gets the rest.
    document
        .dispatch(keyboard(1, ScrollGranularity::Document))
        .unwrap();
    let snapshot = document.layout(VIEWPORT);
    let content = container(&snapshot, content_node);
    assert_eq!(content.offset, content.max_offset());
    assert_eq!(container(&snapshot, sidebar_node).offset.row, 0);
    document
        .dispatch(keyboard(1, ScrollGranularity::Document))
        .unwrap();
    let snapshot = document.layout(VIEWPORT);
    let sidebar = container(&snapshot, sidebar_node);
    assert_eq!(sidebar.offset, sidebar.max_offset());
    let outcome = document
        .dispatch(keyboard(1, ScrollGranularity::Document))
        .unwrap();
    assert_eq!(
        outcome.unconsumed_scroll,
        Some(ScrollRequest {
            delta_cols: 0,
            delta_rows: 1,
            granularity: ScrollGranularity::Document,
        })
    );
    // Back to the start (the content first, being the largest).
    document
        .dispatch(keyboard(-1, ScrollGranularity::Document))
        .unwrap();
    document
        .dispatch(keyboard(-1, ScrollGranularity::Document))
        .unwrap();
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(container(&snapshot, content_node).offset.row, 0);
    assert_eq!(container(&snapshot, sidebar_node).offset.row, 0);
    // With a point, the container there scrolls.
    let sidebar = container(&snapshot, sidebar_node).clone();
    document
        .dispatch(InputEvent::Scroll {
            point: Some(inside(&sidebar)),
            delta_cols: 0,
            delta_rows: 4,
            granularity: ScrollGranularity::Line,
        })
        .unwrap();
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(container(&snapshot, sidebar_node).offset.row, 4);
    assert_eq!(container(&snapshot, content_node).offset.row, 0);
}

#[test]
fn keyboard_scrolling_follows_focus() {
    let document = load(&docs_page(40, 20, ""));
    let _ = document.layout(VIEWPORT);
    let sidebar_node = element(&document, "sidebar");
    let link = document
        .with_page(|hosted| {
            let page = hosted.page.borrow();
            page.query_selector_all("#sidebar a").unwrap()[0]
        })
        .unwrap();
    document
        .dispatch(InputEvent::Focus { node: Some(link) })
        .unwrap();
    document
        .dispatch(keyboard(2, ScrollGranularity::Line))
        .unwrap();
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(container(&snapshot, sidebar_node).offset.row, 2);
}

#[test]
fn clicks_after_scrolling_hit_what_is_shown() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let content_node = element(&document, "content");
    let point = run(&snapshot, "Paragraph 0a").origin;
    document.dispatch(wheel(point, 10_000)).unwrap();
    // The host lays out again (the outcome was dirty) and clicks what it shows.
    let snapshot = document.layout(VIEWPORT);
    let deep = run(&snapshot, "Deep link");
    assert!(shows(deep), "{deep:?}");
    let outcome = document
        .dispatch(InputEvent::Click { point: deep.origin })
        .unwrap();
    assert!(
        outcome.activations.iter().any(
            |activation| matches!(activation, Activation::Link { href, .. } if href.ends_with("/docs/deep"))
        ),
        "{outcome:?}"
    );
    // The hit test agrees with the painted snapshot.
    let hit = document.hit_test(deep.origin).unwrap();
    assert_eq!(hit.node, Some(element(&document, "deep")));
    // Scroll back up: the link is gone from the scrollport and its cell now holds other
    // content.
    document
        .dispatch(keyboard(-1, ScrollGranularity::Document))
        .unwrap();
    let outcome = document
        .dispatch(InputEvent::Click { point: deep.origin })
        .unwrap();
    assert!(
        !outcome
            .activations
            .iter()
            .any(|activation| matches!(activation, Activation::Link { href, .. } if href.ends_with("/docs/deep"))),
        "{outcome:?}"
    );
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(container(&snapshot, content_node).offset.row, 0);
}

#[test]
fn clicks_between_dispatches_follow_scrolling_without_a_layout() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let point = run(&snapshot, "Paragraph 0a").origin;
    let below = run(&snapshot, "Paragraph 1a").origin;
    // No layout in between: hit tests follow the scrolled containers anyway.
    let rows = i32::try_from(below.row - point.row).unwrap();
    document.dispatch(wheel(point, rows)).unwrap();
    let hit = document.hit_test(point).unwrap();
    let text = document
        .with_page(move |hosted| hit.node.map(|node| hosted.page.borrow().text_content(node)))
        .unwrap();
    assert_eq!(text.as_deref(), Some("Paragraph 1a"));
}

#[test]
fn fragments_scroll_their_containers() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let content_node = element(&document, "content");
    let port = container(&snapshot, content_node).rect;
    let rect = document
        .scroll_to_anchor("#section-15")
        .unwrap()
        .expect("anchor");
    // At the top of the scrollport, inside the viewport.
    assert_eq!(rect.row, port.row, "{rect:?} {port:?}");
    assert!(rect.bottom() <= u32::from(VIEWPORT.rows));
    let snapshot = document.layout(VIEWPORT);
    assert!(container(&snapshot, content_node).offset.row > 0);
    let heading = run(&snapshot, "Section 15");
    assert_eq!(heading.origin.row, port.row);
    assert!(shows(heading));
    // A fragment link scrolls its target to the top as well.
    document
        .dispatch(keyboard(-1, ScrollGranularity::Document))
        .unwrap();
    let snapshot = document.layout(VIEWPORT);
    let jump = run(&snapshot, "Jump to 12").origin;
    let outcome = document
        .dispatch(InputEvent::Click { point: jump })
        .unwrap();
    let reveal = outcome.reveal.expect("reveal");
    assert_eq!(reveal.row, port.row);
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(run(&snapshot, "Section 12").origin.row, port.row);
}

#[test]
fn focus_scrolls_into_view() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let content_node = element(&document, "content");
    let button = element(&document, "deep-button");
    let outcome = document
        .dispatch(InputEvent::Focus { node: Some(button) })
        .unwrap();
    assert_eq!(outcome.focus, Some(button));
    let reveal = outcome.reveal.expect("reveal");
    let port = container(&snapshot, content_node).rect;
    // Nearest: the button's bottom meets the scrollport's.
    assert_eq!(reveal.bottom(), port.bottom(), "{reveal:?} {port:?}");
    let snapshot = document.layout(VIEWPORT);
    assert!(container(&snapshot, content_node).offset.row > 0);
    assert!(shows(run(&snapshot, "Deep button")));
}

#[test]
fn scroll_chains_follow_containing_blocks() {
    // The absolutely positioned popup's containing block is the root, not the scroller it
    // sits in: wheel turns over it do not scroll that scroller.
    let page = r#"<div id="scroller" style="height:64px;overflow:auto"><p>one</p><p>two</p><p>three</p><p>four</p><p>five</p><div id="popup" style="position:absolute;top:200px;left:0;width:200px;height:32px;background:red">popup</div></div>"#;
    let document = load(page);
    let snapshot = document.layout(VIEWPORT);
    let scroller = element(&document, "scroller");
    let popup = run(&snapshot, "popup");
    assert!(shows(popup), "{popup:?}");
    let outcome = document.dispatch(wheel(popup.origin, 1)).unwrap();
    assert_eq!(
        outcome.unconsumed_scroll.map(|request| request.delta_rows),
        Some(1)
    );
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(container(&snapshot, scroller).offset.row, 0);
    // Over the scroller's own text it scrolls.
    let one = run(&snapshot, "one").origin;
    let outcome = document.dispatch(wheel(one, 1)).unwrap();
    assert_eq!(outcome.unconsumed_scroll, None);
}

#[test]
fn hidden_overflow_scrolls_only_from_scripts() {
    let page = r#"<div id="clip" style="height:80px;overflow:hidden"><p>one</p><p>two</p><p>three</p><p>four</p><p>five</p><p>six</p></div><p>after</p>"#;
    let document = load(page);
    let snapshot = document.layout(VIEWPORT);
    let clip = element(&document, "clip");
    let state = container(&snapshot, clip).clone();
    assert!(!state.scrolls_y && state.overflows(), "{state:?}");
    let outcome = document.dispatch(wheel(inside(&state), 2)).unwrap();
    assert_eq!(
        outcome.unconsumed_scroll.map(|request| request.delta_rows),
        Some(2)
    );
    // The page itself may scroll it.
    let moved = document
        .with_page(move |hosted| hosted.page.borrow_mut().set_scroll_offset(clip, 0.0, 32.0))
        .unwrap();
    assert!(moved);
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(container(&snapshot, clip).offset.row, 2);
}

#[test]
fn long_documents_scroll_on_the_host() {
    let mut page = String::from("<h1>Long</h1>");
    for index in 0..100 {
        page.push_str(&format!("<p>Paragraph {index}</p>"));
    }
    let document = load(&page);
    let snapshot = document.layout(VIEWPORT);
    assert!(snapshot.rows > 150, "{}", snapshot.rows);
    assert!(snapshot.scroll_containers.is_empty());
    let point = run(&snapshot, "Paragraph 3").origin;
    let outcome = document.dispatch(wheel(point, 3)).unwrap();
    assert_eq!(
        outcome.unconsumed_scroll,
        Some(ScrollRequest {
            delta_cols: 0,
            delta_rows: 3,
            granularity: ScrollGranularity::Line,
        })
    );
    assert!(outcome.dirty.is_clean());
    let outcome = document
        .dispatch(keyboard(1, ScrollGranularity::Page))
        .unwrap();
    assert_eq!(
        outcome.unconsumed_scroll.map(|request| request.granularity),
        Some(ScrollGranularity::Page)
    );
    // A wheel turn outside any content still reaches the host.
    let outcome = document
        .dispatch(wheel(CellPoint::new(79, 1000), 1))
        .unwrap();
    assert!(outcome.unconsumed_scroll.is_some());
    // The snapshot is what it was: nothing scrolled.
    let again = document.layout(VIEWPORT);
    assert_eq!(again.rows, snapshot.rows);
    assert_eq!(again.runs, snapshot.runs);
}

#[test]
fn a_long_document_with_a_small_scroller_still_scrolls_on_the_host() {
    let mut page = String::from(
        r#"<div id="box" style="height:64px;overflow:auto"><p>a</p><p>b</p><p>c</p><p>d</p><p>e</p><p>f</p></div>"#,
    );
    for index in 0..60 {
        page.push_str(&format!("<p>Paragraph {index}</p>"));
    }
    let document = load(&page);
    let snapshot = document.layout(VIEWPORT);
    assert!(snapshot.rows > u32::from(VIEWPORT.rows));
    // No point, no focus: the document overflows, so it is the main scroller (the host's).
    let outcome = document
        .dispatch(keyboard(1, ScrollGranularity::Line))
        .unwrap();
    assert_eq!(
        outcome.unconsumed_scroll.map(|request| request.delta_rows),
        Some(1)
    );
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(
        container(&snapshot, element(&document, "box")).offset.row,
        0
    );
}

#[test]
fn root_overflow_hidden_clips_the_document_to_the_viewport() {
    let mut page = String::from(r#"<html style="overflow:hidden"><body>"#);
    for index in 0..60 {
        page.push_str(&format!("<p>Paragraph {index}</p>"));
    }
    page.push_str("</body></html>");
    let document = load(&page);
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(snapshot.rows, u32::from(VIEWPORT.rows));
    assert!(snapshot.scroll_containers.is_empty());
}

#[test]
fn content_shrinking_clamps_offsets() {
    let document = load(&docs_page(10, 20, ""));
    let _ = document.layout(VIEWPORT);
    let content_node = element(&document, "content");
    document
        .dispatch(keyboard(1, ScrollGranularity::Document))
        .unwrap();
    let snapshot_scrolled = document.layout(VIEWPORT);
    assert!(container(&snapshot_scrolled, content_node).offset.row > 0);
    // Remove most sections: the offset clamps to the new range (here, none).
    document
        .with_page(move |hosted| {
            let mut page = hosted.page.borrow_mut();
            let body = page.element_by_id("docs-body").unwrap();
            page.set_inner_html(body, "<p>Short</p>").unwrap();
        })
        .unwrap();
    let snapshot = document.layout(VIEWPORT);
    let content = container(&snapshot, content_node);
    assert_eq!(content.offset, CellPoint::new(0, 0), "{content:?}");
    assert!(shows(run(&snapshot, "Short")));
}

#[test]
fn scrolling_repaints_without_laying_out() {
    let document = load(&docs_page(40, 20, ""));
    let before = document.layout(VIEWPORT);
    let point = run(&before, "Paragraph 0a").origin;
    document.dispatch(wheel(point, 5)).unwrap();
    let after = document.layout(VIEWPORT);
    // Only the bands the content column covers changed.
    let changed = after.changed_bands(&before);
    assert!(!changed.is_empty());
    let port: CellRect = container(&after, element(&document, "content")).rect;
    for rows in changed {
        assert!(
            rows.start < port.bottom() && port.row < rows.end,
            "{rows:?}"
        );
    }
}

#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
mod scripts {
    use super::{VIEWPORT, container, docs_page, element, inside, run, wheel};
    use bmux_html::HtmlEngine;
    use bmux_html::models::PagePolicy;

    const SCRIPT: &str = r#"<script>
      window.log = [];
      window.content = document.getElementById("content");
      content.addEventListener("scroll", (e) => log.push(e.type + ":" + content.scrollTop + ":" + e.bubbles));
      window.top3 = () => document.getElementById("section-3").getBoundingClientRect().top;
    </script>"#;

    fn load() -> bmux_html::Document {
        HtmlEngine::native()
            .load(&docs_page(40, 20, SCRIPT), None, PagePolicy::default())
            .expect("load")
    }

    #[test]
    fn scripts_see_user_scrolling() {
        let document = load();
        let snapshot = document.layout(VIEWPORT);
        assert_eq!(document.scripts_running(), Ok(true));
        let content = container(&snapshot, element(&document, "content")).clone();
        let before: f64 = document.evaluate("top3()").unwrap().parse().unwrap();
        document.dispatch(wheel(inside(&content), 3)).unwrap();
        // One cell is 16px tall: three rows are 48px. `scroll` does not bubble at elements.
        assert_eq!(document.evaluate("log.join()").unwrap(), "scroll:48:false");
        let after: f64 = document.evaluate("top3()").unwrap().parse().unwrap();
        assert!((before - after - 48.0).abs() < 0.01, "{before} {after}");
        let sizes = document
            .evaluate("[content.scrollHeight > content.clientHeight, content.clientHeight > 0, content.scrollLeft].join()")
            .unwrap();
        assert_eq!(sizes, "true,true,0");
        // A wheel listener that cancels keeps everything where it is.
        document
            .evaluate("content.addEventListener('wheel', (e) => e.preventDefault())")
            .unwrap();
        let outcome = document.dispatch(wheel(inside(&content), 3)).unwrap();
        assert_eq!(outcome.unconsumed_scroll, None);
        assert_eq!(document.evaluate("content.scrollTop").unwrap(), "48");
    }

    #[test]
    fn scripts_scroll_containers() {
        let document = load();
        let _ = document.layout(VIEWPORT);
        let content_node = element(&document, "content");
        assert_eq!(
            document
                .evaluate("content.scrollTop = 160; content.scrollTop")
                .unwrap(),
            "160"
        );
        assert_eq!(document.evaluate("log.join()").unwrap(), "scroll:160:false");
        let snapshot = document.layout(VIEWPORT);
        assert_eq!(container(&snapshot, content_node).offset.row, 10);
        // Negative and huge offsets clamp; scrollTo / scrollBy take both forms.
        assert_eq!(
            document
                .evaluate("content.scrollTop = -5; content.scrollTop")
                .unwrap(),
            "0"
        );
        assert_eq!(
            document
                .evaluate(
                    "content.scrollTo({ top: 64 }); content.scrollBy(0, 32); content.scrollTop"
                )
                .unwrap(),
            "96"
        );
        let max = document
            .evaluate("content.scrollTo(0, 1e9); content.scrollTop")
            .unwrap();
        let snapshot = document.layout(VIEWPORT);
        let state = container(&snapshot, content_node);
        assert_eq!(state.offset, state.max_offset(), "{max}");
        // Elements that are not scroll containers ignore it.
        assert_eq!(
            document
                .evaluate("const p = document.querySelector('p'); p.scrollTop = 50; p.scrollTop")
                .unwrap(),
            "0"
        );
    }

    #[test]
    fn scroll_listeners_that_keep_scrolling_end() {
        let document = load();
        let _ = document.layout(VIEWPORT);
        document
            .evaluate(
                "window.count = 0; content.addEventListener('scroll', () => { count++; \
                 content.scrollTop = content.scrollTop === 16 ? 32 : 16; \
                 document.getElementById('section-4').scrollIntoView(); })",
            )
            .unwrap();
        document.evaluate("content.scrollTop = 16").unwrap();
        let count: u32 = document.evaluate("count").unwrap().parse().unwrap();
        assert!((1..=8).contains(&count), "{count}");
    }

    #[test]
    fn shadow_trees_scroll_their_containers() {
        let page = r#"<x-panel id="panel" style="display:block"></x-panel><script>
          const root = document.getElementById("panel").attachShadow({ mode: "open" });
          let items = "";
          for (let i = 0; i < 30; i++) items += "<p>item " + i + "</p>";
          root.innerHTML = '<div id="inner" style="height:96px;overflow-y:auto">' + items + "</div>";
          window.inner = root.getElementById("inner");
        </script>"#;
        let document = HtmlEngine::native()
            .load(page, None, PagePolicy::default())
            .expect("load");
        let snapshot = document.layout(VIEWPORT);
        let item = run(&snapshot, "item 0").origin;
        let outcome = document.dispatch(wheel(item, 2)).unwrap();
        assert_eq!(outcome.unconsumed_scroll, None);
        assert_eq!(document.evaluate("inner.scrollTop").unwrap(), "32");
    }

    #[test]
    fn scripts_scroll_elements_into_view() {
        let document = load();
        let snapshot = document.layout(VIEWPORT);
        let content_node = element(&document, "content");
        let port = container(&snapshot, content_node).rect;
        document
            .evaluate("document.getElementById('section-10').scrollIntoView()")
            .unwrap();
        let reveal = document.take_reveal().unwrap().expect("reveal");
        assert_eq!(reveal.row, port.row);
        let snapshot = document.layout(VIEWPORT);
        assert_eq!(run(&snapshot, "Section 10").origin.row, port.row);
        // `block: "end"` puts it at the bottom.
        document
            .evaluate("document.getElementById('section-15').scrollIntoView({ block: 'end' })")
            .unwrap();
        let snapshot = document.layout(VIEWPORT);
        let heading = run(&snapshot, "Section 15");
        assert_eq!(heading.origin.row + 1, port.bottom());
        // Fragment navigation from scripts scrolls the target to the top.
        document.evaluate("location.hash = '#section-7'").unwrap();
        let snapshot = document.layout(VIEWPORT);
        assert_eq!(run(&snapshot, "Section 7").origin.row, port.row);
        // As does following a fragment link (the page handles it).
        document.evaluate("content.scrollTop = 0").unwrap();
        let snapshot = document.layout(VIEWPORT);
        let jump = run(&snapshot, "Jump to 12").origin;
        let outcome = document
            .dispatch(bmux_html::models::InputEvent::Click { point: jump })
            .unwrap();
        assert!(outcome.reveal.is_some(), "{outcome:?}");
        let snapshot = document.layout(VIEWPORT);
        assert_eq!(run(&snapshot, "Section 12").origin.row, port.row);
    }
}

#[test]
fn find_all_reveals_text_scroll_containers_hide() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let content = element(&document, "content");
    // The layout snapshot holds only what shows; the whole document holds the rest.
    assert!(bmux_html::snapshot::find(&snapshot, "Deep link").is_empty());
    let found = document.find_all("deep link").unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    let deep = &found[0];
    assert!(!deep.shown());
    assert_eq!(deep.scrolls.len(), 1, "{deep:?}");
    assert_eq!(deep.scrolls[0].node, content);
    let rect = document.reveal_match(deep).unwrap().expect("bounds");
    let snapshot = document.layout(VIEWPORT);
    assert_eq!(container(&snapshot, content).offset, deep.scrolls[0].offset);
    let shown = run(&snapshot, "Deep link");
    assert!(shows(shown), "{shown:?}");
    assert_eq!(shown.origin.row, rect.row);
    // Text scrolled above the scrollport (and the canvas) is found and scrolled back.
    let back = document.find_all("Paragraph 0a").unwrap();
    assert_eq!(back.len(), 1);
    assert!(!back[0].shown());
    document.reveal_match(&back[0]).unwrap();
    let snapshot = document.layout(VIEWPORT);
    assert!(shows(run(&snapshot, "Paragraph 0a")));
    // What shows needs no scrolling.
    let header = document.find_all("bmux").unwrap();
    assert!(header.iter().any(bmux_html::DocumentMatch::shown));
}

#[test]
fn whole_document_snapshots_hold_hidden_list_markers() {
    let mut items = String::new();
    for index in 0..40 {
        items.push_str(&format!("<li>Item {index}</li>"));
    }
    let document = load(&format!(
        r#"<div id="pane" style="height:64px;overflow:auto"><ul>{items}</ul></div>"#
    ));
    let snapshot = document.layout(VIEWPORT);
    let markers = |snapshot: &LayoutSnapshot| {
        snapshot
            .runs
            .iter()
            .filter(|run| run.kind == bmux_html::models::TextRunKind::Marker)
            .count()
    };
    assert!(markers(&snapshot) < 40, "{}", markers(&snapshot));
    let full = document
        .snapshot(SnapshotRequest::whole(SnapshotOffsets::Origin))
        .unwrap()
        .expect("full snapshot");
    assert_eq!(markers(&full), 40);
    let current = document
        .snapshot(SnapshotRequest::whole(SnapshotOffsets::Current))
        .unwrap()
        .expect("full snapshot");
    assert_eq!(markers(&current), 40);
    // Asking for the markers alone gives the same runs and paints nothing else.
    let marker_runs = |snapshot: &LayoutSnapshot| -> Vec<_> {
        snapshot
            .runs
            .iter()
            .filter(|run| run.kind == bmux_html::models::TextRunKind::Marker)
            .cloned()
            .collect()
    };
    for offsets in [SnapshotOffsets::Origin, SnapshotOffsets::Current] {
        let whole = document
            .snapshot(SnapshotRequest::whole(offsets))
            .unwrap()
            .unwrap();
        let only = document
            .snapshot(SnapshotRequest::markers(offsets))
            .unwrap()
            .unwrap();
        assert_eq!(marker_runs(&only), marker_runs(&whole));
        assert_eq!(only.runs.len(), 40);
        assert!(only.boxes.is_empty() && only.links.is_empty());
    }
    // A band of rows holds what the whole document paints there, hidden or not.
    let whole = document
        .snapshot(SnapshotRequest::whole(SnapshotOffsets::Origin))
        .unwrap()
        .unwrap();
    let band = document
        .snapshot(SnapshotRequest::band(10..20, SnapshotOffsets::Origin))
        .unwrap()
        .unwrap();
    let on_rows = |snapshot: &LayoutSnapshot| -> Vec<_> {
        snapshot
            .runs
            .iter()
            .filter(|run| (10..20).contains(&run.origin.row))
            .map(|run| (run.origin, run.text.clone()))
            .collect()
    };
    assert!(!on_rows(&whole).is_empty());
    assert_eq!(on_rows(&band), on_rows(&whole));
    assert!(band.runs.len() < whole.runs.len());
}

#[test]
fn focus_traversal_and_anchors_reach_what_scrollports_hide() {
    let document = load(&docs_page(40, 20, ""));
    let snapshot = document.layout(VIEWPORT);
    let deep = element(&document, "deep");
    let button = element(&document, "deep-button");
    // The snapshot lists what shows; the deep link is scrolled away.
    assert!(snapshot.focusables.iter().all(|t| t.node != deep));
    assert!(snapshot.anchors.iter().all(|a| &*a.name != "section-19"));
    let jump = document
        .with_page(|hosted| {
            let page = hosted.page.borrow();
            page.query_selector_all("a[href='#section-12']").unwrap()[0]
        })
        .unwrap();
    // Tab order runs on into the hidden part of the content column.
    let step = document.focus_step(Some(jump), false).unwrap().unwrap();
    assert_eq!(step.focusable.node, deep);
    assert!(!step.target.scrolls.is_empty(), "{step:?}");
    let step = document.focus_step(Some(deep), false).unwrap().unwrap();
    assert_eq!(step.focusable.node, button);
    let first = document.focus_step(None, false).unwrap().unwrap();
    let wrapped = document.focus_step(Some(button), false).unwrap().unwrap();
    assert_eq!(wrapped.focusable.node, first.focusable.node);
    let back = document
        .focus_step(Some(first.focusable.node), true)
        .unwrap()
        .unwrap();
    assert_eq!(back.focusable.node, button);
    assert_eq!(
        document.focus_target(deep).unwrap().map(|t| t.role),
        Some(bmux_html::models::FocusRole::Link)
    );
    // Revealing the target scrolls it into view: the next snapshot lists it there.
    let rect = document.reveal_target(&step.target).unwrap();
    let snapshot = document.layout(VIEWPORT);
    let shown = snapshot
        .focusables
        .iter()
        .find(|t| t.node == button)
        .unwrap();
    assert_eq!(shown.rect, rect);
    // Fragment targets anywhere.
    let anchor = document.anchor("#section-3").unwrap().unwrap();
    assert!(!anchor.scrolls.is_empty(), "{anchor:?}");
    let rect = document.reveal_target(&anchor).unwrap();
    let snapshot = document.layout(VIEWPORT);
    let shown = snapshot
        .anchors
        .iter()
        .find(|a| &*a.name == "section-3")
        .unwrap();
    assert_eq!(shown.rect, rect);
    assert!(document.anchor("missing").unwrap().is_none());
    // Links in an area of the document as it is scrolled now: their cells clips show.
    let links = document
        .links_in(CellRect::new(0, 0, u32::from(VIEWPORT.cols), 1000))
        .unwrap();
    assert!(
        links
            .iter()
            .any(|link| link.href.ends_with("/docs/page-19")),
        "{links:?}"
    );
    assert!(
        !links
            .iter()
            .any(|link| link.href.ends_with("/docs/page-39")),
        "{links:?}"
    );
}
