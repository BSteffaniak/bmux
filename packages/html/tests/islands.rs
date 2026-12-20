//! Raster islands with the resvg rasterizer, on Blitz and the native backend.

#![cfg(any(feature = "resvg", all(feature = "native", feature = "svg-raster")))]

use std::sync::Arc;

use bmux_html::models::{
    CellRect, IslandKind, IslandSource, PagePolicy, PixelSize, ResourceLimits, Viewport,
};
use bmux_html::{AssetRequest, HtmlEngine};

/// The bounding box of the opaque pixels of `rgba`, `width` pixels wide: `(x, y, w, h)`.
fn painted_box(rgba: &[u8], width: u32) -> (u32, u32, u32, u32) {
    let (mut left, mut top, mut right, mut bottom) = (u32::MAX, u32::MAX, 0, 0);
    for (index, pixel) in rgba.chunks(4).enumerate() {
        if pixel[3] > 200 {
            let (x, y) = (index as u32 % width, index as u32 / width);
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + 1);
            bottom = bottom.max(y + 1);
        }
    }
    (left, top, right - left, bottom - top)
}

macro_rules! islands {
    ($name:ident, $engine:expr) => {
        mod $name {
            use super::*;

            fn engine() -> HtmlEngine {
                $engine
            }

fn png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let pixels: Vec<u8> = rgba.repeat((width * height) as usize);
    bmux_raster::encode_png(width, height, 4, &pixels).unwrap()
}

const PAGE: &str = r##"<body>
<svg width="64" height="32" viewBox="0 0 64 32"><title>Flow chart</title><rect width="64" height="32" fill="#00ff00"/></svg>
<figure><img src="img/red.png" alt="Red square"><figcaption>Figure 1: red</figcaption></figure>
<p><img src="diagram.svg"></p>
<p><img src="broken.webp" alt="Unsupported"></p>
<p><a href="https://example.com"><img src="img/red.png" alt="linked"></a></p>
</body>"##;

fn assets_engine() -> HtmlEngine {
    let red = png(80, 32, [255, 0, 0, 255]);
    engine().with_resolver(Arc::new(move |request: &AssetRequest| {
        match request.relative_path.as_deref()? {
            "img/red.png" => Some(red.clone()),
            "diagram.svg" => Some(
                br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#0000ff"/></svg>"##.to_vec(),
            ),
            "broken.webp" => Some(b"RIFF\0\0\0\0WEBPVP8 ".to_vec()),
            _ => None,
        }
    }))
}

#[test]
fn svg_and_images_become_sized_islands_with_fallback_text() {
    let document = assets_engine().load(PAGE, None, PagePolicy::default()).unwrap();
    let snapshot = document.layout(Viewport::new(80, 24));
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    let islands = &snapshot.islands;
    assert_eq!(islands.len(), 5, "{islands:#?}");

    let svg = &islands[0];
    assert_eq!(svg.source, IslandSource::Lazy, "{svg:?}");
    assert_eq!(svg.kind, IslandKind::Svg);
    assert_eq!(svg.alt.as_deref(), Some("Flow chart"));
    // 64x32 px on the default 8x16 grid.
    assert_eq!((svg.rect.width, svg.rect.height), (8, 2));

    let image = &islands[1];
    assert_eq!(image.kind, IslandKind::Image);
    assert_eq!(image.intrinsic, Some(PixelSize::new(80, 32)));
    assert_eq!((image.rect.width, image.rect.height), (10, 2));
    assert_eq!(image.caption.as_deref(), Some("Figure 1: red"));
    assert_eq!(image.source, IslandSource::Lazy);

    assert_eq!(islands[2].kind, IslandKind::Svg);
    assert!(matches!(
        islands[3].source,
        IslandSource::Unavailable { .. }
    ));
    assert_eq!(islands[3].alt.as_deref(), Some("Unsupported"));
    assert!(islands[4].link.is_some());
    let link = &snapshot.links[islands[4].link.unwrap() as usize];
    assert!(link.rects.contains(&islands[4].rect));
}

#[test]
fn islands_rasterize_lazily_within_the_pixel_bound() {
    let policy = PagePolicy {
        limits: ResourceLimits {
            island_max_px: 400,
            ..ResourceLimits::default()
        },
        ..PagePolicy::default()
    };
    let document = assets_engine().load(PAGE, None, policy).unwrap();
    let snapshot = document.layout(Viewport::new(80, 24));
    let svg = document
        .rasterize(snapshot.islands[0].id, PixelSize::new(64, 32))
        .unwrap();
    assert!(svg.size.area() <= 400, "{:?}", svg.size);
    assert_eq!(svg.rgba[..4], [0, 255, 0, 255]);

    let image = document
        .rasterize(snapshot.islands[1].id, PixelSize::new(800, 320))
        .unwrap();
    assert!(image.size.area() <= 400, "{:?}", image.size);
    assert_eq!(image.rgba[..4], [255, 0, 0, 255]);

    let from_file = document
        .rasterize(snapshot.islands[2].id, PixelSize::new(16, 16))
        .unwrap();
    assert_eq!(from_file.rgba[..4], [0, 0, 255, 255]);

    assert!(
        document
            .rasterize(snapshot.islands[3].id, PixelSize::new(8, 8))
            .is_err()
    );
    let _ = CellRect::default();
}



        }
    };
}

