//! PNG decoding and encoding.

#[cfg(test)]
pub(crate) mod bench;
mod decode;
mod encode;
#[cfg(test)]
mod encode_tests;
pub(crate) mod filter;
mod reduce;
#[cfg(test)]
mod tests;

pub use decode::{Decoder, Error, Header, Layout, Options, Region};
pub use encode::{Compression, EncodeError, ImageSpec, RowEncoder, encode, encode_image};
pub use reduce::encode_rgba8_reduced;

use crate::Raster;

pub(crate) const SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";

/// PNG color types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorType {
    Gray,
    Rgb,
    Indexed,
    GrayAlpha,
    Rgba,
}

impl ColorType {
    const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Gray,
            2 => Self::Rgb,
            3 => Self::Indexed,
            4 => Self::GrayAlpha,
            6 => Self::Rgba,
            _ => return None,
        })
    }

    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Gray => 0,
            Self::Rgb => 2,
            Self::Indexed => 3,
            Self::GrayAlpha => 4,
            Self::Rgba => 6,
        }
    }

    /// Samples per pixel.
    #[must_use]
    pub const fn channels(self) -> usize {
        match self {
            Self::Gray | Self::Indexed => 1,
            Self::GrayAlpha => 2,
            Self::Rgb => 3,
            Self::Rgba => 4,
        }
    }

    /// The color type of `channels` 1 through 4 (gray, gray-alpha, RGB, RGBA).
    #[must_use]
    pub const fn from_channels(channels: u8) -> Option<Self> {
        Some(match channels {
            1 => Self::Gray,
            2 => Self::GrayAlpha,
            3 => Self::Rgb,
            4 => Self::Rgba,
            _ => return None,
        })
    }

    pub(crate) const fn allows_depth(self, depth: u8) -> bool {
        match self {
            Self::Gray => matches!(depth, 1 | 2 | 4 | 8 | 16),
            Self::Indexed => matches!(depth, 1 | 2 | 4 | 8),
            Self::Rgb | Self::GrayAlpha | Self::Rgba => matches!(depth, 8 | 16),
        }
    }
}

/// Encode tightly packed eight-bit grayscale, gray-alpha, RGB, or RGBA samples.
///
/// # Errors
/// Returns an error for invalid dimensions, channel count, or buffer length.
pub fn encode_png(width: u32, height: u32, channels: u8, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let color = ColorType::from_channels(channels).ok_or("unsupported PNG channel count")?;
    if width == 0 || height == 0 || byte_len(width, height, channels)? != bytes.len() {
        return Err("invalid PNG dimensions or buffer length".into());
    }
    let layout = Layout {
        color,
        sixteen_bit: false,
    };
    encode_fast(width, height, layout, bytes)
}

/// Encode RGBA pixels as [`encode_png`] does, without the alpha channel if every pixel is opaque.
/// The picture is the same, in 3 to 15% fewer bytes and about the same time.
///
/// # Errors
/// As [`encode_png`].
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let (pixels, rest) = rgba.as_chunks::<4>();
    if !rest.is_empty() || pixels.iter().any(|pixel| pixel[3] != u8::MAX) {
        return encode_png(width, height, 4, rgba);
    }
    let mut rgb = vec![0; pixels.len() * 3];
    for (rgb, &[red, green, blue, _]) in rgb.as_chunks_mut::<3>().0.iter_mut().zip(pixels) {
        *rgb = [red, green, blue];
    }
    encode_png(width, height, 3, &rgb)
}

/// Encode with run-length compression, the fast setting every caller here wants.
fn encode_fast(width: u32, height: u32, layout: Layout, samples: &[u8]) -> Result<Vec<u8>, String> {
    encode(width, height, layout, samples, Compression::Fast).map_err(|e| e.to_string())
}

fn byte_len(width: u32, height: u32, channels: u8) -> Result<usize, String> {
    (u64::from(width) * u64::from(height))
        .checked_mul(u64::from(channels))
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| "PNG buffer length overflow".to_owned())
}

/// A decoder reading all metadata, within `max_alloc`.
fn open(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Decoder<'_>, String> {
    Decoder::new(
        bytes,
        &Options {
            max_width,
            max_height,
            budget: max_alloc,
            text: true,
            icc_profile: true,
        },
    )
    .map_err(|e| e.to_string())
}

/// Read PNG canvas dimensions without decoding the frame payload.
///
/// # Errors
/// Returns an error if the metadata is malformed or exceeds the allocation limit.
pub fn png_dimensions(bytes: &[u8], max_alloc: u64) -> Result<(u32, u32), String> {
    let header = *open(bytes, u32::MAX, u32::MAX, max_alloc)?.header();
    Ok((header.width, header.height))
}

