//! Load, layout, relayout and scroll times of the native backend on real pages (saved
//! copies of <https://bmux.dev/docs> and its install page) and on synthetic large DOMs.
//!
//! ```sh
//! cargo test --release -p bmux_html --features native --test bench_pages -- --ignored --nocapture
//! ```
//!
//! For each page it reports the median of:
//!
//! * `load`: parse, style and the first layout (`HtmlEngine::load` and `Document::layout`),
//! * `swap`: replacing `documentElement`'s children (`innerHTML`, as a single-page app's
//!   navigation does) with the other page's and laying out again,
//! * `relayout`: a layout at a new viewport width,
//! * `scroll`: a wheel turn over the content column and the layout that shows it,
//! * `geometry`: the first script geometry query (`getBoundingClientRect`) after a layout,
//! * `insert`: appending a paragraph to the content column and laying out again.
//!
//! Without `--ignored` the same workloads run once each as smoke tests, with bounds generous
//! enough for debug builds that catch accidental quadratic or exponential paths.

#![cfg(feature = "native")]

use std::time::{Duration, Instant};

use bmux_html::models::{
    CellPoint, InputEvent, Modifiers, NodeId, PagePolicy, ScriptPolicy, Viewport,
};
use bmux_html::{Document, HtmlEngine, NodeKind};

const DOCS: &str = include_str!("fixtures/bmuxdev/docs.html");
const INSTALL: &str = include_str!("fixtures/bmuxdev/install.html");

const VIEWPORT: Viewport = Viewport::new(120, 40);

fn policy() -> PagePolicy {
    PagePolicy {
        script: ScriptPolicy::Off,
        ..PagePolicy::default()
    }
}

/// What `documentElement.innerHTML` holds for `page`.
fn inner_html(page: &str) -> String {
    let start = page
        .find("<html")
        .and_then(|at| page[at..].find('>').map(|end| at + end + 1))
        .unwrap_or(0);
    let end = page.rfind("</html>").unwrap_or(page.len());
    page[start..end].to_string()
}

/// The bmux.dev docs layout (a full-height flex column with a scrolling sidebar and
/// content column) with `sections` content sections.
fn synthetic_docs(sections: usize) -> String {
    let mut html = String::from(
        r#"<!DOCTYPE html><html style="height:100%"><head><title>Docs</title></head>
<body style="height:100%;overflow:auto;margin:0">
<div style="display:flex;flex-direction:column;overflow-y:auto;width:100%;height:100%">
<header style="display:flex;padding:12px;gap:8px"><a href="/">bmux</a><a href="/docs">Docs</a></header>
<main style="display:flex;min-height:0;flex-grow:1">
<aside style="overflow-y:auto;width:200px;min-width:200px">"#,
    );
    for index in 0..sections / 4 {
        html.push_str(&format!(
            "<a href=\"/docs/{index}\" style=\"display:block;padding:4px\">Page {index}</a>"
        ));
    }
    html.push_str(
        r#"</aside><div style="overflow-y:auto;min-height:0;flex-grow:1;padding:24px"><div id="docs-body">"#,
    );
    for index in 0..sections {
        html.push_str(&format!(
            "<h2 id=\"s{index}\">Section {index}</h2>\
             <div style=\"margin-bottom:16px\">Paragraph {index} with <a href=\"#s{index}\">a link</a>, \
             <code>inline code</code> and <strong>some strong text</strong> that wraps over \
             several lines at narrow widths because it keeps going for a while.</div>\
             <div style=\"display:grid;grid-template-columns:auto 1fr;gap:8px\">\
             <span>Key {index}</span><span>Value {index}</span></div>\
             <ul><li>One</li><li>Two <em>three</em></li></ul>"
        ));
    }
    html.push_str("</div></div></main></div></body></html>");
    html
}

/// `depth` levels of nested auto-sized flex rows and grids around short text: intrinsic
/// sizing without caching is exponential in the depth.
fn nested(depth: usize, breadth: usize) -> String {
    fn level(out: &mut String, depth: usize, breadth: usize) {
        if depth == 0 {
            out.push_str("<span>leaf text</span>");
            return;
        }
        let style = if depth.is_multiple_of(2) {
            "display:flex;flex-wrap:wrap;gap:2px"
        } else {
            "display:grid;grid-template-columns:repeat(2,auto);gap:2px"
        };
        out.push_str(&format!("<div style=\"{style}\">"));
        for _ in 0..breadth {
            out.push_str("<div style=\"display:inline-block;width:max-content\">");
            level(out, depth - 1, if depth > 3 { 1 } else { breadth });
            out.push_str("</div>");
        }
        out.push_str("</div>");
    }
    let mut body = String::new();
    level(&mut body, depth, breadth);
    format!("<!doctype html><html><body>{body}</body></html>")
}

