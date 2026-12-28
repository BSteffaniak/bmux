//! Bounded cell-geometry clipping for decoded pane image fragments.
use crate::model::{ImagePayload, ImagePixelSize, PixelBuffer, PixelFormat};
#[cfg(any(feature = "kitty", feature = "iterm2"))]
use bmux_raster::png::{ColorType, Compression, Layout, RowEncoder};
use bmux_tui::geometry::Rect;

/// Incremental RGBA PNG encoding. Each compression/filter input is at most one
/// validated row (16 KiB); cancellation is checked before each row, before
/// finalization (which compresses at most the encoder's held-back block, not the
/// raster) and before the PNG is returned. Native PNG passthrough never calls
/// this function.
#[cfg(any(feature = "kitty", feature = "iterm2"))]
pub(crate) fn encode_rgba_png_cancellable(
    pixels: &PixelBuffer,
    mut cancelled: impl FnMut() -> bool,
) -> std::io::Result<Vec<u8>> {
    let mut check = || {
        if cancelled() {
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "PNG encoding cancelled",
            ))
        } else {
            Ok(())
        }
    };
    check()?;
    if pixels.format != PixelFormat::Rgba8
        || pixels.width == 0
        || pixels.height == 0
        || pixels.width > 4096
        || pixels.height > 4096
        || pixels.data.len() != pixels.width as usize * pixels.height as usize * 4
    {
        return Err(std::io::Error::other("invalid RGBA PNG dimensions"));
    }
    let mut bytes = Vec::new();
    let mut encoder = rgba_png_encoder(pixels, Compression::Fast, &mut bytes)?;
    for row in pixels.data.chunks_exact(pixels.width as usize * 4) {
        check()?;
        encoder
            .write_row(row, &mut bytes)
            .map_err(std::io::Error::other)?;
    }
    check()?;
    encoder.finish(&mut bytes).map_err(std::io::Error::other)?;
    check()?;
    Ok(bytes)
}

/// Encode `pixels` as a PNG smaller than their own `data`, or give up as soon as the
/// image data written reaches that size: incompressible input holds at most one
/// output chunk and the encoder's block beyond it.
#[cfg(feature = "kitty")]
pub(crate) fn encode_rgba_png_smaller(
    pixels: &PixelBuffer,
    compression: Compression,
) -> Option<Vec<u8>> {
    let limit = pixels.data.len();
    let mut bytes = Vec::new();
    let mut encoder = rgba_png_encoder(pixels, compression, &mut bytes).ok()?;
    for row in pixels.data.chunks_exact(pixels.width as usize * 4) {
        encoder.write_row(row, &mut bytes).ok()?;
        if bytes.len() >= limit {
            return None;
        }
    }
    encoder.finish(&mut bytes).ok()?;
    (bytes.len() < limit).then_some(bytes)
}

/// An encoder of eight-bit RGBA rows whose output leaves in chunks of at most 16 KiB.
#[cfg(any(feature = "kitty", feature = "iterm2"))]
fn rgba_png_encoder(
    pixels: &PixelBuffer,
    compression: Compression,
    out: &mut Vec<u8>,
) -> std::io::Result<RowEncoder> {
    let layout = Layout {
        color: ColorType::Rgba,
        sixteen_bit: false,
    };
    RowEncoder::new(
        pixels.width,
        pixels.height,
        layout,
        compression,
        16 * 1024,
        out,
    )
    .map_err(std::io::Error::other)
}

#[cfg(all(test, any(feature = "kitty", feature = "iterm2")))]
mod png_cancellation_tests {
    use super::*;

