//! The facade contract, run against every enabled backend.
//!
//! A backend passes when documents load, lay out on the cell grid with BMUX
//! widths, expose links, focus targets and anchors from the same geometry,
//! answer hit tests and searches from that geometry, apply DOM mutations,
//! honor the page's network policy, and report engine panics as error
//! snapshots.

#![cfg(any(feature = "simulator", feature = "blitz", feature = "native"))]

use std::sync::{Arc, Mutex};

use bmux_html::models::{
    Activation, CellPoint, Dirty, ErrorKind, InputEvent, IslandSource, LayoutSnapshot,
    NetworkPolicy, PagePolicy, TextRunKind, Viewport,
};
use bmux_html::{AssetRequest, HtmlEngine, NodeKind};

/// The visible text of a snapshot, one string per row (text only).
fn text_rows(snapshot: &LayoutSnapshot) -> Vec<String> {
    let rows = snapshot.rows as usize;
    let cols = snapshot.cols as usize;
    let mut grid = vec![vec![String::from(" "); cols]; rows];
    for run in &snapshot.runs {
        for cluster in &run.clusters {
            let col = (run.origin.col + cluster.offset) as usize;
            let row = run.origin.row as usize;
            if cluster.width == 0 || row >= rows || col >= cols {
                continue;
            }
            grid[row][col] = run.cluster_text(cluster).to_string();
            for extra in 1..usize::from(cluster.width) {
                if col + extra < cols {
                    grid[row][col + extra] = String::new();
                }
            }
        }
    }
    grid.into_iter()
        .map(|row| row.concat().trim_end().to_string())
        .collect()
}

fn joined(snapshot: &LayoutSnapshot) -> String {
    text_rows(snapshot).join("\n")
}

const PAGE: &str = r#"<!doctype html><html><head><title>Guide  page</title></head><body>
<h1 id="top">Overview</h1>
<p>Read the <a href="docs/intro.html">introduction</a> first, then the <a href="https://example.com/x">reference</a>.</p>
<ul><li>alpha</li><li>beta</li></ul>
<p id="wide">中文字符 emoji 👍🏽 café e&#x301; done</p>
<details><summary>More</summary><p>hidden body</p></details>
</body></html>"#;