/// `depth` nested containers cycling through a flex row, a flex column, an auto-sized grid
/// and a shrink-to-fit inline block, each with a sibling: every level asks its child for
/// intrinsic sizes and lays it out again at its final size.
fn deep(depth: usize) -> String {
    let mut body = String::new();
    for level in 0..depth {
        let style = match level % 4 {
            0 => "display:flex",
            1 => "display:flex;flex-direction:column;align-items:flex-start",
            2 => "display:grid;grid-template-columns:auto 1fr",
            _ => "display:inline-block",
        };
        body.push_str(&format!(
            "<div style=\"{style}\"><span>level {level}</span>"
        ));
    }
    body.push_str("<p>The innermost paragraph of text.</p>");
    for _ in 0..depth {
        body.push_str("</div>");
    }
    format!("<!doctype html><html><body>{body}</body></html>")
}

fn load(source: &str) -> Document {
    HtmlEngine::native()
        .load(source, None, policy())
        .expect("load")
}

fn document_element(document: &Document) -> NodeId {
    document
        .with_page(|hosted| {
            let page = hosted.page.borrow();
            let root = page.document();
            page.children(root)
                .into_iter()
                .find(|&child| page.kind(child) == Some(NodeKind::Element))
        })
        .unwrap()
        .expect("documentElement")
}

fn swap(document: &Document, root: NodeId, html: &str) {
    let html = html.to_string();
    document
        .with_page(move |hosted| hosted.page.borrow_mut().set_inner_html(root, &html))
        .unwrap()
        .expect("innerHTML");
}

/// A script geometry query (`getBoundingClientRect`) after a layout.
fn geometry(document: &Document, node: NodeId) {
    let rect = document
        .with_page(move |hosted| hosted.page.borrow().node_rect_px(node))
        .unwrap();
    assert!(rect.is_some());
}

fn wheel(document: &Document, rows: i32) {
    let _ = document
        .dispatch(InputEvent::Wheel {
            point: CellPoint::new(80, 20),
            delta_cols: 0,
            delta_rows: rows,
            modifiers: Modifiers::default(),
        })
        .unwrap();
}

#[derive(Default)]
struct Times {
    load: Vec<Duration>,
    swap: Vec<Duration>,
    relayout: Vec<Duration>,
    scroll: Vec<Duration>,
    geometry: Vec<Duration>,
    insert: Vec<Duration>,
}

fn median(times: &mut [Duration]) -> Duration {
    times.sort();
    times.get(times.len() / 2).copied().unwrap_or_default()
}

/// One run of every workload on `source`, swapping to `other` and back.
fn run(source: &str, other: &str, times: &mut Times) {
    let start = Instant::now();
    let document = load(source);
    let snapshot = document.layout(VIEWPORT);
    times.load.push(start.elapsed());
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    assert!(!snapshot.runs.is_empty());

    let root = document_element(&document);
    let start = Instant::now();
    geometry(&document, root);
    times.geometry.push(start.elapsed());

    for html in [inner_html(other), inner_html(source)] {
        let start = Instant::now();
        swap(&document, root, &html);
        let snapshot = document.layout(VIEWPORT);
        times.swap.push(start.elapsed());
        assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    }

    let start = Instant::now();
    let _ = document.layout(Viewport::new(90, 40));
    times.relayout.push(start.elapsed());
    let _ = document.layout(VIEWPORT);

    for rows in [3, 3, -3, 3] {
        let start = Instant::now();
        wheel(&document, rows);
        let _ = document.layout(VIEWPORT);
        times.scroll.push(start.elapsed());
    }

    if let Some(content) = by_id(&document, "docs-body") {
        for _ in 0..3 {
            let start = Instant::now();
            insert_paragraph(&document, content);
            let snapshot = document.layout(VIEWPORT);
            times.insert.push(start.elapsed());
            assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
        }
    }
}

fn by_id(document: &Document, id: &'static str) -> Option<NodeId> {
    document
        .with_page(move |hosted| hosted.page.borrow().element_by_id(id))
        .unwrap()
}