    /// A 3x1 eight-bit indexed PNG with a three-entry palette and partial transparency.
    fn indexed_png() -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut chunk = |kind: &[u8; 4], data: &[u8]| {
            png.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let mut body = kind.to_vec();
            body.extend_from_slice(data);
            png.extend_from_slice(&body);
            png.extend_from_slice(&switchy_deflate::checksum::crc32(&body).to_be_bytes());
        };
        chunk(b"IHDR", &[0, 0, 0, 3, 0, 0, 0, 1, 8, 3, 0, 0, 0]);
        chunk(b"PLTE", &[255, 0, 0, 0, 255, 0, 0, 0, 255]);
        chunk(b"tRNS", &[0, 127, 255]);
        let image_data = switchy_deflate::compress(
            switchy_deflate::Format::Zlib,
            switchy_deflate::Level::Balanced,
            &[0, 0, 1, 2],
        );
        chunk(b"IDAT", &image_data);
        chunk(b"IEND", &[]);
        png
    }

    #[test]
    fn incremental_decode_matches_pixels_and_stops_during_rows() {
        let pixels = PixelBuffer {
            width: 19,
            height: 23,
            format: PixelFormat::Rgba8,
            data: (0..19 * 23 * 4).map(|i| (i % 251) as u8).collect(),
        };
        let png = encode_rgba_png_cancellable(&pixels, || false).unwrap();
        let mut count = 0;
        let actual = decode_png_cancellable(&png, 64 * 1024 * 1024, || {
            count += 1;
            false
        })
        .unwrap();
        assert_eq!(
            actual.data,
            bmux_raster::decode(&png, 4096, 4096, 64 * 1024 * 1024)
                .unwrap()
                .rgba
        );
        for stop in [1, 2, 3, 12, count] {
            let mut steps = 0;
            let error = decode_png_cancellable(&png, 64 * 1024 * 1024, || {
                steps += 1;
                steps >= stop
            })
            .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
            assert!(steps >= stop && steps <= stop + 1);
        }
        assert!(decode_png_cancellable(&png, 8, || false).is_err());
    }

    #[test]
    fn incremental_decode_adam7_palette_grayscale_and_sixteen_bit_match_image() {
        let adam7 = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 3, 0, 0, 0, 3,
            8, 6, 0, 0, 1, 33, 47, 133, 41, 0, 0, 0, 51, 73, 68, 65, 84, 120, 156, 99, 96, 96, 96,
            248, 207, 208, 199, 16, 119, 151, 129, 97, 89, 220, 203, 190, 101, 123, 142, 51, 184,
            51, 232, 191, 99, 112, 95, 214, 123, 131, 129, 33, 88, 255, 139, 123, 112, 220, 227,
            190, 224, 222, 75, 0, 60, 70, 16, 180, 196, 96, 195, 191, 0, 0, 0, 0, 73, 69, 78, 68,
            174, 66, 96, 130,
        ];
        let mut cases = vec![adam7.to_vec()];
        let layouts = |color, sixteen_bit| bmux_raster::png::Layout { color, sixteen_bit };
        for (layout, data) in [
            (
                layouts(bmux_raster::png::ColorType::Gray, false),
                vec![0, 127, 255],
            ),
            (
                layouts(bmux_raster::png::ColorType::GrayAlpha, false),
                vec![0, 255, 127, 83, 255, 0],
            ),
            (
                layouts(bmux_raster::png::ColorType::Rgb, true),
                vec![
                    0, 0, 0, 128, 255, 255, 128, 0, 1, 0, 127, 255, 13, 17, 211, 91, 42, 198,
                ],
            ),
        ] {
            cases.push(
                bmux_raster::png::encode(3, 1, layout, &data, bmux_raster::png::Compression::Fast)
                    .unwrap(),
            );
        }
        cases.push(indexed_png());
        for bytes in cases {
            let actual = decode_png_cancellable(&bytes, 64 * 1024 * 1024, || false).unwrap();
            assert_eq!(
                actual.data,
                bmux_raster::decode(&bytes, 4096, 4096, 64 * 1024 * 1024)
                    .unwrap()
                    .rgba
            );
        }
    }

    #[test]
    fn incremental_png_matches_pixels_and_cancels_at_each_row_boundary() {
        let pixels = PixelBuffer {
            width: 31,
            height: 17,
            format: PixelFormat::Rgba8,
            data: (0..31 * 17 * 4).map(|i| (i % 251) as u8).collect(),
        };
        let mut checks = 0;
        let bytes = encode_rgba_png_cancellable(&pixels, || {
            checks += 1;
            false
        })
        .unwrap();
        let decoded = bmux_raster::decode(&bytes, 4096, 4096, 64 * 1024 * 1024).unwrap();
        assert_eq!(&decoded.rgba, &pixels.data);
        assert!(checks >= pixels.height as usize + 2);
        for stop in 1..=checks {
            let mut steps = 0;
            let error = encode_rgba_png_cancellable(&pixels, || {
                steps += 1;
                steps >= stop
            })
            .unwrap_err();
            assert_eq!(steps, stop);
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        }
    }
}

