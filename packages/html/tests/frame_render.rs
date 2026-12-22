//! `<iframe>` documents shown in their frames: the page's snapshot holds the frame's content
//! (ids namespaced by frame), hit tests and frame queries reach into it, and a frame that
//! changes shows on the page's next layout.

#![cfg(all(feature = "bmux_js", feature = "native"))]

use std::sync::Arc;
use std::time::Duration;

use bmux_html::models::{CellPoint, PagePolicy, Viewport};
use bmux_html::{AssetRequest, HtmlEngine};

fn no_assets(_: &AssetRequest) -> Option<Vec<u8>> {
    None
}

fn load(source: &str) -> bmux_html::Document {
    let document = HtmlEngine::native()
        .with_resolver(Arc::new(no_assets))
        .load(source, Some("https://app.test/"), PagePolicy::default())
        .expect("load");
    let _ = document.layout(Viewport::new(40, 12));
    document
}

#[test]
fn a_srcdoc_frame_shows_in_its_iframe_and_follows_its_scripts() {
    let document = load(
        "<body style='margin:0'><p style='margin:0'>Top</p>\
         <iframe id=f style='display:block;width:30ch;height:3em;border:0' \
         srcdoc=\"<body style='margin:0'><p id=p style='margin:0'>Inside the frame</p>\
         <script>setTimeout(() => { document.getElementById('p').textContent = 'Changed \
         inside'; }, 5);</script></body>\"></iframe><p style='margin:0'>Bottom</p></body>",
    );
    let snapshot = document.layout(Viewport::new(40, 12));
    let inside = snapshot
        .runs
        .iter()
        .find(|run| run.text == "Inside the frame")
        .expect("the frame's text");
    let frames = document.frames().expect("frames");
    assert_eq!(frames.len(), 1);
    let (element, frame) = frames[0];
    assert_eq!(inside.node.frame(), frame);
    assert_eq!((inside.origin.col, inside.origin.row), (0, 1));
    let hit = document
        .frame_at(CellPoint::new(1, 1))
        .expect("query")
        .expect("in the frame");
    assert_eq!(
        (hit.element, hit.frame, hit.point),
        (element, frame, CellPoint::new(1, 0))
    );
    // The frame's timer changes its document; the page's next layout shows it.
    for ms in 1..50 {
        document.tick(Duration::from_millis(ms)).unwrap();
    }
    let changed = document.layout(Viewport::new(40, 12));
    assert!(
        changed
            .runs
            .iter()
            .any(|run| run.text == "Changed inside" && run.node.frame() == frame),
        "{:?}",
        changed.runs.iter().map(|run| &run.text).collect::<Vec<_>>()
    );
}
