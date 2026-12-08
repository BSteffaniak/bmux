//! Raster islands from the Blitz backend with the resvg rasterizer.

#![cfg(feature = "resvg")]

use std::sync::Arc;

use bmux_html::models::{
    CellRect, IslandKind, IslandSource, PagePolicy, PixelSize, ResourceLimits, Viewport,
};
use bmux_html::{AssetRequest, HtmlEngine};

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

fn engine() -> HtmlEngine {
    let red = png(80, 32, [255, 0, 0, 255]);
    HtmlEngine::blitz().with_resolver(Arc::new(move |request: &AssetRequest| {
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
    let document = engine().load(PAGE, None, PagePolicy::default()).unwrap();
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
    let document = engine().load(PAGE, None, policy).unwrap();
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
