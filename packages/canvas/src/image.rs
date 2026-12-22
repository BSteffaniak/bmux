//! Images canvases draw (`CanvasImageSource`): decoded images, image bitmaps and canvas
//! snapshots, all as premultiplied RGBA8, plus `ImageData` and the sampling filters.

use std::sync::Arc;

use bmux_raster::path::composite::{premultiply, unpremultiply};

use crate::error::CanvasError;

/// Largest image side accepted, in pixels.
pub const MAX_IMAGE_SIDE: u32 = 32_768;

/// Largest image area accepted, in pixels.
pub const MAX_IMAGE_PIXELS: u64 = 1 << 28;

/// `imageSmoothingQuality`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SmoothingQuality {
    /// `low`: bilinear.
    #[default]
    Low,
    /// `medium`: bicubic, with box prefiltering when minifying.
    Medium,
    /// `high`: bicubic, with box prefiltering when minifying.
    High,
}

impl SmoothingQuality {
    /// Parse the IDL enumeration value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    /// The IDL enumeration value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// How samples are reconstructed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    /// Nearest neighbour (`imageSmoothingEnabled = false`).
    Nearest,
    /// Bilinear.
    Bilinear,
    /// Catmull-Rom bicubic.
    Bicubic,
}

impl Filter {
    /// The filter for the smoothing settings.
    #[must_use]
    pub const fn for_smoothing(enabled: bool, quality: SmoothingQuality) -> Self {
        if !enabled {
            Self::Nearest
        } else if matches!(quality, SmoothingQuality::Low) {
            Self::Bilinear
        } else {
            Self::Bicubic
        }
    }
}

/// A premultiplied RGBA8 image a canvas can draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    width: u32,
    height: u32,
    data: Arc<[u8]>,
}

fn checked_len(width: u32, height: u32) -> Result<usize, CanvasError> {
    if width > MAX_IMAGE_SIDE
        || height > MAX_IMAGE_SIDE
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err(CanvasError::Range);
    }
    usize::try_from(u64::from(width) * u64::from(height) * 4).map_err(|_| CanvasError::Range)
}

impl Image {
    /// An image from premultiplied RGBA bytes.
    ///
    /// # Errors
    ///
    /// [`CanvasError::Type`] when `data` is not `width × height × 4` bytes, or
    /// [`CanvasError::Range`] when the image is too large.
    pub fn from_premultiplied(width: u32, height: u32, data: Vec<u8>) -> Result<Self, CanvasError> {
        if data.len() != checked_len(width, height)? {
            return Err(CanvasError::Type);
        }
        Ok(Self {
            width,
            height,
            data: data.into(),
        })
    }

    /// An image from straight-alpha RGBA bytes.
    ///
    /// # Errors
    ///
    /// As [`Image::from_premultiplied`].
    pub fn from_straight(width: u32, height: u32, data: &[u8]) -> Result<Self, CanvasError> {
        if data.len() != checked_len(width, height)? {
            return Err(CanvasError::Type);
        }
        let data: Vec<u8> = data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| premultiply(*p))
            .collect();
        Self::from_premultiplied(width, height, data)
    }

    /// Decode PNG data (and JPEG, GIF first frame and BMP with the `formats` feature).
    ///
    /// # Errors
    ///
    /// [`CanvasError::InvalidState`] when the data cannot be decoded within the size bounds.
    pub fn decode(bytes: &[u8]) -> Result<Self, CanvasError> {
        let raster =
            bmux_raster::decode(bytes, MAX_IMAGE_SIDE, MAX_IMAGE_SIDE, MAX_IMAGE_PIXELS * 4)
                .map_err(|_| CanvasError::InvalidState)?;
        Self::from_straight(raster.width, raster.height, &raster.rgba)
            .map_err(|_| CanvasError::InvalidState)
    }

    /// Width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Premultiplied RGBA bytes, rows top to bottom.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Straight-alpha RGBA bytes.
    #[must_use]
    pub fn to_straight(&self) -> Vec<u8> {
        self.data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| unpremultiply(*p))
            .collect()
    }

    /// Whether the image has no pixels.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// The premultiplied pixel at integer coordinates (which must be in bounds), 0..1.
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    fn texel(&self, x: usize, y: usize) -> [f32; 4] {
        let i = (y * self.width as usize + x) * 4;
        let d = &self.data[i..i + 4];
        [
            f32::from(d[0]) / 255.0,
            f32::from(d[1]) / 255.0,
            f32::from(d[2]) / 255.0,
            f32::from(d[3]) / 255.0,
        ]
    }

    /// An image at half the size (box filtered), for minification.
    #[must_use]
    pub fn halved(&self) -> Self {
        let w = (self.width / 2).max(1);
        let h = (self.height / 2).max(1);
        let mut data = Vec::with_capacity(w as usize * h as usize * 4);
        let (sw, sh) = (self.width as usize, self.height as usize);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let mut sum = [0u32; 4];
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let (px, py) = ((2 * x + dx).min(sw - 1), (2 * y + dy).min(sh - 1));
                    let i = (py * sw + px) * 4;
                    for (total, byte) in sum.iter_mut().zip(&self.data[i..i + 4]) {
                        *total += u32::from(*byte);
                    }
                }
                for value in sum {
                    data.push(u8::try_from((value + 2) / 4).unwrap_or(255));
                }
            }
        }
        Self {
            width: w,
            height: h,
            data: data.into(),
        }
    }
}