pub(super) fn subtract(rect: Rect, cover: Rect) -> Vec<Rect> {
    let hit = rect.intersection(cover);
    if hit.is_empty() {
        return vec![rect];
    }
    [
        Rect::new(rect.x, rect.y, rect.width, hit.y - rect.y),
        Rect::new(
            rect.x,
            hit.bottom(),
            rect.width,
            rect.bottom() - hit.bottom(),
        ),
        Rect::new(rect.x, hit.y, hit.x - rect.x, hit.height),
        Rect::new(hit.right(), hit.y, rect.right() - hit.right(), hit.height),
    ]
    .into_iter()
    .filter(|rect| !rect.is_empty())
    .collect()
}

/// Cut `payload` to the part of `destination` that is `visible`, and its size then.
pub(crate) fn crop_to_visible(
    payload: &mut ImagePayload,
    destination: bmux_tui::geometry::Rect,
    visible: bmux_tui::geometry::Rect,
) -> ImagePixelSize {
    let Some(pixels) = payload.pixels.as_mut() else {
        return ImagePixelSize {
            width: 0,
            height: 0,
        };
    };
    let source_x = proportional_pixels_floor(
        pixels.width,
        visible.x.saturating_sub(destination.x),
        destination.width,
    );
    let source_y = proportional_pixels_floor(
        pixels.height,
        visible.y.saturating_sub(destination.y),
        destination.height,
    );
    let source_end_x = proportional_pixels(
        pixels.width,
        visible.right().saturating_sub(destination.x),
        destination.width,
    );
    let source_end_y = proportional_pixels(
        pixels.height,
        visible.bottom().saturating_sub(destination.y),
        destination.height,
    );
    let cropped_width = source_end_x.saturating_sub(source_x);
    let cropped_height = source_end_y.saturating_sub(source_y);
    if cropped_width == pixels.width && cropped_height == pixels.height {
        return ImagePixelSize {
            width: pixels.width,
            height: pixels.height,
        };
    }
    payload.raw = None;
    let bytes_per_pixel = match pixels.format {
        PixelFormat::Rgb8 => 3,
        PixelFormat::Rgba8 => 4,
        PixelFormat::Png => {
            return ImagePixelSize {
                width: 0,
                height: 0,
            };
        }
    };
    let row_bytes = usize::try_from(pixels.width)
        .unwrap_or(usize::MAX)
        .saturating_mul(bytes_per_pixel);
    let cropped_row_bytes = usize::try_from(cropped_width)
        .unwrap_or(usize::MAX)
        .saturating_mul(bytes_per_pixel);
    let mut data = Vec::with_capacity(
        cropped_row_bytes.saturating_mul(usize::try_from(cropped_height).unwrap_or(usize::MAX)),
    );
    for row in pixels
        .data
        .chunks(row_bytes)
        .skip(usize::try_from(source_y).unwrap_or(usize::MAX))
        .take(usize::try_from(cropped_height).unwrap_or(usize::MAX))
    {
        let start = usize::try_from(source_x)
            .unwrap_or(usize::MAX)
            .saturating_mul(bytes_per_pixel)
            .min(row.len());
        let end = start.saturating_add(cropped_row_bytes).min(row.len());
        data.extend_from_slice(&row[start..end]);
    }
    pixels.width = cropped_width;
    pixels.height = cropped_height;
    pixels.data = data;
    ImagePixelSize {
        width: cropped_width,
        height: cropped_height,
    }
}

