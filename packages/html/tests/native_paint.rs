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
