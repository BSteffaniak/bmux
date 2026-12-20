//! Bounded cell-geometry clipping for decoded pane image fragments.
use crate::model::{ImagePayload, PixelBuffer, PixelFormat};
use bmux_tui::geometry::Rect;

/// Incremental RGBA PNG encoding. Each compression/filter input is at most one
/// validated row (16 KiB); cancellation is checked between rows and before
/// finalization. Native PNG passthrough never calls this function.
#[cfg(any(feature = "kitty", feature = "iterm2"))]
pub(crate) fn encode_rgba_png_cancellable(
    pixels: &PixelBuffer,
    mut cancelled: impl FnMut() -> bool,
) -> std::io::Result<Vec<u8>> {
    use std::io::Write;
    let interrupted =
        || std::io::Error::new(std::io::ErrorKind::Interrupted, "PNG encoding cancelled");
    if cancelled() {
        return Err(interrupted());
    }
    if pixels.format != PixelFormat::Rgba8
        || pixels.width == 0
        || pixels.height == 0
        || pixels.width > 4096
        || pixels.height > 4096
        || pixels.data.len() != pixels.width as usize * pixels.height as usize * 4
    {
        return Err(std::io::Error::other("invalid RGBA PNG dimensions"));
    }
    // A shared callback permits the output sink to reject publication during
    // explicit finalization and the codec's Drop finalization paths as well.
    let callback = std::cell::RefCell::new(&mut cancelled);
    struct Sink<'a, F> {
        bytes: &'a mut Vec<u8>,
        cancelled: &'a std::cell::RefCell<F>,
    }
    impl<F: FnMut() -> bool> Write for Sink<'_, F> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if (self.cancelled.borrow_mut())() {
                return Err(std::io::Error::other("PNG output cancelled"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if (self.cancelled.borrow_mut())() {
                Err(std::io::Error::other("PNG flush cancelled"))
            } else {
                Ok(())
            }
        }
    }
    let mut bytes = Vec::new();
    {
        let sink = Sink {
            bytes: &mut bytes,
            cancelled: &callback,
        };
        let mut encoder = png::Encoder::new(sink, pixels.width, pixels.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        // Fast selects the locked fdeflate streaming backend. Feed at most one
        // row per call; output chunks are capped at 16 KiB. Finalization retains
        // compressor state (not the whole raster). Cancellation on the sink also
        // prevents trailer/IDAT publication during drop.
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::Filter::Adaptive);
        let mut writer = encoder.write_header().map_err(std::io::Error::other)?;
        let mut stream = writer
            .stream_writer_with_size(16 * 1024)
            .map_err(std::io::Error::other)?;
        for row in pixels.data.chunks_exact(pixels.width as usize * 4) {
            if (callback.borrow_mut())() {
                return Err(interrupted());
            }
            stream.write_all(row)?;
        }
        if (callback.borrow_mut())() {
            return Err(interrupted());
        }
        stream.finish().map_err(std::io::Error::other)?;
        writer.finish().map_err(std::io::Error::other)?;
    }
    Ok(bytes)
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
            assert!(steps >= stop);
            assert!(matches!(
                error.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::Other
            ));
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
        return crate::codec::sixel::decode(raw)
            .ok_or_else(|| std::io::Error::other("invalid sixel image"));
    }
    #[cfg(feature = "iterm2")]
    if image.protocol == crate::model::ImageProtocol::ITerm2 {
        let (_, png) = crate::codec::iterm2::parse_body(raw)
            .ok_or_else(|| std::io::Error::other("invalid iTerm2 payload"))?;
        return decode_png(&png);
    }
    decode_png(raw)
}

fn decode_png(data: &[u8]) -> std::io::Result<PixelBuffer> {
    let decoded =
        bmux_raster::decode(data, 4096, 4096, 64 * 1024 * 1024).map_err(std::io::Error::other)?;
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
