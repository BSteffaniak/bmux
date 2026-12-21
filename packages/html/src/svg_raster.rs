//! The SVG rasterizer: SVG islands and SVG images drawn with `bmux_svg`, and decoded images
//! scaled to the requested size.
//!
//! Every SVG document shares one font database, created on first use, that holds only
//! BMUX's bundled diagram font for every family: SVG text is drawn in the face that
//! script measurement (`getBBox`, `getComputedTextLength`, canvas `measureText`) uses, so
//! labels that libraries such as D3 or Mermaid lay out fit the space they reserved, and
//! drawing never scans system fonts.

use std::sync::{Arc, OnceLock};

use bmux_svg::{FontDb, FontResolver, Options, Pixmap, Transform, Tree};

use crate::models::{ErrorKind, HtmlError, PixelSize, RasterImage};
use crate::raster::{fit_within, scale_pixels};
use crate::seams::{IslandContent, PreparedSvg, Rasterizer};

/// The font database every SVG document shares.
fn fonts() -> Arc<dyn FontResolver> {
    static FONTS: OnceLock<Arc<FontDb>> = OnceLock::new();
    let fonts: Arc<FontDb> = Arc::clone(FONTS.get_or_init(|| Arc::new(FontDb::diagram())));
    fonts
}

/// Parsing options for page SVG: the shared font database with the diagram face as the
/// default family.
pub fn options() -> Options {
    Options {
        fonts: Some(fonts()),
        font_family: bmux_fonts::DIAGRAM_FONT_FAMILY.to_string(),
        ..Options::default()
    }
}

fn prepared(tree: Tree) -> PreparedSvg {
    let size = tree.size();
    PreparedSvg {
        size: (size.width(), size.height()),
        tree: Arc::new(tree),
    }
}

fn invalid(error: &bmux_svg::Error) -> HtmlError {
    HtmlError::new(ErrorKind::Raster, format!("invalid SVG: {error}"))
}

/// Parse SVG markup.
///
/// # Errors
///
/// * The markup is not a well-formed SVG document or exceeds the limits.
pub fn prepare_markup(source: &str) -> Result<PreparedSvg, HtmlError> {
    Tree::from_str(source, &options())
        .map(prepared)
        .map_err(|error| invalid(&error))
}

/// Parse an SVG image's bytes (UTF-8 / UTF-16 text, or gzip-compressed `.svgz`).
///
/// # Errors
///
/// * The data is not an SVG document or exceeds the limits.
#[cfg(feature = "native")]
pub fn prepare_data(data: &[u8]) -> Result<PreparedSvg, HtmlError> {
    Tree::from_data(data, &options())
        .map(prepared)
        .map_err(|error| invalid(&error))
}

/// Lower an inline `<svg>` element of a `bmux_dom` document.
///
/// # Errors
///
/// * The element is not an SVG `<svg>` element or the subtree exceeds the limits.
#[cfg(feature = "native")]
pub fn prepare_dom(dom: &bmux_dom::Dom, svg: bmux_dom::NodeId) -> Result<PreparedSvg, HtmlError> {
    Tree::from_dom(dom, svg, &options())
        .map(prepared)
        .map_err(|error| invalid(&error))
}

/// Draws SVG with `bmux_svg` and scales decoded images.
#[derive(Debug, Default, Clone, Copy)]
pub struct SvgRasterizer;

impl Rasterizer for SvgRasterizer {
    fn rasterize(
        &mut self,
        content: &IslandContent,
        size: PixelSize,
    ) -> Result<RasterImage, HtmlError> {
        match content {
            IslandContent::Pixels(image) => Ok(scale_pixels(image, fit_within(image.size, size))),
            IslandContent::Svg { source } => Ok(draw(&prepare_markup(source)?.tree, size)),
            IslandContent::PreparedSvg(svg) => Ok(draw(&svg.tree, size)),
        }
    }
}

/// Draw `tree` scaled to fit `size` (keeping its aspect ratio, centred), as straight-alpha
/// pixels.
fn draw(tree: &Tree, size: PixelSize) -> RasterImage {
    let natural = tree.size();
    let width = size.width.max(1);
    let height = size.height.max(1);
    #[allow(clippy::cast_precision_loss)]
    // Pixel dimensions are far below f32's exact integer range.
    let (w, h) = (width as f32, height as f32);
    let scale = (w / natural.width()).min(h / natural.height());
    let (dx, dy) = (
        f32::mul_add(natural.width(), -scale, w) / 2.0,
        f32::mul_add(natural.height(), -scale, h) / 2.0,
    );
    let mut pixmap = Pixmap::new(width as usize, height as usize);
    bmux_svg::render(
        tree,
        Transform {
            m: [scale, 0.0, 0.0, scale, dx, dy],
        },
        &mut pixmap,
    );
    RasterImage {
        size: PixelSize::new(width, height),
        rgba: pixmap.to_straight().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_svg_at_the_requested_size_with_straight_alpha() {
        let mut rasterizer = SvgRasterizer;
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="#ff0000" fill-opacity="0.5"/><text x="0" y="9">A</text></svg>"##;
        let image = rasterizer
            .rasterize(
                &IslandContent::Svg { source: svg.into() },
                PixelSize::new(20, 20),
            )
            .unwrap();
        assert_eq!(image.size, PixelSize::new(20, 20));
        assert_eq!(image.rgba.len(), 20 * 20 * 4);
        let first = &image.rgba[..4];
        assert_eq!(first[0], 255, "straight alpha keeps full red: {first:?}");
        assert!((126..=129).contains(&first[3]), "{first:?}");
    }

    #[test]
    fn draws_text_in_the_diagram_face() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><text x="2" y="15" font-family="Arial" font-size="14">Hi</text></svg>"#;
        let image = SvgRasterizer
            .rasterize(
                &IslandContent::Svg { source: svg.into() },
                PixelSize::new(40, 20),
            )
            .unwrap();
        assert!(
            image.rgba.chunks(4).any(|pixel| pixel[3] > 128),
            "text is drawn"
        );
    }

    #[test]
    fn prepared_svg_draws_fitted_and_centred() {
        let svg = prepare_markup(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 4 2"><rect width="4" height="2" fill="blue"/></svg>"#,
        )
        .unwrap();
        assert_eq!(svg.size(), (4.0, 2.0));
        let image = SvgRasterizer
            .rasterize(&IslandContent::PreparedSvg(svg), PixelSize::new(8, 8))
            .unwrap();
        // Rows 2..6 are blue, the rest transparent.
        let pixel = |x: usize, y: usize| image.rgba[(y * 8 + x) * 4..(y * 8 + x) * 4 + 4].to_vec();
        assert_eq!(pixel(4, 4), [0, 0, 255, 255]);
        assert_eq!(pixel(4, 0)[3], 0);
    }

    #[test]
    fn rejects_invalid_svg() {
        let error = SvgRasterizer
            .rasterize(
                &IslandContent::Svg {
                    source: "<svg".into(),
                },
                PixelSize::new(4, 4),
            )
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Raster);
    }
}
