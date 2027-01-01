//! Images the native backend loads through the page's asset loader: raster images (PNG,
//! JPEG, GIF, BMP, WebP) decoded by `bmux_raster`, SVG documents parsed by `bmux_svg` (or
//! kept as source without `svg-raster`) with their natural size.

use std::collections::BTreeMap;
#[cfg(not(feature = "svg-raster"))]
use std::sync::Arc;

use bmux_web_fetch::Priority;

use crate::ahead::Awaited;
use crate::assets::AssetLoader;
use crate::models::{PixelSize, RasterImage};

/// An SVG image: parsed for drawing with the `svg-raster` feature, else its source.
#[cfg(feature = "svg-raster")]
pub type SvgImage = crate::seams::PreparedSvg;
/// An SVG image: parsed for drawing with the `svg-raster` feature, else its source.
#[cfg(not(feature = "svg-raster"))]
pub type SvgImage = Arc<str>;

/// A loaded image.
#[derive(Debug, Clone)]
pub enum Image {
    /// Decoded pixels.
    Raster(RasterImage),
    /// An SVG document with its natural size, when known.
    Svg(SvgImage, Option<PixelSize>),
    /// The image could not be loaded or decoded.
    Failed,
}

impl Image {
    /// What the file `bytes` shows, on any thread.
    pub fn prepare(bytes: &[u8]) -> Self {
        let is_raster = SIGNATURES
            .iter()
            .any(|signature| bytes.starts_with(signature))
            || bmux_raster::webp::is_webp(bytes);
        if !is_raster {
            return load_svg(bytes);
        }
        bmux_raster::decode(bytes, MAX_SIDE, MAX_SIDE, MAX_DECODED_BYTES).map_or(
            Self::Failed,
            |raster| {
                Self::Raster(RasterImage {
                    size: PixelSize::new(raster.width, raster.height),
                    rgba: raster.rgba.into(),
                })
            },
        )
    }

    /// The bytes its pixels take.
    pub fn pixel_bytes(&self) -> usize {
        match self {
            Self::Raster(image) => image.rgba.len(),
            _ => 0,
        }
    }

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
    loaded: BTreeMap<String, Image>,
    /// Bumped when an image finishes loading.
    pub completions: u64,
    /// Those a layout went on without.
    awaited: Awaited,
    /// Those that say they can wait until they are near the view (`loading=lazy`), by element
    /// (id bits). They load once they are, or when the page is done with the rest: hosts may
    /// show a page without saying what of it, so none is left out.
    later: BTreeMap<u64, Later>,
}

#[derive(Debug)]
struct Later {
    url: String,
    crossorigin: Option<String>,
    priority: Priority,
}

/// What an `<img>` says about its load.
#[derive(Debug, Clone, Copy)]
pub struct Wish<'a> {
    /// The element (id bits).
    pub element: u64,
    pub crossorigin: Option<&'a str>,
    pub is_lazy: bool,
    pub priority: Priority,
}

const SIGNATURES: [&[u8]; 5] = [b"\x89PNG", b"\xff\xd8\xff", b"GIF87a", b"GIF89a", b"BM"];
const MAX_SIDE: u32 = 16_384;
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;

impl Images {
    /// The image at `src` (relative to the page), loading it on first use as its element
    /// wishes.
    pub fn get(&mut self, assets: &AssetLoader, src: &str, wish: Wish<'_>) -> &Image {
        let url = assets.resolve_href(src);
        self.later.remove(&wish.element);
        if !self.loaded.contains_key(&url) {
            let (crossorigin, priority) = (wish.crossorigin, wish.priority);
            if wish.is_lazy
                && assets.can_load_later(&url, bmux_web_fetch::Destination::Image, crossorigin)
            {
                let later = Later {
                    url,
                    crossorigin: crossorigin.map(ToString::to_string),
                    priority,
                };
                self.later.insert(wish.element, later);
                return &Image::Failed;
            }
            if !assets.load_ahead_with(
                &url,
                bmux_web_fetch::Destination::Image,
                crossorigin,
                priority,
            ) {
                // (Laid out like one that cannot be shown until it is there.)
                self.awaited.add(assets.awaited(
                    &url,
                    bmux_web_fetch::Destination::Image,
                    crossorigin,
                ));
                return &Image::Failed;
            }
            let loaded = assets.image(&url, crossorigin);
            self.completions += 1;
            self.loaded.insert(url.clone(), loaded);
        }
        &self.loaded[&url]
    }

    /// Whether images wait until they are near the view.
    pub fn has_later(&self) -> bool {
        !self.later.is_empty()
    }

    /// Loads those of the images that wait whose element (id bits) is due.
    pub fn load_later(&mut self, assets: &AssetLoader, is_due: impl Fn(u64) -> bool) {
        for (_, image) in self.later.extract_if(.., |element, _| is_due(*element)) {
            let crossorigin = image.crossorigin.as_deref();
            let destination = bmux_web_fetch::Destination::Image;
            let _ = assets.load_ahead_with(&image.url, destination, crossorigin, image.priority);
            self.awaited
                .add(assets.awaited(&image.url, destination, crossorigin));
        }
    }

    /// Whether images came that a layout went on without.
    pub fn has_arrivals(&self, assets: &AssetLoader) -> bool {
        self.awaited.is_due(|key| assets.is_here(key))
    }

    /// Has the layout about to start take the images that came. Whether any did.
    pub fn note_arrivals(&mut self, assets: &AssetLoader) -> bool {
        let came = self.has_arrivals(assets);
        if came {
            self.awaited.clear();
            self.completions += 1;
        }
        came
    }

    /// The image at `src`, if it was loaded.
    pub fn peek(&self, assets: &AssetLoader, src: &str) -> Option<&Image> {
        self.loaded.get(&assets.resolve_href(src))
    }
}

/// An SVG image (text, or gzip-compressed `.svgz`), parsed by `bmux_svg`.
#[cfg(feature = "svg-raster")]
fn load_svg(bytes: &[u8]) -> Image {
    let compressed = bytes.starts_with(&[0x1f, 0x8b]);
    let text = String::from_utf8_lossy(bytes);
    let head = text.trim_start_matches('\u{feff}').trim_start();
    if !compressed && (!head.starts_with('<') || !text.contains("<svg")) {
        return Image::Failed;
    }
    let Ok(svg) = crate::svg_raster::prepare_data(bytes) else {
        return Image::Failed;
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Positive, finite pixel sizes.
    let parsed = || {
        let (width, height) = svg.size();
        PixelSize::new(width.ceil() as u32, height.ceil() as u32)
    };
    // The root's own attributes decide whether it has a natural size at all (bmux_svg
    // falls back to a default size).
    let size = if compressed {
        Some(parsed())
    } else {
        svg_size(&text)
    };
    Image::Svg(svg, size)
}

/// An SVG image kept as source (drawing it needs the `svg-raster` feature).
#[cfg(not(feature = "svg-raster"))]
fn load_svg(bytes: &[u8]) -> Image {
    let text = String::from_utf8_lossy(bytes);
    let head = text.trim_start_matches('\u{feff}').trim_start();
    if head.starts_with('<') && text.contains("<svg") {
        let size = svg_size(&text);
        return Image::Svg(text.into_owned().into(), size);
    }
    Image::Failed
}

/// The size of the SVG image `bytes`, if it is one: its natural size, or that of replaced
/// elements without one.
pub fn svg_image_size(bytes: &[u8]) -> Option<PixelSize> {
    match load_svg(bytes) {
        Image::Svg(_, size) => Some(size.unwrap_or_else(|| PixelSize::new(300, 150))),
        _ => None,
    }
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