/// Normalize the image using the same sample layout as the native decode, writing fresh
/// metadata rather than copying input color-space, EXIF, or text chunks. Sixteen-bit
/// samples stay sixteen-bit.
pub(crate) fn transcode_native_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Vec<u8>, crate::TranscodeError> {
    let decoder = open(bytes, max_width, max_height, max_alloc)?;
    let Header { width, height, .. } = *decoder.header();
    let layout = decoder.layout();
    let samples = read_frame(&decoder, max_alloc, 0, || false)?;
    encode_fast(width, height, layout, &samples).map_err(crate::TranscodeError::Encode)
}

/// Decode into a buffer with room for at least `min_capacity` bytes, all within `max_alloc`.
fn read_frame(
    decoder: &Decoder<'_>,
    max_alloc: u64,
    min_capacity: usize,
    cancelled: impl FnMut() -> bool,
) -> Result<Vec<u8>, String> {
    let len = decoder.output_len().ok_or("PNG buffer length overflow")?;
    let capacity = min_capacity.max(len);
    if u64::try_from(capacity).map_err(|e| e.to_string())? > max_alloc {
        return Err("PNG buffer exceeds allocation limit".to_owned());
    }
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(capacity)
        .map_err(|e| e.to_string())?;
    samples.resize(len, 0);
    decoder
        .decode_into(&mut samples, cancelled)
        .map_err(|e| e.to_string())?;
    Ok(samples)
}

/// Whether a PNG that failed to decode within these limits is damaged: no other limits, and no
/// free memory, would have made it an image. A PNG that is too large is not damaged.
#[must_use]
pub fn is_damaged_png(bytes: &[u8], max_width: u32, max_height: u32, max_alloc: u64) -> bool {
    let options = Options {
        max_width,
        max_height,
        budget: max_alloc,
        text: true,
        icc_profile: true,
    };
    let decoder = match Decoder::new(bytes, &options) {
        Ok(decoder) => decoder,
        Err(error) => return matches!(error, decode::Error::Format(_)),
    };
    let mut samples = Vec::new();
    let fits = decoder.output_len().is_some_and(|len| {
        len as u64 <= max_alloc && samples.try_reserve_exact(len).is_ok() && {
            samples.resize(len, 0);
            true
        }
    });
    fits && matches!(
        decoder.decode_into(&mut samples, || false),
        Err(decode::Error::Format(_))
    )
}

/// Whether every pixel of the PNG is opaque. One without an alpha channel or a transparent colour
/// is by its header; another is decoded a few rows at a time, down to the first pixel that is
/// not. One that cannot be read within `max_alloc` bytes is not.
#[must_use]
pub fn is_opaque_png(bytes: &[u8], max_alloc: u64) -> bool {
    let Ok(decoder) = open(bytes, u32::MAX, u32::MAX, max_alloc) else {
        return false;
    };
    if matches!(decoder.layout().color, ColorType::Gray | ColorType::Rgb) {
        return true;
    }
    let size = (decoder.header().width, decoder.header().height);
    let Some(row) = usize::try_from(size.0)
        .ok()
        .and_then(|width| width.checked_mul(4))
    else {
        return false;
    };
    let mut strip = Vec::new();
    let rows = (64 * 1024 / row).max(1);
    if strip.try_reserve_exact(row * rows).is_err() {
        return false;
    }
    strip.resize(row * rows, 0);
    let opaque = std::cell::Cell::new(true);
    decode_png_strips(
        bytes,
        size,
        max_alloc,
        &mut strip,
        || !opaque.get(),
        |_, rows| opaque.set(opaque.get() && opaque_rgba(rows)),
    )
    .is_ok()
        && opaque.get()
}

/// Whether every one of these RGBA pixels is opaque.
#[must_use]
pub fn opaque_rgba(rgba: &[u8]) -> bool {
    // A block at a time without a branch per pixel, which the compiler can do many of at once.
    rgba.chunks(4096).all(|block| {
        let pixels = block.as_chunks::<4>().0.iter();
        pixels.fold(255, |all, pixel| all & pixel[3]) == 255
    })
}

/// Decode the PNG, verifying the exact canvas dimensions without expanding the native
/// samples to an unnecessary RGBA buffer.
///
/// # Errors
/// Returns an error for invalid data, mismatched dimensions, or exceeded limits.
pub fn validate_png(bytes: &[u8], width: u32, height: u32, max_alloc: u64) -> Result<(), String> {
    let decoder = open(bytes, width, height, max_alloc)?;
    let header = decoder.header();
    if (header.width, header.height) != (width, height) {
        return Err("image dimensions mismatch".to_owned());
    }
    read_frame(&decoder, max_alloc, 0, || false).map(drop)
}