/// Appends a paragraph to `parent` (a small structural change).
fn insert_paragraph(document: &Document, parent: NodeId) {
    document
        .with_page(move |hosted| {
            let mut page = hosted.page.borrow_mut();
            let p = page.create_element("p");
            let text = page.create_text("An inserted paragraph of text.");
            page.insert_before(p, text, None).unwrap();
            page.insert_before(parent, p, None).unwrap();
        })
        .unwrap();
}

fn pages() -> Vec<(&'static str, String, String)> {
    vec![
        ("docs", DOCS.to_string(), INSTALL.to_string()),
        ("install", INSTALL.to_string(), DOCS.to_string()),
        ("synthetic-docs", synthetic_docs(1500), synthetic_docs(1400)),
        ("nested-flex-grid", nested(14, 2), nested(13, 2)),
        ("deep-160", deep(160), deep(159)),
    ]
}

#[test]
#[ignore = "benchmark"]
fn bench_pages() {
    // Warm up (font registration, user-agent sheet).
    run(DOCS, INSTALL, &mut Times::default());
    println!(
        "{:<18} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "page", "load", "swap", "relayout", "scroll", "geometry", "insert"
    );
    for (name, source, other) in pages() {
        if std::env::var("BENCH_PAGE").is_ok_and(|only| !name.contains(only.as_str())) {
            continue;
        }
        let mut times = Times::default();
        let runs = if name.starts_with("synthetic") { 5 } else { 15 };
        for _ in 0..runs {
            run(&source, &other, &mut times);
        }
        println!(
            "{name:<18} {:>10.2?} {:>10.2?} {:>10.2?} {:>10.2?} {:>10.2?} {:>10.2?}",
            median(&mut times.load),
            median(&mut times.swap),
            median(&mut times.relayout),
            median(&mut times.scroll),
            median(&mut times.geometry),
            median(&mut times.insert),
        );
    }
}

/// The engine work of one scroll step (a wheel turn over the content column and the layout
/// that shows it), alone and many times, on the docs page and on the synthetic docs page
/// with 1 500 sections (about 20 000 elements):
///
/// ```sh
/// cargo test --release -p bmux_html --features native --test bench_pages -- --ignored --nocapture bench_scroll
/// ```
#[test]
#[ignore = "benchmark"]
fn bench_scroll() {
    let steps: usize = std::env::var("BENCH_STEPS")
        .ok()
        .and_then(|steps| steps.parse().ok())
        .unwrap_or(400);
    for (name, source) in [
        ("docs", DOCS.to_string()),
        ("synthetic-docs", synthetic_docs(1500)),
    ] {
        if std::env::var("BENCH_PAGE").is_ok_and(|only| !name.contains(only.as_str())) {
            continue;
        }
        let document = load(&source);
        let _ = document.layout(VIEWPORT);
        let mut times = Vec::new();
        // Down and back up in steps of three rows, so every step moves the content.
        for step in 0..steps {
            let rows = if (step / 50) % 2 == 0 { 3 } else { -3 };
            let start = Instant::now();
            wheel(&document, rows);
            let snapshot = document.layout(VIEWPORT);
            times.push(start.elapsed());
            assert!(snapshot.error.is_none());
        }
        let total: Duration = times.iter().sum();
        println!(
            "{name:<18} scroll step median {:>10.2?} mean {:>10.2?}",
            median(&mut times),
            total / u32::try_from(times.len()).unwrap_or(1)
        );
    }
}