#[cfg(feature = "resvg")]
islands!(blitz, HtmlEngine::blitz());

#[cfg(all(feature = "native", feature = "svg-raster"))]
islands!(native, HtmlEngine::native());

/// SVG sized as Mermaid sizes its diagrams (`width="100%"`, a `max-width` style and a
/// viewBox), inline or as an image, gets an island with the viewBox's aspect ratio and draws
/// at that ratio across the island: no stretched content, no empty band.
fn percentage_width_viewbox_svg_keeps_its_aspect_ratio(engine: HtmlEngine) {
    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100%" style="max-width: 400px;" viewBox="-8 -8 400 100"><rect x="-8" y="-8" width="400" height="100" fill="#00ff00"/></svg>"##;
    let page =
        format!("<body><p>before</p>{SVG}<p>between</p><img src=\"wide.svg\"><p>after</p></body>");
    let document = engine
        .with_resolver(Arc::new(|request: &AssetRequest| {
            (request.relative_path.as_deref()? == "wide.svg").then(|| SVG.as_bytes().to_vec())
        }))
        .load(&page, None, PagePolicy::default())
        .unwrap();
    for cols in [120_u16, 30] {
        let snapshot = document.layout(Viewport::new(cols, 24));
        assert_eq!(snapshot.islands.len(), 2, "{:#?}", snapshot.islands);
        for (index, island) in snapshot.islands.iter().enumerate() {
            assert_eq!(island.source, IslandSource::Lazy, "{island:?}");
            let size = PixelSize::new(island.rect.width * 8, island.rect.height * 16);
            // The inline SVG is as wide as its max-width allows; each island is as tall as
            // its viewBox ratio makes its width (to whole rows).
            if index == 0 {
                let expected = (u32::from(cols) * 8).min(400);
                assert!(
                    size.width.abs_diff(expected) <= 8,
                    "{cols} cols: {island:?}"
                );
            }
            let ideal = f64::from(size.width) / 4.0;
            assert!(
                (f64::from(size.height) - ideal).abs() <= 16.0,
                "{cols} cols: {size:?} for a 4:1 viewBox"
            );
            let raster = document.rasterize(island.id, size).unwrap();
            let (x, y, w, h) = painted_box(&raster.rgba, raster.size.width);
            let ratio = f64::from(w) / f64::from(h);
            assert!(
                (ratio - 4.0).abs() < 0.15,
                "{cols} cols: drawn {w}x{h} at ({x}, {y})"
            );
            // The drawing fills the island along its limiting axis, centered on the other.
            assert!(
                w + 2 >= raster.size.width || h + 2 >= raster.size.height,
                "{cols} cols: drawn {w}x{h} in {:?}",
                raster.size
            );
            let (spare_top, spare_bottom) = (y, raster.size.height - y - h);
            assert!(
                spare_top.abs_diff(spare_bottom) <= 2,
                "{cols} cols: centered vertically, not pinned: {spare_top} above, {spare_bottom} below"
            );
        }
    }
}

#[cfg(feature = "resvg")]
#[test]
fn blitz_percentage_width_viewbox_svg_keeps_its_aspect_ratio() {
    percentage_width_viewbox_svg_keeps_its_aspect_ratio(HtmlEngine::blitz());
}

#[cfg(all(feature = "native", feature = "svg-raster"))]
#[test]
#[ignore = "bmux_layout derives a replaced element's auto height from its unclamped percentage \
            width (max-width applies to the width only); see the README"]
fn native_percentage_width_viewbox_svg_keeps_its_aspect_ratio() {
    percentage_width_viewbox_svg_keeps_its_aspect_ratio(HtmlEngine::native());
}