macro_rules! conformance {
    ($name:ident, $engine:expr) => {
        mod $name {
            use super::*;

            fn engine() -> HtmlEngine {
                $engine
            }

            fn load(source: &str) -> bmux_html::Document {
                engine()
                    .load(source, Some("https://pages.local/guide/"), PagePolicy::default())
                    .expect("load")
            }

            #[test]
            fn text_lays_out_within_the_viewport_with_cell_widths() {
                let document = load(PAGE);
                for cols in [80u16, 40, 12] {
                    let snapshot = document.layout(Viewport::new(cols, 24));
                    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
                    let text = joined(&snapshot);
                    assert!(text.contains("Overview"), "{cols}: {text}");
                    for run in &snapshot.runs {
                        for cluster in &run.clusters {
                            let expected = bmux_cell_geometry::display_width(run.cluster_text(cluster));
                            assert_eq!(usize::from(cluster.width), expected, "{:?}", run.cluster_text(cluster));
                        }
                        if run.kind == TextRunKind::Content {
                            assert!(
                                run.origin.col + run.width() <= u32::from(cols),
                                "{cols}: run {:?} at {:?} overflows",
                                run.text,
                                run.origin
                            );
                        }
                    }
                }
            }

            #[test]
            fn narrowing_the_viewport_wraps_onto_more_rows() {
                let document = load(PAGE);
                let wide = document.layout(Viewport::new(80, 24));
                let narrow = document.layout(Viewport::new(20, 24));
                assert!(narrow.rows > wide.rows, "{} vs {}", narrow.rows, wide.rows);
                assert_eq!(wide.title.as_deref(), Some("Guide page"));
            }

            #[test]
            fn wide_graphemes_and_combining_marks_keep_their_cells() {
                let document = load(PAGE);
                let snapshot = document.layout(Viewport::new(80, 24));
                let clusters: Vec<(String, u8)> = snapshot
                    .runs
                    .iter()
                    .flat_map(|run| {
                        run.clusters
                            .iter()
                            .map(|cluster| (run.cluster_text(cluster).to_string(), cluster.width))
                    })
                    .collect();
                assert!(clusters.contains(&("中".to_string(), 2)), "{clusters:?}");
                assert!(clusters.contains(&("👍🏽".to_string(), 2)), "{clusters:?}");
                assert!(clusters.contains(&("e\u{301}".to_string(), 1)), "{clusters:?}");
            }

            #[test]
            fn links_resolve_against_the_base_and_activate_on_click() {
                let document = load(PAGE);
                let snapshot = document.layout(Viewport::new(80, 24));
                let link = snapshot
                    .links
                    .iter()
                    .find(|link| link.href.ends_with("docs/intro.html"))
                    .expect("relative link");
                assert_eq!(link.href, "https://pages.local/guide/docs/intro.html");
                let rect = link.rects[0];
                let outcome = document
                    .dispatch(InputEvent::Click {
                        point: CellPoint::new(rect.col, rect.row),
                    })
                    .unwrap();
                assert_eq!(
                    outcome.activations,
                    vec![Activation::Link {
                        node: link.node,
                        href: link.href.clone(),
                    }]
                );
                assert_eq!(outcome.focus, Some(link.node));
                let hit = document.hit_test(CellPoint::new(rect.col, rect.row)).unwrap();
                assert!(hit.link.is_some());
                // Focus targets come in tab order and include both links.
                let links: Vec<_> = snapshot
                    .focusables
                    .iter()
                    .filter(|focusable| focusable.role == bmux_html::models::FocusRole::Link)
                    .collect();
                assert_eq!(links.len(), 2);
                assert!(links[0].rect.row <= links[1].rect.row);
            }

            #[test]
            fn anchors_find_and_disclosures_work_from_the_snapshot() {
                let document = load(PAGE);
                let snapshot = document.layout(Viewport::new(80, 24));
                let top = document.scroll_to_anchor("#top").unwrap().expect("anchor");
                let wide = document.scroll_to_anchor("wide").unwrap().expect("anchor");
                assert!(wide.row > top.row);

                let matches = document.find("INTRODUCTION").unwrap();
                assert_eq!(matches.len(), 1);
                assert_eq!(matches[0].rects.len(), 1);
                assert_eq!(matches[0].rects[0].width, "introduction".len() as u32);

                assert!(!joined(&snapshot).contains("hidden body"));
                // The summary shows its text behind a disclosure marker that
                // follows the open state.
                let marker = |snapshot: &LayoutSnapshot| {
                    let text = snapshot.runs.iter().find(|run| run.text.contains("More")).expect("summary text");
                    snapshot
                        .runs
                        .iter()
                        .find(|run| {
                            run.kind == TextRunKind::Marker
                                && run.origin.row == text.origin.row
                                && run.origin.col < text.origin.col
                        })
                        .map(|run| run.text.trim().to_string())
                };
                assert_eq!(marker(&snapshot).as_deref(), Some("▸"), "{:?}", snapshot.runs);
                let summary = snapshot
                    .focusables
                    .iter()
                    .find(|focusable| focusable.role == bmux_html::models::FocusRole::Summary)
                    .expect("summary is focusable");
                let outcome = document
                    .dispatch(InputEvent::Activate { node: summary.node })
                    .unwrap();
                assert!(matches!(outcome.activations.as_slice(), [Activation::Toggled { open: true, .. }]));
                assert!(outcome.dirty.layout);
                let opened = document.layout(Viewport::new(80, 24));
                assert!(joined(&opened).contains("hidden body"), "{}", joined(&opened));
                assert_eq!(marker(&opened).as_deref(), Some("▾"), "{:?}", opened.runs);
            }

            #[test]
            fn list_markers_are_generated_runs_beside_their_items() {
                let document = load(PAGE);
                let snapshot = document.layout(Viewport::new(80, 24));
                let markers: Vec<_> = snapshot
                    .runs
                    .iter()
                    .filter(|run| run.kind == TextRunKind::Marker && run.text.starts_with('•'))
                    .collect();
                assert_eq!(markers.len(), 2, "{:?}", snapshot.runs);
                let alpha = snapshot.runs.iter().find(|run| run.text.contains("alpha")).unwrap();
                assert_eq!(markers[0].origin.row, alpha.origin.row);
                assert!(markers[0].origin.col + markers[0].width() <= alpha.origin.col);
            }

            #[test]
            fn dom_mutations_appear_in_the_next_layout() {
                let document = load("<body><p id=\"a\">first</p></body>");
                let _ = document.layout(Viewport::new(40, 10));
                document
                    .with_page(|hosted| {
                        let mut page = hosted.page.borrow_mut();
                        let target = page.element_by_id("a").expect("by id");
                        assert_eq!(page.kind(target), Some(NodeKind::Element));
                        assert_eq!(page.tag_name(target).as_deref(), Some("p"));
                        let body = page.parent(target).expect("parent");
                        let added = page.create_element("p");
                        let text = page.create_text("second");
                        page.insert_before(added, text, None).unwrap();
                        page.insert_before(body, added, Some(target)).unwrap();
                        page.set_attribute(added, "data-x", "1").unwrap();
                        assert_eq!(page.attribute(added, "data-x").as_deref(), Some("1"));
                        assert_eq!(page.text_content(added), "second");
                        page.set_text_content(target, "changed").unwrap();
                        let found = page.query_selector_all("p").unwrap();
                        assert_eq!(found, vec![added, target]);
                    })
                    .unwrap();
                let snapshot = document.layout(Viewport::new(40, 10));
                let text = joined(&snapshot);
                let second = text.find("second").expect("inserted text");
                let changed = text.find("changed").expect("replaced text");
                assert!(second < changed, "{text}");
                assert!(!text.contains("first"));
            }

            #[test]
            fn removed_and_released_nodes_leave_the_document() {
                let document = load("<body><p id=\"a\">gone</p><p>kept</p></body>");
                let _ = document.layout(Viewport::new(40, 10));
                let removed = document
                    .with_page(|hosted| {
                        let mut page = hosted.page.borrow_mut();
                        let target = page.element_by_id("a").unwrap();
                        page.remove(target).unwrap();
                        assert_eq!(page.parent(target), None);
                        page.release(target);
                        page.kind(target)
                    })
                    .unwrap();
                assert_eq!(removed, None, "a released detached node is freed");
                let snapshot = document.layout(Viewport::new(40, 10));
                assert!(!joined(&snapshot).contains("gone"));
                assert!(joined(&snapshot).contains("kept"));
            }

            #[test]
            fn computed_styles_reflect_the_cascade() {
                let document = load("<body><p><b id=\"b\">x</b></p></body>");
                let bold = document
                    .with_page(|hosted| {
                        let node = hosted.page.borrow().element_by_id("b").unwrap();
                        hosted.page.borrow_mut().set_style_property(node, "background-color", "#ff0000").unwrap();
                        hosted.page.borrow_mut().computed_style(node)
                    })
                    .unwrap()
                    .expect("style");
                assert!(bold.text.bold);
                assert_eq!(bold.background, Some(bmux_html::models::Rgba::rgb(255, 0, 0)));
            }

            #[test]
            fn assets_follow_the_policy_and_the_resolver() {
                let seen: Arc<Mutex<Vec<AssetRequest>>> = Arc::default();
                let recorder = Arc::clone(&seen);
                let engine = engine().with_resolver(Arc::new(move |request: &AssetRequest| {
                    recorder.lock().unwrap().push(request.clone());
                    None
                }));
                let document = engine
                    .load(
                        "<body><img src=\"img/a.png\" alt=\"local\"><img src=\"https://cdn.example/b.png\" alt=\"remote\"></body>",
                        Some("https://pages.local/guide/"),
                        PagePolicy::default(),
                    )
                    .unwrap();
                let snapshot = document.layout(Viewport::new(40, 10));
                let requests = seen.lock().unwrap().clone();
                assert!(
                    requests.iter().any(|r| r.relative_path.as_deref() == Some("img/a.png") && !r.network),
                    "{requests:?}"
                );
                assert!(requests.iter().all(|r| !r.url.contains("cdn.example")), "{requests:?}");
                assert_eq!(snapshot.islands.len(), 2);
                for island in &snapshot.islands {
                    assert!(matches!(island.source, IslandSource::Unavailable { .. }));
                    assert!(island.alt.is_some());
                }

                let allowed = engine
                    .load(
                        "<body><img src=\"https://cdn.example/b.png\"></body>",
                        None,
                        PagePolicy {
                            network: NetworkPolicy::Allow {
                                hosts: ["cdn.example".to_string()].into(),
                            },
                            ..PagePolicy::default()
                        },
                    )
                    .unwrap();
                let _ = allowed.layout(Viewport::new(40, 10));
                assert!(seen.lock().unwrap().iter().any(|r| r.network && r.url.contains("cdn.example")));
            }

            #[test]
            fn engine_panics_become_error_snapshots() {
                let document = load("<p>x</p>");
                assert!(document.layout(Viewport::new(40, 10)).error.is_none());
                let result = document.with_page(|_| -> () { panic!("injected failure") });
                assert_eq!(result.unwrap_err().kind, ErrorKind::Crashed);
                let snapshot = document.layout(Viewport::new(40, 10));
                let error = snapshot.error.as_ref().expect("error snapshot");
                assert_eq!(error.kind, ErrorKind::Crashed);
                assert!(error.message.contains("injected failure"), "{}", error.message);
                assert!(snapshot.runs.is_empty());
                assert!(document.crashed());
            }

            #[test]
            fn ticking_reports_pending_work() {
                let document = load("<p>x</p>");
                let _ = document.layout(Viewport::new(40, 10));
                assert_eq!(document.tick(std::time::Duration::ZERO).unwrap(), Dirty::CLEAN);
                document
                    .with_page(|hosted| {
                        let p = hosted.page.borrow().query_selector_all("p").unwrap()[0];
                        hosted.page.borrow_mut().set_text_content(p, "y").unwrap();
                    })
                    .unwrap();
                assert!(document.tick(std::time::Duration::ZERO).unwrap().layout);
            }

            #[test]
            fn bands_cover_every_row_and_list_each_item_where_it_lies() {
                let mut source = String::from("<body>");
                for index in 0..120 {
                    source.push_str(&format!("<p>paragraph {index}</p>"));
                }
                let document = load(&source);
                let snapshot = document.layout(Viewport::new(40, 10));
                assert!(snapshot.bands.len() > 1);
                assert_eq!(snapshot.bands[0].rows.start, 0);
                assert_eq!(snapshot.bands.last().unwrap().rows.end, snapshot.rows);
                for pair in snapshot.bands.windows(2) {
                    assert_eq!(pair[0].rows.end, pair[1].rows.start);
                }
                for band in &snapshot.bands {
                    for &index in &band.runs {
                        let row = snapshot.runs[index as usize].origin.row;
                        assert!(band.rows.contains(&row));
                    }
                }
            }
        }
    };
}

#[cfg(feature = "simulator")]
conformance!(simulator, HtmlEngine::simulator());

#[cfg(feature = "blitz")]
conformance!(blitz, HtmlEngine::blitz());

#[cfg(feature = "native")]
conformance!(native, HtmlEngine::native());