fn proportional_pixels_floor(pixels: u32, cells: u16, destination_cells: u16) -> u32 {
    if destination_cells == 0 {
        return 0;
    }
    pixels
        .saturating_mul(u32::from(cells))
        .checked_div(u32::from(destination_cells))
        .unwrap_or(0)
        .min(pixels)
}

fn proportional_pixels(pixels: u32, visible_cells: u16, destination_cells: u16) -> u32 {
    if destination_cells == 0 {
        return 0;
    }
    pixels
        .saturating_mul(u32::from(visible_cells))
        .div_ceil(u32::from(destination_cells))
        .min(pixels)
}

/// The pixels of an image's payload. The error's kind is [`std::io::ErrorKind::InvalidData`] only
/// when the payload is damaged, not when a limit or free memory was too small for it.
pub(crate) fn decoded(image: &crate::model::PaneImage) -> std::io::Result<PixelBuffer> {
    if image.payload.pixels.is_some() {
        return pixels(&image.payload);
    }
    let raw = image
        .payload
        .raw
        .as_deref()
        .ok_or_else(|| std::io::Error::other("image has no payload"))?;
    if raw.len() > 64 * 1024 * 1024 {
        return Err(std::io::Error::other("image payload exceeds decode budget"));
    }
    #[cfg(feature = "sixel")]
    if image.protocol == crate::model::ImageProtocol::Sixel {
        let size = crate::codec::sixel::estimate_pixel_size(raw);
        if u64::from(size.width) * u64::from(size.height) > 16 * 1024 * 1024 {
            return Err(std::io::Error::other(
                "sixel dimensions exceed decode budget",
            ));
        }
        return crate::codec::sixel::decode(raw).ok_or_else(|| damaged("invalid sixel image"));
    }
    #[cfg(feature = "iterm2")]
    if image.protocol == crate::model::ImageProtocol::ITerm2 {
        let (_, png) = crate::codec::iterm2::parse_body(raw)
            .ok_or_else(|| damaged("invalid iTerm2 payload"))?;
        return decode_png(&png);
    }
    decode_png(raw)
}

fn damaged(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.into())
}

fn decode_png(data: &[u8]) -> std::io::Result<PixelBuffer> {
    const SIDE: u32 = 4096;
    const BYTES: u64 = 64 * 1024 * 1024;
    let decoded = bmux_raster::decode(data, SIDE, SIDE, BYTES).map_err(|error| {
        if data.starts_with(b"\x89PNG\r\n\x1a\n")
            && bmux_raster::is_damaged_png(data, SIDE, SIDE, BYTES)
        {
            damaged(error)
        } else {
            std::io::Error::other(error)
        }
    })?;
    Ok(PixelBuffer {
        width: decoded.width,
        height: decoded.height,
        format: PixelFormat::Rgba8,
        data: decoded.rgba,
    })
}