/// How sampling treats coordinates outside the sampled area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrap {
    /// Clamp to the edge of the source rectangle (`drawImage`).
    Clamp,
    /// Tile.
    Repeat,
    /// Transparent outside.
    Transparent,
}

/// A sampling region of an image: integer pixel bounds `[x0, y0, x1, y1)`.
#[derive(Debug, Clone, Copy)]
pub struct Region {
    /// Left.
    pub x0: i64,
    /// Top.
    pub y0: i64,
    /// Right (exclusive).
    pub x1: i64,
    /// Bottom (exclusive).
    pub y1: i64,
}

impl Image {
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    fn fetch(&self, x: i64, y: i64, region: Region, wrap: (Wrap, Wrap)) -> [f32; 4] {
        let resolve = |v: i64, lo: i64, hi: i64, mode: Wrap| -> Option<i64> {
            match mode {
                Wrap::Clamp => Some(v.clamp(lo, hi - 1)),
                // Most are inside, where no division is needed.
                Wrap::Repeat if (lo..hi).contains(&v) => Some(v),
                Wrap::Repeat => Some(lo + (v - lo).rem_euclid(hi - lo)),
                Wrap::Transparent => (lo..hi).contains(&v).then_some(v),
            }
        };
        let (Some(x), Some(y)) = (
            resolve(x, region.x0, region.x1, wrap.0),
            resolve(y, region.y0, region.y1, wrap.1),
        ) else {
            return [0.0; 4];
        };
        match (usize::try_from(x), usize::try_from(y)) {
            (Ok(x), Ok(y)) if x < self.width as usize && y < self.height as usize => {
                self.texel(x, y)
            }
            _ => [0.0; 4],
        }
    }

    /// Sample at image-space position (`u`, `v`) (pixel centres at `.5`), premultiplied 0..1.
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // Sample coordinates are bounded by the caller.
    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub fn sample(
        &self,
        u: f64,
        v: f64,
        filter: Filter,
        region: Region,
        wrap: (Wrap, Wrap),
    ) -> [f32; 4] {
        if self.is_empty() || region.x1 <= region.x0 || region.y1 <= region.y0 {
            return [0.0; 4];
        }
        if !(u.is_finite() && v.is_finite()) || u.abs() > 1e9 || v.abs() > 1e9 {
            return [0.0; 4];
        }
        match filter {
            Filter::Nearest => self.fetch(u.floor() as i64, v.floor() as i64, region, wrap),
            Filter::Bilinear => {
                let (fx, fy) = (u - 0.5, v - 0.5);
                let (x0, y0) = (fx.floor(), fy.floor());
                let (tx, ty) = ((fx - x0) as f32, (fy - y0) as f32);
                let (x0, y0) = (x0 as i64, y0 as i64);
                let a = self.fetch(x0, y0, region, wrap);
                let b = self.fetch(x0 + 1, y0, region, wrap);
                let c = self.fetch(x0, y0 + 1, region, wrap);
                let d = self.fetch(x0 + 1, y0 + 1, region, wrap);
                let mix = |k: usize| {
                    let top = (b[k] - a[k]).mul_add(tx, a[k]);
                    let bottom = (d[k] - c[k]).mul_add(tx, c[k]);
                    (bottom - top).mul_add(ty, top)
                };
                // Not `from_fn`, which is not always inlined.
                [mix(0), mix(1), mix(2), mix(3)]
            }
            Filter::Bicubic => {
                let (fx, fy) = (u - 0.5, v - 0.5);
                let (x0, y0) = (fx.floor(), fy.floor());
                let (tx, ty) = ((fx - x0) as f32, (fy - y0) as f32);
                let (x0, y0) = (x0 as i64, y0 as i64);
                let wx = catmull_rom(tx);
                let wy = catmull_rom(ty);
                let mut out = [0.0f32; 4];
                for (j, wyj) in (-1i64..).zip(wy.iter()) {
                    for (i, wxi) in (-1i64..).zip(wx.iter()) {
                        let p = self.fetch(x0 + i, y0 + j, region, wrap);
                        let w = wxi * wyj;
                        for k in 0..4 {
                            out[k] = p[k].mul_add(w, out[k]);
                        }
                    }
                }
                let a = out[3].clamp(0.0, 1.0);
                [
                    out[0].clamp(0.0, a),
                    out[1].clamp(0.0, a),
                    out[2].clamp(0.0, a),
                    a,
                ]
            }
        }
    }
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn catmull_rom(t: f32) -> [f32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    [
        0.5 * (2.0f32.mul_add(t2, -t3) - t),
        f32::midpoint(3.0f32.mul_add(t3, -5.0 * t2), 2.0),
        f32::midpoint((-3.0f32).mul_add(t3, 4.0 * t2), t),
        0.5 * (t3 - t2),
    ]
}

/// `ImageData`: straight-alpha RGBA8 pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageData {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl ImageData {
    /// Transparent black pixels (`new ImageData(sw, sh)`).
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a zero dimension, [`CanvasError::Range`] when too large.
    pub fn new(width: u32, height: u32) -> Result<Self, CanvasError> {
        if width == 0 || height == 0 {
            return Err(CanvasError::IndexSize);
        }
        let len = checked_len(width, height)?;
        Ok(Self {
            width,
            height,
            data: vec![0; len],
        })
    }

