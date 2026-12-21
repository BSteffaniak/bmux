//! Rasterizer selection and pixel scaling shared by rasterizers.

use crate::models::{ErrorKind, HtmlError, PixelSize, RasterImage};
use crate::seams::{IslandContent, Rasterizer};

/// Resample `image` to `size`.
///
/// Downscaling averages areas; upscaling samples the nearest pixel. Terminal
/// image protocols scale on their own, so callers usually only shrink
/// oversized images.
#[must_use]
pub fn scale_pixels(image: &RasterImage, size: PixelSize) -> RasterImage {
    if image.size == size || size.area() == 0 || image.size.area() == 0 {
        return image.clone();
    }
    let (src_w, src_h) = (image.size.width as usize, image.size.height as usize);
    let (dst_w, dst_h) = (size.width as usize, size.height as usize);
    let mut out = vec![0u8; dst_w * dst_h * 4];
    for y in 0..dst_h {
        let y0 = y * src_h / dst_h;
        let y1 = ((y + 1) * src_h / dst_h).max(y0 + 1).min(src_h);
        for x in 0..dst_w {
            let x0 = x * src_w / dst_w;
            let x1 = ((x + 1) * src_w / dst_w).max(x0 + 1).min(src_w);
            let mut sum = [0u64; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let at = (sy * src_w + sx) * 4;
                    for (channel, total) in sum.iter_mut().enumerate() {
                        *total += u64::from(image.rgba.get(at + channel).copied().unwrap_or(0));
                    }
                }
            }
            let count = ((y1 - y0) * (x1 - x0)) as u64;
            let at = (y * dst_w + x) * 4;
            for (channel, total) in sum.iter().enumerate() {
                out[at + channel] = u8::try_from(total / count).unwrap_or(u8::MAX);
            }
        }
    }
    RasterImage {
        size,
        rgba: out.into(),
    }
}

/// Draws decoded pixels only; SVG needs the `svg-raster` feature.
#[derive(Debug, Clone, Copy, Default)]
pub struct PixelRasterizer;

impl Rasterizer for PixelRasterizer {
    fn rasterize(
        &mut self,
        content: &IslandContent,
        size: PixelSize,
    ) -> Result<RasterImage, HtmlError> {
        match content {
            IslandContent::Pixels(image) => Ok(scale_pixels(image, fit_within(image.size, size))),
            IslandContent::Svg { .. } | IslandContent::PreparedSvg(_) => Err(HtmlError::new(
                ErrorKind::Raster,
                "drawing SVG needs the svg-raster feature",
            )),
        }
    }
}

/// The largest size with `natural`'s aspect ratio that fits in `bounds`, never
/// larger than `natural` itself.
#[must_use]
pub fn fit_within(natural: PixelSize, bounds: PixelSize) -> PixelSize {
    if natural.width <= bounds.width && natural.height <= bounds.height {
        return natural;
    }
    let by_width = u64::from(bounds.width) * u64::from(natural.height);
    let by_height = u64::from(bounds.height) * u64::from(natural.width);
    if by_width <= by_height {
        let height = by_width / u64::from(natural.width.max(1));
        PixelSize::new(
            bounds.width,
            u32::try_from(height).unwrap_or(u32::MAX).max(1),
        )
    } else {
        let width = by_height / u64::from(natural.height.max(1));
        PixelSize::new(
            u32::try_from(width).unwrap_or(u32::MAX).max(1),
            bounds.height,
        )
    }
}

/// The rasterizer for real backends: `bmux_svg` when enabled, otherwise pixels only.
#[cfg(any(feature = "blitz", feature = "native"))]
pub fn default_rasterizer() -> Box<dyn Rasterizer> {
    #[cfg(feature = "svg-raster")]
    {
        Box::new(crate::svg_raster::SvgRasterizer)
    }
    #[cfg(not(feature = "svg-raster"))]
    {
        Box::new(PixelRasterizer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscaling_averages_and_fitting_keeps_aspect() {
        let image = RasterImage {
            size: PixelSize::new(2, 1),
            rgba: vec![0, 0, 0, 255, 255, 255, 255, 255].into(),
        };
        let scaled = scale_pixels(&image, PixelSize::new(1, 1));
        assert_eq!(&*scaled.rgba, &[127, 127, 127, 255]);
        assert_eq!(
            fit_within(PixelSize::new(400, 200), PixelSize::new(100, 100)),
            PixelSize::new(100, 50)
        );
        assert_eq!(
            fit_within(PixelSize::new(10, 10), PixelSize::new(100, 100)),
            PixelSize::new(10, 10)
        );
    }
}