pub(super) fn pixels(payload: &ImagePayload) -> std::io::Result<PixelBuffer> {
    let pixels = payload.pixels.as_ref().ok_or_else(|| {
        std::io::Error::other(
            "clipped pane images require decoded pixels; raw passthrough cannot preserve occlusion",
        )
    })?;
    if pixels.format == PixelFormat::Png {
        return decode_png(&pixels.data);
    }
    let channels = if pixels.format == PixelFormat::Rgb8 {
        3
    } else {
        4
    };
    let expected = usize::try_from(pixels.width)
        .ok()
        .and_then(|width| {
            usize::try_from(pixels.height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|count| count.checked_mul(channels));
    if expected != Some(pixels.data.len()) || pixels.data.len() > 64 * 1024 * 1024 {
        return Err(std::io::Error::other("invalid or oversized decoded image"));
    }
    Ok(pixels.clone())
}

/// Decode PNG rows (palettes, low bit depths and transparency expanded, interlacing
/// undone) to RGBA8, polling for cancellation before each row. Metadata allocations are
/// limited as well as dimensions before raster allocation; textual metadata and color
/// profiles are skipped unread.
pub(crate) fn decode_png_cancellable(
    data: &[u8],
    max_bytes: usize,
    mut cancelled: impl FnMut() -> bool,
) -> std::io::Result<PixelBuffer> {
    use bmux_raster::png::{Decoder, Error, Options};
    let interrupted =
        || std::io::Error::new(std::io::ErrorKind::Interrupted, "PNG decoding cancelled");
    let failed = |error: Error| match error {
        Error::Cancelled => interrupted(),
        error => std::io::Error::other(error),
    };
    if cancelled() {
        return Err(interrupted());
    }
    if data.len() > max_bytes {
        return Err(std::io::Error::other("PNG input exceeds budget"));
    }
    let options = Options {
        max_width: u32::MAX,
        max_height: u32::MAX,
        budget: max_bytes as u64,
        text: false,
        icc_profile: false,
    };
    let decoder = Decoder::new(data, &options).map_err(failed)?;
    if cancelled() {
        return Err(interrupted());
    }
    let (width, height) = (decoder.header().width, decoder.header().height);
    let length = decoder
        .output_len()
        .ok_or_else(|| std::io::Error::other("PNG size overflow"))?;
    if width == 0
        || height == 0
        || width > 4096
        || height > 4096
        || length > max_bytes
        || u64::from(width) * u64::from(height) * 4 > max_bytes as u64
    {
        return Err(std::io::Error::other("PNG dimensions exceed budget"));
    }
    let mut rgba = vec![0; width as usize * height as usize * 4];
    if decoder.layout().sixteen_bit {
        let mut samples = vec![0; length];
        decoder
            .decode_into(&mut samples, &mut cancelled)
            .map_err(failed)?;
        // A full-range sixteen-bit sample rounds to the nearest eight-bit one.
        let narrow =
            |pair: &[u8]| ((u32::from(u16::from_be_bytes([pair[0], pair[1]])) + 128) / 257) as u8;
        let channels = decoder.layout().color.channels();
        for (from, to) in samples
            .chunks_exact(2 * channels)
            .zip(rgba.as_chunks_mut::<4>().0)
        {
            let first = narrow(&from[..2]);
            let channel = |c: usize| narrow(&from[2 * c..2 * c + 2]);
            *to = match channels {
                1 => [first, first, first, 255],
                2 => [first, first, first, channel(1)],
                3 => [first, channel(1), channel(2), 255],
                _ => [first, channel(1), channel(2), channel(3)],
            };
        }
    } else {
        decoder
            .decode_rgba8_into(&mut rgba, &mut cancelled)
            .map_err(failed)?;
    }
    Ok(PixelBuffer {
        width,
        height,
        format: PixelFormat::Rgba8,
        data: rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragments_exclude_overlay_and_preserve_uncovered_area() {
        let fragments = subtract(Rect::new(0, 0, 10, 10), Rect::new(2, 2, 4, 4));
        assert_eq!(fragments.len(), 4);
        assert_eq!(
            fragments
                .iter()
                .map(|r| u32::from(r.width) * u32::from(r.height))
                .sum::<u32>(),
            84
        );
        assert!(
            fragments
                .iter()
                .all(|r| r.intersection(Rect::new(2, 2, 4, 4)).is_empty())
        );
    }
}
