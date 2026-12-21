//! Local `file:` documents load their subresources relative to the document's directory
//! through `bmux_web_fetch` and the host's resolver.

#![cfg(feature = "native")]

use std::sync::{Arc, Mutex};

use bmux_html::models::{IslandKind, IslandSource, PagePolicy, PixelSize, Viewport};
use bmux_html::{AssetRequest, HtmlEngine};

const PAGE: &str = r#"<!doctype html><html><head><link rel="stylesheet" href="site.css"></head>
<body><p class="note">styled</p><img src="red.png" alt="red"></body></html>"#;

#[test]
fn a_file_page_loads_a_sibling_image_and_stylesheet() {
    let seen: Arc<Mutex<Vec<AssetRequest>>> = Arc::default();
    let recorder = Arc::clone(&seen);
    let red = bmux_raster::encode_png(4, 2, 4, &[255, 0, 0, 255].repeat(8)).unwrap();
    let engine = HtmlEngine::native().with_resolver(Arc::new(move |request: &AssetRequest| {
        recorder.lock().unwrap().push(request.clone());
        match request.url.as_str() {
            "file:///home/user/site/red.png" => Some(red.clone()),
            "file:///home/user/site/site.css" => {
                Some(b".note { color: rgb(255, 0, 0); font-weight: bold }".to_vec())
            }
            _ => None,
        }
    }));
    let document = engine
        .load(
            PAGE,
            Some("file:///home/user/site/index.html"),
            PagePolicy::default(),
        )
        .unwrap();
    let snapshot = document.layout(Viewport::new(40, 10));
    let requests = seen.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .any(|r| r.relative_path.as_deref() == Some("red.png") && !r.network),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|r| r.relative_path.as_deref() == Some("site.css")),
        "{requests:?}"
    );
    let island = snapshot
        .islands
        .iter()
        .find(|island| island.kind == IslandKind::Image)
        .expect("image island");
    assert_eq!(island.source, IslandSource::Lazy, "{island:?}");
    assert_eq!(island.intrinsic, Some(PixelSize::new(4, 2)));
    let run = snapshot
        .runs
        .iter()
        .find(|run| run.text.contains("styled"))
        .expect("text run");
    assert!(run.style.bold, "the sibling stylesheet applies: {run:?}");
    assert_eq!(run.style.color.map(|c| (c.r, c.g, c.b)), Some((255, 0, 0)));
}

#[test]
fn a_file_page_cannot_reach_outside_its_directory() {
    let seen: Arc<Mutex<Vec<AssetRequest>>> = Arc::default();
    let recorder = Arc::clone(&seen);
    let engine = HtmlEngine::native().with_resolver(Arc::new(move |request: &AssetRequest| {
        recorder.lock().unwrap().push(request.clone());
        Some(b"x".to_vec())
    }));
    let document = engine
        .load(
            r#"<img src="../secret.png" alt="a"><img src="file:///etc/passwd" alt="b">"#,
            Some("file:///home/user/site/index.html"),
            PagePolicy::default(),
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn webp_images_decode_through_bmux_raster() {
    let lossless: &[u8] = include_bytes!("fixtures/images/lossless_vec_1_0.webp");
    let expected = bmux_raster::decode(lossless, 4096, 4096, 1 << 26).unwrap();
    let bytes = lossless.to_vec();
    let engine = HtmlEngine::native().with_resolver(Arc::new(move |request: &AssetRequest| {
        (request.relative_path.as_deref() == Some("photo.webp")).then(|| bytes.clone())
    }));
    let document = engine
        .load(
            r#"<img src="photo.webp" alt="photo">"#,
            Some("file:///home/user/site/index.html"),
            PagePolicy::default(),
        )
        .unwrap();
    let snapshot = document.layout(Viewport::new(40, 10));
    let island = snapshot
        .islands
        .iter()
        .find(|island| island.kind == IslandKind::Image)
        .expect("image island");
    assert_eq!(island.source, IslandSource::Lazy, "{island:?}");
    let size = PixelSize::new(expected.width, expected.height);
    assert_eq!(island.intrinsic, Some(size));
    let pixels = document.rasterize(island.id, size).unwrap();
    assert_eq!(&*pixels.rgba, &expected.rgba[..]);
}