    /// Wrap existing straight-alpha data (`new ImageData(data, sw, sh?)`); `height` is
    /// derived when `None`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::InvalidState`] when the length is not a non-zero multiple of 4, and
    /// [`CanvasError::IndexSize`] when it does not match the dimensions.
    pub fn from_data(data: Vec<u8>, width: u32, height: Option<u32>) -> Result<Self, CanvasError> {
        if data.is_empty() || !data.len().is_multiple_of(4) {
            return Err(CanvasError::InvalidState);
        }
        if width == 0 {
            return Err(CanvasError::IndexSize);
        }
        let pixels = data.len() / 4;
        if !pixels.is_multiple_of(width as usize) {
            return Err(CanvasError::IndexSize);
        }
        let derived = u32::try_from(pixels / width as usize).map_err(|_| CanvasError::IndexSize)?;
        if height.is_some_and(|h| h != derived) {
            return Err(CanvasError::IndexSize);
        }
        checked_len(width, derived)?;
        Ok(Self {
            width,
            height: derived,
            data,
        })
    }

    /// Width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// The straight-alpha RGBA bytes.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// The bytes, mutably (`imageData.data[i] = v`).
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Consume into the bytes.
    #[must_use]
    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// The pixels as an [`Image`] (premultiplied), to draw or pattern with.
    ///
    /// # Errors
    ///
    /// Never for a valid `ImageData`; the size bounds are shared.
    pub fn to_image(&self) -> Result<Image, CanvasError> {
        Image::from_straight(self.width, self.height, &self.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_data_validation() {
        assert_eq!(ImageData::new(0, 1), Err(CanvasError::IndexSize));
        let d = ImageData::from_data(vec![0; 32], 2, None).unwrap();
        assert_eq!((d.width(), d.height()), (2, 4));
        assert_eq!(
            ImageData::from_data(vec![0; 32], 3, None),
            Err(CanvasError::IndexSize)
        );
        assert_eq!(
            ImageData::from_data(vec![0; 6], 1, None),
            Err(CanvasError::InvalidState)
        );
        assert_eq!(
            ImageData::from_data(vec![0; 32], 2, Some(3)),
            Err(CanvasError::IndexSize)
        );
    }

    #[test]
    fn samples_with_each_filter() {
        let img = Image::from_straight(2, 1, &[255, 0, 0, 255, 0, 0, 255, 255]).unwrap();
        let region = Region {
            x0: 0,
            y0: 0,
            x1: 2,
            y1: 1,
        };
        let clamp = (Wrap::Clamp, Wrap::Clamp);
        assert_eq!(
            img.sample(0.2, 0.5, Filter::Nearest, region, clamp),
            [1.0, 0.0, 0.0, 1.0]
        );
        let mid = img.sample(1.0, 0.5, Filter::Bilinear, region, clamp);
        assert!((mid[0] - 0.5).abs() < 1e-6 && (mid[2] - 0.5).abs() < 1e-6);
        let edge = img.sample(0.5, 0.5, Filter::Bicubic, region, clamp);
        assert!((edge[0] - 1.0).abs() < 1e-6);
        let outside = img.sample(
            5.0,
            0.5,
            Filter::Nearest,
            region,
            (Wrap::Transparent, Wrap::Clamp),
        );
        assert_eq!(outside, [0.0; 4]);
        let tiled = img.sample(
            2.5,
            0.5,
            Filter::Nearest,
            region,
            (Wrap::Repeat, Wrap::Repeat),
        );
        assert_eq!(tiled, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(img.halved().width(), 1);
    }
}