/// Relayouts at another viewport width: alternating between two widths (every layout
/// at a width laid out before), and at a new width each time, on the docs page, synthetic
/// docs pages (content in a scroll pane) of about 2 000 and 20 000 elements, and a page of
/// about 20 000 elements the root scrolls, laid out whole and with a root window (the host
/// shows its first 40 rows: the time is to the first, progressive, layout). Between
/// layouts the page finishes a progressive layout and ticks (as a host idles), outside the
/// times.
///
/// ```sh
/// cargo test --release -p bmux_html --features native --test bench_pages -- --ignored --nocapture bench_relayout
/// ```
#[test]
#[ignore = "benchmark"]
fn bench_relayout() {
    let steps: u16 = std::env::var("BENCH_STEPS")
        .ok()
        .and_then(|steps| steps.parse().ok())
        .unwrap_or(10);
    let pages = [
        ("docs", DOCS.to_string(), false),
        ("synthetic-2k", synthetic_docs(150), false),
        ("synthetic-20k", synthetic_docs(1500), false),
        // The shell's panes `flex: 1` (a definite flex basis) instead of `flex-grow: 1`.
        (
            "flex1-20k",
            synthetic_docs(1500).replace("flex-grow:1", "flex:1"),
            false,
        ),
        (
            "flex1-20k-window",
            synthetic_docs(1500).replace("flex-grow:1", "flex:1"),
            true,
        ),
        ("synthetic-20k-window", synthetic_docs(1500), true),
        ("root-20k", root_scrolled(1500), false),
        ("root-20k-window", root_scrolled(1500), true),
        // The same sections, each `content-visibility: auto`, laid out whole (no window:
        // the host shows everything) and with a window.
        ("cv-20k", content_visible(1500), false),
        ("cv-20k-window", content_visible(1500), true),
    ];
    for (name, source, window) in pages {
        if std::env::var("BENCH_PAGE").is_ok_and(|only| !name.contains(only.as_str())) {
            continue;
        }
        let document = load(&source);
        if let Some(threads) = std::env::var("BENCH_THREADS")
            .ok()
            .and_then(|threads| threads.parse().ok())
        {
            document.set_layout_threads(threads).unwrap();
        }
        if window {
            document.set_root_window(Some(0..40)).unwrap();
        }
        let _ = document.layout(VIEWPORT);
        let _ = document.layout(Viewport::new(100, 40));
        for (case, width) in [("alternating", None), ("new width", Some(60_u16))] {
            if std::env::var("BENCH_CASE").is_ok_and(|only| only != case) {
                continue;
            }
            let mut times = Vec::new();
            for step in 0..steps {
                let cols = match width {
                    None if step % 2 == 0 => 120,
                    None => 100,
                    Some(start) => start + step,
                };
                let start = Instant::now();
                let snapshot = document.layout(Viewport::new(cols, 40));
                times.push(start.elapsed());
                assert!(snapshot.error.is_none());
                // As a host idles: the rest of a progressive layout (and content coming into
                // view), then a tick.
                let mut pending = snapshot.pending;
                for _ in 0..4 {
                    if !pending {
                        break;
                    }
                    pending = document.layout(Viewport::new(cols, 40)).pending;
                }
                document
                    .tick(std::time::Duration::from_millis(u64::from(step)))
                    .unwrap();
            }
            println!("{name:<18} {case:<12} median {:>10.2?}", median(&mut times));
        }
    }
}

/// Whole-document queries after a layout at a new width and again with nothing changed:
/// find (one match, many matches), sequential focus (first, next, last), a fragment
/// anchor and the links in an area, on the large root-scrolled page with and without a
/// root window.
///
/// ```sh
/// cargo test --release -p bmux_html --features native --test bench_pages -- --ignored --nocapture bench_queries
/// ```
#[test]
#[ignore = "benchmark"]
fn bench_queries() {
    let steps: u16 = std::env::var("BENCH_STEPS")
        .ok()
        .and_then(|steps| steps.parse().ok())
        .unwrap_or(6);
    // Queries again with nothing changed, after each cold one.
    let repeat: usize = std::env::var("BENCH_REPEAT")
        .ok()
        .and_then(|repeat| repeat.parse().ok())
        .unwrap_or(1);
    let pages = [
        ("root-20k", root_scrolled(1500), false),
        ("root-20k-window", root_scrolled(1500), true),
    ];
    for (name, source, window) in pages {
        if std::env::var("BENCH_PAGE").is_ok_and(|only| name != only) {
            continue;
        }
        let document = load(&source);
        if window {
            document.set_root_window(Some(0..40)).unwrap();
        }
        let _ = document.layout(VIEWPORT);
        let mut times: Vec<(String, Vec<Duration>)> = Vec::new();
        let mut time = |label: String, query: &mut dyn FnMut()| {
            let start = Instant::now();
            query();
            let took = start.elapsed();
            match times.iter_mut().find(|(name, _)| *name == label) {
                Some((_, list)) => list.push(took),
                None => times.push((label, vec![took])),
            }
        };
        let queries: [(&str, &dyn Fn()); 6] = [
            ("find one", &|| {
                assert_eq!(document.find_all("Section 1490").unwrap().len(), 1);
            }),
            ("find many", &|| {
                assert!(document.find_all("link").unwrap().len() >= 1500);
            }),
            ("focus first", &|| {
                let first = document.focus_step(None, false).unwrap().expect("first");
                let next = document
                    .focus_step(Some(first.focusable.node), false)
                    .unwrap();
                assert!(next.is_some());
            }),
            ("focus last", &|| {
                assert!(document.focus_step(None, true).unwrap().is_some());
            }),
            ("anchor", &|| {
                assert!(document.anchor("#s1400").unwrap().is_some());
            }),
            ("links_in", &|| {
                let area = bmux_html::models::CellRect::new(0, 6000, 60, 40);
                assert!(!document.links_in(area).unwrap().is_empty());
            }),
        ];
        let mut cols = 60;
        for (query, run) in queries {
            if std::env::var("BENCH_CASE").is_ok_and(|only| only != query) {
                continue;
            }
            for _ in 0..steps {
                // A layout at a width not seen before, finished as a host idles.
                cols += 1;
                let viewport = Viewport::new(cols, 40);
                let mut pending = document.layout(viewport).pending;
                for _ in 0..4 {
                    if !pending {
                        break;
                    }
                    pending = document.layout(viewport).pending;
                }
                time(format!("{query} cold"), &mut || run());
                for _ in 0..repeat {
                    time(format!("{query} warm"), &mut || run());
                }
            }
        }
        for (label, list) in &mut times {
            println!("{name:<18} {label:<18} median {:>10.2?}", median(list));
        }
    }
}

