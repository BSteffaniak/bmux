//! Images the native backend loads through the page's asset loader: raster images decoded
//! by `bmux_raster`, SVG documents kept as source with their natural size.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::assets::AssetLoader;
use crate::models::{PixelSize, RasterImage};

/// A loaded image.
#[derive(Debug, Clone)]
pub enum Loaded {
    /// Decoded pixels.
    Raster(RasterImage),
    /// SVG source with its natural size, when known.
    Svg(Arc<str>, Option<PixelSize>),
    /// The image could not be loaded or decoded.
    Failed,
}

impl Loaded {
    /// The natural pixel size.
    pub const fn size(&self) -> Option<PixelSize> {
        match self {
            Self::Raster(image) => Some(image.size),
            Self::Svg(_, size) => *size,
            Self::Failed => None,
        }
    }
}

/// Images by resolved URL.
#[derive(Debug, Default)]
pub struct Images {
    loaded: BTreeMap<String, Loaded>,
    /// Bumped when an image finishes loading.
    pub completions: u64,
}

const SIGNATURES: [&[u8]; 5] = [b"\x89PNG", b"\xff\xd8\xff", b"GIF87a", b"GIF89a", b"BM"];
const MAX_SIDE: u32 = 16_384;
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;

impl Images {
    /// The image at `src` (relative to the page), loading it on first use.
    pub fn get(&mut self, assets: &AssetLoader, src: &str) -> &Loaded {
        let url = assets.resolve_href(src);
        if !self.loaded.contains_key(&url) {
            let loaded = load(assets, &url);
            self.completions += 1;
            self.loaded.insert(url.clone(), loaded);
        }
        &self.loaded[&url]
    }

    /// The image at `src`, if it was loaded.
    pub fn peek(&self, assets: &AssetLoader, src: &str) -> Option<&Loaded> {
        self.loaded.get(&assets.resolve_href(src))
    }
}

fn load(assets: &AssetLoader, url: &str) -> Loaded {
    let Ok(bytes) = assets.fetch(url) else {
        return Loaded::Failed;
    };
    if SIGNATURES
        .iter()
        .any(|signature| bytes.starts_with(signature))
    {
        return bmux_raster::decode(&bytes, MAX_SIDE, MAX_SIDE, MAX_DECODED_BYTES).map_or(
            Loaded::Failed,
            |raster| {
                Loaded::Raster(RasterImage {
                    size: PixelSize::new(raster.width, raster.height),
                    rgba: raster.rgba.into(),
                })
            },
        );
    }
    let text = String::from_utf8_lossy(&bytes);
    let head = text.trim_start_matches('\u{feff}').trim_start();
    if head.starts_with('<') && text.contains("<svg") {
        let size = svg_size(&text);
        return Loaded::Svg(text.into_owned().into(), size);
    }
    Loaded::Failed
}

/// The natural size of an SVG document from its root's `width` / `height` (or `viewBox`).
pub fn svg_size(source: &str) -> Option<PixelSize> {
    let dom = bmux_dom::Dom::parse_html(source.as_bytes(), super::parse::options(false));
    let svg = dom
        .descendants(dom.document())
        .find(|&node| dom.local_name(node) == Some("svg"))?;
    size_from_attributes(
        dom.get_attribute(svg, "width").as_deref(),
        dom.get_attribute(svg, "height").as_deref(),
        dom.get_attribute(svg, "viewBox").as_deref(),
    )
}

/// A length attribute in px (plain numbers and `px`; percentages are not lengths here).
pub fn length_px(value: &str) -> Option<f32> {
    let value = value.trim();
    let number = value.strip_suffix("px").unwrap_or(value).trim();
    number
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// An SVG's natural size from `width`, `height` and `viewBox`.
pub fn size_from_attributes(
    width: Option<&str>,
    height: Option<&str>,
    view_box: Option<&str>,
) -> Option<PixelSize> {
    let width = width.and_then(length_px);
    let height = height.and_then(length_px);
    let ratio = view_box.and_then(|view_box| {
        let parts: Vec<f32> = view_box
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|part| !part.is_empty())
            .filter_map(|part| part.parse().ok())
            .collect();
        (parts.len() == 4 && parts[2] > 0.0 && parts[3] > 0.0).then(|| (parts[2], parts[3]))
    });
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Finite, non-negative pixel lengths.
    let px = |value: f32| value.ceil() as u32;
    match (width, height, ratio) {
        (Some(w), Some(h), _) => Some(PixelSize::new(px(w), px(h))),
        (Some(w), None, Some((vw, vh))) => Some(PixelSize::new(px(w), px(w * vh / vw))),
        (None, Some(h), Some((vw, vh))) => Some(PixelSize::new(px(h * vw / vh), px(h))),
        (None, None, Some((vw, vh))) => Some(PixelSize::new(px(vw), px(vh))),
        _ => None,
    }
}
