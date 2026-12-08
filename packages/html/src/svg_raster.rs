//! The resvg rasterizer: SVG islands drawn with a bundled font, and decoded
//! images scaled to the requested size.
//!
//! The font database is created on first use and holds only BMUX's bundled
//! diagram font, so drawing never scans system fonts.

use std::sync::{Arc, OnceLock};

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{self, fontdb};

use crate::models::{ErrorKind, HtmlError, PixelSize, RasterImage};
use crate::raster::{fit_within, scale_pixels};
use crate::seams::{IslandContent, Rasterizer};

fn fonts() -> Arc<fontdb::Database> {
    static FONTS: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    Arc::clone(FONTS.get_or_init(|| {
        let mut database = fontdb::Database::new();
        database.load_font_data(bmux_fonts::DIAGRAM_FONT.to_vec());
        {
            let family = bmux_fonts::DIAGRAM_FONT_FAMILY;
            database.set_serif_family(family);
            database.set_sans_serif_family(family);
            database.set_monospace_family(family);
            database.set_cursive_family(family);
            database.set_fantasy_family(family);
        }
        Arc::new(database)
    }))
}

/// Draws SVG with resvg and scales decoded images.
#[derive(Debug, Default, Clone, Copy)]
pub struct ResvgRasterizer;

impl Rasterizer for ResvgRasterizer {
    fn rasterize(
        &mut self,
        content: &IslandContent,
        size: PixelSize,
    ) -> Result<RasterImage, HtmlError> {
        match content {
            IslandContent::Pixels(image) => Ok(scale_pixels(image, fit_within(image.size, size))),
            IslandContent::Svg { source } => draw_svg(source, size),
        }
    }
}

fn draw_svg(source: &str, size: PixelSize) -> Result<RasterImage, HtmlError> {
    let options = usvg::Options {
        fontdb: fonts(),
        font_family: bmux_fonts::DIAGRAM_FONT_FAMILY.to_string(),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_str(source, &options)
        .map_err(|error| HtmlError::new(ErrorKind::Raster, format!("invalid SVG: {error}")))?;
    let natural = tree.size();
    let width = size.width.max(1);
    let height = size.height.max(1);
    let mut pixmap = Pixmap::new(width, height)
        .ok_or_else(|| HtmlError::new(ErrorKind::Raster, "empty raster size"))?;
    #[allow(clippy::cast_precision_loss)]
    // Pixel dimensions are far below f32's exact integer range.
    let scale = (width as f32 / natural.width()).min(height as f32 / natural.height());
    #[allow(clippy::cast_precision_loss)]
    let (dx, dy) = (
        f32::mul_add(natural.width(), -scale, width as f32) / 2.0,
        f32::mul_add(natural.height(), -scale, height as f32) / 2.0,
    );
    resvg::render(
        &tree,
        Transform::from_row(scale, 0.0, 0.0, scale, dx, dy),
        &mut pixmap.as_mut(),
    );
    // tiny-skia stores premultiplied alpha; islands carry straight alpha.
    let mut rgba = pixmap.take();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha != 0 && alpha != 255 {
            for channel in &mut pixel[..3] {
                *channel = u8::try_from(u16::from(*channel) * 255 / alpha).unwrap_or(u8::MAX);
            }
        }
    }
    Ok(RasterImage {
        size: PixelSize::new(width, height),
        rgba: rgba.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_svg_at_the_requested_size_with_straight_alpha() {
        let mut rasterizer = ResvgRasterizer;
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
    fn rejects_invalid_svg() {
        let error = ResvgRasterizer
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