/// Decode a PNG to straight RGBA8 a strip of rows at a time, top to bottom: `strip` is filled
/// with as many rows as fit (at least one) and given to `each` with the number of its first row,
/// the last strip with those left. The image is never in memory whole, but for interlaced and
/// sixteen-bit ones. The pixels are those of [`crate::decode`], within the same limits.
///
/// # Errors
/// Those of [`crate::decode_cancellable`], and one when no row fits `strip`. Strips before the
/// failure have been given out by then.
pub fn decode_png_strips(
    bytes: &[u8],
    (max_width, max_height): (u32, u32),
    max_alloc: u64,
    strip: &mut [u8],
    cancelled: impl FnMut() -> bool,
    mut each: impl FnMut(u32, &mut [u8]),
) -> Result<(), String> {
    let decoder = open(bytes, max_width, max_height, max_alloc)?;
    let header = *decoder.header();
    if !header.interlaced && !decoder.layout().sixteen_bit {
        // Refuse what a whole decode would.
        let native = decoder.output_len().ok_or("PNG buffer length overflow")?;
        let len = byte_len(header.width, header.height, 4)?;
        if u64::try_from(native.max(len)).map_err(|e| e.to_string())? > max_alloc {
            return Err("PNG buffer exceeds allocation limit".to_owned());
        }
        return decoder
            .decode_rgba8_strips(strip, cancelled, each)
            .map_err(|e| e.to_string());
    }
    let stride = header.width as usize * 4;
    let fit = strip.len() / stride;
    if fit == 0 {
        return Err("no room for a row of the PNG".to_owned());
    }
    let mut raster = decode_png(bytes, max_width, max_height, max_alloc, cancelled)?;
    for (index, rows) in raster.rgba.chunks_mut(fit * stride).enumerate() {
        each((index * fit) as u32, rows);
    }
    Ok(())
}

/// Decode only the pixels of `region` of a PNG to straight RGBA8: those of [`crate::decode`], but
/// memory is taken for the region and a few rows, whatever size the image says it has. `max_alloc`
/// bounds each of the two.
///
/// The time grows with the image down to the region's last row (all of an interlaced one), so
/// bound the image's size first when the file is not trusted.
///
/// # Errors
/// Returns an error for invalid data, a region outside the image, or exceeded limits.
pub fn decode_png_region(bytes: &[u8], region: Region, max_alloc: u64) -> Result<Vec<u8>, String> {
    let options = Options {
        max_width: u32::MAX,
        max_height: u32::MAX,
        budget: max_alloc,
        text: false,
        icc_profile: false,
    };
    let decoder = Decoder::new(bytes, &options).map_err(|e| e.to_string())?;
    let len = byte_len(region.width, region.height, 4)?;
    if u64::try_from(len).map_err(|e| e.to_string())? > max_alloc {
        return Err("PNG region exceeds allocation limit".to_owned());
    }
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(len).map_err(|e| e.to_string())?;
    rgba.resize(len, 0);
    decoder
        .decode_rgba8_region(region, &mut rgba, || false)
        .map_err(|e| e.to_string())?;
    Ok(rgba)
}

pub(crate) fn decode_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
    cancelled: impl FnMut() -> bool,
) -> Result<Raster, String> {
    let decoder = open(bytes, max_width, max_height, max_alloc)?;
    let Header { width, height, .. } = *decoder.header();
    let layout = decoder.layout();
    let len = byte_len(width, height, 4)?;
    if !layout.sixteen_bit {
        // The native samples' size is what an expanding decode would have allocated.
        let native = decoder.output_len().ok_or("PNG buffer length overflow")?;
        if u64::try_from(native.max(len)).map_err(|e| e.to_string())? > max_alloc {
            return Err("PNG buffer exceeds allocation limit".to_owned());
        }
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(len).map_err(|e| e.to_string())?;
        rgba.resize(len, 0);
        decoder
            .decode_rgba8_into(&mut rgba, cancelled)
            .map_err(|e| e.to_string())?;
        return Ok(Raster {
            width,
            height,
            rgba,
        });
    }
    let channels = layout.color.channels();
    let mut rgba = read_frame(&decoder, max_alloc, len, cancelled)?;
    // PNG samples are big-endian. Round to the nearest eight-bit sample, including alpha,
    // compacting forward before expanding to four channels.
    let sample_count = rgba.len() / 2;
    for i in 0..sample_count {
        rgba[i] = decode::nearest_8_bit([rgba[2 * i], rgba[2 * i + 1]]);
    }
    rgba.truncate(sample_count);
    if layout.color != ColorType::Rgba {
        rgba.resize(len, 0);
        // Work backwards so the expanded pixel cannot overwrite unread samples.
        for i in (0..len / 4).rev() {
            let p = i * channels;
            let gray = rgba[p];
            let pixel = match layout.color {
                ColorType::Gray => [gray, gray, gray, 255],
                ColorType::GrayAlpha => [gray, gray, gray, rgba[p + 1]],
                ColorType::Rgb => [rgba[p], rgba[p + 1], rgba[p + 2], 255],
                _ => return Err("unsupported expanded PNG color type".into()),
            };
            rgba[4 * i..4 * i + 4].copy_from_slice(&pixel);
        }
    }
    Ok(Raster {
        width,
        height,
        rgba,
    })
}
