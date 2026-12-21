//! The native backend's pixel path: `bmux_paint`'s display list rasterized.

#![cfg(feature = "native")]

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};

#[test]
fn screenshots_paint_backgrounds_and_text() {
    let document = HtmlEngine::native()
        .load(
            r#"<!DOCTYPE html><body style="margin:0">
            <div style="background: rgb(0, 128, 0); height: 32px">Hello</div>
            <p>plain text</p></body>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let viewport = Viewport::new(40, 10);
    let snapshot = document.layout(viewport);
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    let image = document.screenshot(1.0).unwrap();
    let cell = viewport.cell_px;
    assert_eq!(image.size.width, 40 * u32::from(cell.width));
    let pixel = |x: u32, y: u32| {
        let at = ((y * image.size.width + x) * 4) as usize;
        [
            image.rgba[at],
            image.rgba[at + 1],
            image.rgba[at + 2],
            image.rgba[at + 3],
        ]
    };
    // The green bar spans the width; the canvas below it is white.
    assert_eq!(pixel(image.size.width - 2, 2), [0, 128, 0, 255]);
    let below = image.size.height - 1;
    assert_eq!(pixel(image.size.width - 2, below), [255, 255, 255, 255]);
    // Glyphs put dark ink on the paragraph's row.
    let ink = (0..image.size.width / 2)
        .flat_map(|x| (32..64.min(image.size.height)).map(move |y| (x, y)))
        .any(|(x, y)| pixel(x, y)[0] < 128);
    assert!(ink, "no glyph ink");
}

#[test]
fn off_canvas_content_is_not_painted() {
    let document = HtmlEngine::native()
        .load(
            r#"<a href="/main" style="position:absolute;left:-9999px">Skip</a><p>x</p>
            <div style="position:absolute;top:-500px">Above</div>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let snapshot = document.layout(Viewport::new(40, 10));
    assert!(!snapshot.runs.iter().any(|run| run.text.contains("Skip")));
    assert!(!snapshot.runs.iter().any(|run| run.text.contains("Above")));
    assert!(snapshot.links.is_empty(), "{:?}", snapshot.links);
    let x = snapshot.runs.iter().find(|run| run.text == "x").expect("x");
    assert_eq!(x.origin.col, 0);
}

#[test]
fn line_breaks_have_boxes() {
    let document = HtmlEngine::native()
        .load("<p>ab<br id=br>cd</p>", None, PagePolicy::default())
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    let (cells, px) = document
        .with_page(|hosted| {
            let page = hosted.page.borrow();
            let br = page.element_by_id("br").expect("br");
            (page.node_rect(br), page.node_rect_px(br))
        })
        .unwrap();
    let cells = cells.expect("cell rect");
    assert_eq!((cells.col, cells.width), (2, 0));
    let px = px.expect("px rect");
    assert!(px[2].abs() < 0.01 && px[3] > 0.0, "{px:?}");
}

/// Inline-block controls align on their text baselines (CSS 2.1 10.8.1): a `<button>`'s
/// label and an `<input>`'s value share a row, whatever their padding and borders.
#[test]
fn buttons_and_inputs_share_a_text_baseline() {
    let document = HtmlEngine::native()
        .load(
            r#"<!DOCTYPE html><body><p><button>Send</button><input value="Typed"> after</p></body>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let snapshot = document.layout(Viewport::new(60, 12));
    let row = |needle: &str| {
        snapshot
            .runs
            .iter()
            .find(|run| run.text.contains(needle))
            .map(|run| run.rect().row)
            .unwrap_or_else(|| panic!("no run with {needle}: {:?}", snapshot.runs))
    };
    assert_eq!(row("Send"), row("Typed"));
    assert_eq!(row("Send"), row("after"));
}