/// [`root_scrolled`] with each section in a `content-visibility: auto` element.
fn content_visible(sections: usize) -> String {
    root_scrolled(sections)
        .replace(
            "<h2 ",
            "<section style=\"content-visibility:auto;contain-intrinsic-size:auto 12em\"><h2 ",
        )
        .replace("</ul>", "</ul></section>")
}

/// The synthetic docs page's sections in a page the root scrolls.
fn root_scrolled(sections: usize) -> String {
    let mut html = String::from("<!DOCTYPE html><html><head><title>Long</title></head><body>");
    for index in 0..sections {
        html.push_str(&format!(
            "<h2 id=\"s{index}\">Section {index}</h2>\
             <div style=\"margin-bottom:16px\">Paragraph {index} with <a href=\"#s{index}\">a link</a>, \
             <code>inline code</code> and <strong>some strong text</strong> that wraps over \
             several lines at narrow widths because it keeps going for a while.</div>\
             <div style=\"display:grid;grid-template-columns:auto 1fr;gap:8px\">\
             <span>Key {index}</span><span>Value {index}</span></div>\
             <ul><li>One</li><li>Two <em>three</em></li></ul>"
        ));
    }
    html.push_str("</body></html>");
    html
}

/// A small DOM change and the layout that shows it, alone and many times: a paragraph
/// appended to the content column of the docs page and of synthetic docs pages of about
/// 2 000, 20 000, 100 000 and 500 000 elements (`BENCH_PAGE` picks pages by name).
///
/// ```sh
/// cargo test --release -p bmux_html --features native --test bench_pages -- --ignored --nocapture bench_insert
/// ```
#[test]
#[ignore = "benchmark"]
fn bench_insert() {
    for (name, sections) in [
        ("docs", 0),
        ("synthetic-2k", 150),
        ("synthetic-20k", 1500),
        ("synthetic-100k", 7500),
        ("synthetic-500k", 37500),
    ] {
        if std::env::var("BENCH_PAGE").is_ok_and(|only| !name.contains(only.as_str())) {
            continue;
        }
        let source = if sections == 0 {
            DOCS.to_string()
        } else {
            synthetic_docs(sections)
        };
        let document = load(&source);
        let _ = document.layout(VIEWPORT);
        let Some(content) = by_id(&document, "docs-body") else {
            continue;
        };
        let inserts = std::env::var("BENCH_INSERTS")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(40);
        // Into the content column itself (a parent with every section's blocks as its
        // children), and into one section's list in the middle of the page.
        let nested = document
            .with_page(move |hosted| {
                let page = hosted.page.borrow();
                let children = page.children(content);
                let middle = children.len() / 8 * 4;
                children
                    .get(middle + 3)
                    .copied()
                    .filter(|&list| page.tag_name(list).as_deref() == Some("ul"))
            })
            .unwrap();
        for (target, parent) in [("insert", Some(content)), ("nested insert", nested)] {
            let Some(parent) = parent else {
                continue;
            };
            if std::env::var("BENCH_CASE").is_ok_and(|only| only != target) {
                continue;
            }
            let mut times = Vec::new();
            for _ in 0..inserts {
                let start = Instant::now();
                insert_paragraph(&document, parent);
                let snapshot = document.layout(VIEWPORT);
                times.push(start.elapsed());
                assert!(snapshot.error.is_none());
            }
            println!(
                "{name:<18} {target:<13} median {:>10.2?}",
                median(&mut times)
            );
        }
    }
}

/// Every workload once, in any build: bounds far above release times that still catch
/// accidental quadratic or exponential paths in debug builds.
#[test]
fn real_pages_lay_out_quickly() {
    let limit = if cfg!(debug_assertions) {
        Duration::from_secs(4)
    } else {
        Duration::from_millis(400)
    };
    for (name, source, other) in pages() {
        if name.starts_with("synthetic") {
            continue;
        }
        let mut times = Times::default();
        run(&source, &other, &mut times);
        let total: Duration = times
            .load
            .iter()
            .chain(&times.swap)
            .chain(&times.relayout)
            .chain(&times.scroll)
            .sum();
        assert!(total < limit, "{name} took {total:?}");
    }
}

/// The docs page with its own scripts (`HyperChad`'s runtime and the live page module).
#[cfg(feature = "quickjs")]
mod scripted {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use bmux_html::models::{PagePolicy, Viewport};
    use bmux_html::{AssetRequest, Document, HtmlEngine};

    use super::{
        DOCS, INSTALL, Times, VIEWPORT, document_element, inner_html, median, swap, wheel,
    };

    fn assets(request: &AssetRequest) -> Option<Vec<u8>> {
        let file: &[u8] = if request.url.contains("hyperchad") {
            include_bytes!("fixtures/bmuxdev/hyperchad.min.js")
        } else if request.url.ends_with("live-page.js") {
            include_bytes!("fixtures/bmuxdev/live-page.js")
        } else if request.url.ends_with("live-viewer.js") {
            include_bytes!("fixtures/bmuxdev/live-viewer.js")
        } else {
            return None;
        };
        Some(file.to_vec())
    }

    fn load(source: &str) -> Document {
        HtmlEngine::native()
            .with_resolver(Arc::new(assets))
            .load(source, Some("https://bmux.dev/docs"), PagePolicy::default())
            .expect("load")
    }

    fn settle(document: &Document, clock: &mut u64) {
        for _ in 0..50 {
            *clock += 16;
            let _ = document.tick(Duration::from_millis(*clock));
            match document.next_wake() {
                Ok(Some(wake)) if wake <= Duration::from_millis(*clock + 16) => {}
                _ => break,
            }
        }
    }

    pub fn run(times: &mut Times) {
        let mut clock = 0;
        let start = Instant::now();
        let document = load(DOCS);
        let snapshot = document.layout(VIEWPORT);
        settle(&document, &mut clock);
        let _ = document.layout(VIEWPORT);
        times.load.push(start.elapsed());
        assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
        let root = document_element(&document);
        for html in [inner_html(INSTALL), inner_html(DOCS)] {
            let start = Instant::now();
            swap(&document, root, &html);
            let _ = document.layout(VIEWPORT);
            settle(&document, &mut clock);
            let _ = document.layout(VIEWPORT);
            times.swap.push(start.elapsed());
        }
        let start = Instant::now();
        let _ = document.layout(Viewport::new(90, 40));
        times.relayout.push(start.elapsed());
        let _ = document.layout(VIEWPORT);
        for rows in [3, 3, -3, 3] {
            let start = Instant::now();
            wheel(&document, rows);
            let _ = document.layout(VIEWPORT);
            times.scroll.push(start.elapsed());
        }
    }

    #[test]
    #[ignore = "benchmark"]
    fn bench_scripted_docs() {
        run(&mut Times::default());
        let mut times = Times::default();
        for _ in 0..9 {
            run(&mut times);
        }
        println!(
            "{:<18} {:>10.2?} {:>10.2?} {:>10.2?} {:>10.2?}",
            "docs+scripts",
            median(&mut times.load),
            median(&mut times.swap),
            median(&mut times.relayout),
            median(&mut times.scroll),
        );
    }
}
