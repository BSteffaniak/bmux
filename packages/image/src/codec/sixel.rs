//! Sixel codec — parse and emit sixel image data.
//!
//! Sixel is a DCS-based protocol: `ESC P q <parameters> <sixel-data> ESC \`
//!
//! Each row of sixel data encodes a 6-pixel-tall band.  Colors are defined
//! with `#` directives.  The data consists of characters in the range
//! `0x3F`..`0x7E`, each representing a 6-bit column of pixels.

mod adaptive;

use std::io::Write as _;

use crate::model::{ImagePixelSize, PixelBuffer, PixelFormat};

pub use adaptive::{SixelPalette, encode_adaptive, encode_with};

/// Estimate the pixel dimensions of a sixel image from its raw body data
/// (the bytes between `ESC P q` and `ESC \`).
///
/// This does a fast scan without fully decoding the image. An image that does not declare its
/// size is as high as its lowest pixel set, as in xterm: encoders end the last band with a
/// newline too, and no row follows it.
pub fn estimate_pixel_size(data: &[u8]) -> ImagePixelSize {
    let mut max_x: u32 = 0;
    let mut current_x: u32 = 0;
    let mut band: u32 = 0;
    let mut height: u32 = 0;
    let bottom = |band: u32, sixel: u8| match sixel - 0x3F {
        0 => 0,
        bits => band
            .saturating_mul(6)
            .saturating_add(u8::BITS - bits.leading_zeros()),
    };

    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        match b {
            // Sixel data characters: 0x3F ('?') through 0x7E ('~')
            // Each represents one column of 6 vertical pixels.
            0x3F..=0x7E => {
                height = height.max(bottom(band, b));
                current_x = current_x.saturating_add(1);
                if current_x > max_x {
                    max_x = current_x;
                }
            }
            // '$' = Graphics Carriage Return (return to column 0, same band)
            b'$' => {
                current_x = 0;
            }
            // '-' = Graphics New Line (next 6-pixel band)
            b'-' => {
                current_x = 0;
                band = band.saturating_add(1);
            }
            // '!' = Repeat introducer: !<count><sixel-char>
            b'!' => {
                // Parse the repeat count.
                let mut count: u32 = 0;
                i += 1;
                while i < data.len() && data[i].is_ascii_digit() {
                    count = count
                        .saturating_mul(10)
                        .saturating_add((data[i] - b'0') as u32);
                    i += 1;
                }
                // The next byte is the sixel character to repeat.
                if i < data.len() && (0x3F..=0x7E).contains(&data[i]) {
                    height = height.max(bottom(band, data[i]));
                    current_x = current_x.saturating_add(count);
                    if current_x > max_x {
                        max_x = current_x;
                    }
                }
                // Don't increment i again — the outer loop will.
            }
            // '#' = Color introducer — skip the color definition parameters.
            b'#' => {
                i += 1;
                while i < data.len() && (data[i].is_ascii_digit() || data[i] == b';') {
                    i += 1;
                }
                continue; // Don't increment i again.
            }
            // '"' = Raster attributes: "Pan;Pad;Ph;Pv
            // Ph = pixel width, Pv = pixel height (optional hints).
            b'"' => {
                let start = i + 1;
                i += 1;
                while i < data.len() && (data[i].is_ascii_digit() || data[i] == b';') {
                    i += 1;
                }
                // Parse the raster attributes if present.
                let params: Vec<u32> = data[start..i]
                    .split(|&b| b == b';')
                    .filter_map(|s| std::str::from_utf8(s).ok()?.parse().ok())
                    .collect();
                // An empty size says nothing.
                if let [_, _, width, height, ..] = params[..]
                    && width > 0
                    && height > 0
                {
                    return ImagePixelSize { width, height };
                }
                continue;
            }
            _ => {
                // Skip unknown bytes.
            }
        }
        i += 1;
    }

    ImagePixelSize {
        width: max_x,
        height: height.max(1),
    }
}

/// The most pixels an image may have to be decoded: 64 MiB as RGBA.
const MAX_DECODED_PIXELS: usize = 16 * 1024 * 1024;

/// How often repeated sixels may paint each pixel, on average. Encoders paint a pixel once, or
/// twice over a background.
const MAX_PAINTS_PER_PIXEL: usize = 8;

/// The colors of a VT340's 16 registers, in percent. Higher registers start with the same ones.
const VT340_PALETTE: [[u32; 3]; 16] = [
    [0, 0, 0],
    [20, 20, 80],
    [80, 13, 13],
    [20, 80, 20],
    [80, 20, 80],
    [20, 80, 80],
    [80, 80, 20],
    [53, 53, 53],
    [26, 26, 26],
    [33, 33, 60],
    [60, 26, 26],
    [33, 60, 33],
    [60, 33, 60],
    [33, 60, 60],
    [60, 60, 33],
    [80, 80, 80],
];

/// Whether an image of `size` can be decoded: neither empty nor too large.
pub(crate) const fn decodable(size: ImagePixelSize) -> bool {
    let pixels = size.width as u64 * size.height as u64;
    pixels > 0 && pixels <= MAX_DECODED_PIXELS as u64
}

/// Decode sixel image data to an RGBA pixel buffer.
///
/// The work is bounded by the length of `data` and the size of the image, whatever the repeat
/// counts say: an image that keeps painting over itself with repeats is shown as it was when it
/// had painted eight times its size.
///
/// Returns `None` if the image is empty or larger than 16 Mi pixels.
pub fn decode(data: &[u8]) -> Option<PixelBuffer> {
    let size = estimate_pixel_size(data);
    let mut canvas = SixelCanvas::new(size)?;

    // Color palette (up to 256 entries).
    let mut palette: [[u8; 4]; 256] =
        std::array::from_fn(|i| rgb_color(VT340_PALETTE[i % VT340_PALETTE.len()]));
    let mut current_color: usize = 0;
    let mut x: usize = 0;
    let mut band: usize = 0;

    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        match b {
            // Sixel data characters
            0x3F..=0x7E => {
                if !canvas.paint(x, 1, band, b - 0x3F, palette[current_color]) {
                    break;
                }
                x = x.saturating_add(1);
            }
            b'$' => x = 0,
            b'-' => {
                x = 0;
                band += 1;
            }
            b'!' => {
                // Repeat
                let mut count: usize = 0;
                i += 1;
                while i < data.len() && data[i].is_ascii_digit() {
                    count = count
                        .saturating_mul(10)
                        .saturating_add((data[i] - b'0') as usize);
                    i += 1;
                }
                if i < data.len() && (0x3F..=0x7E).contains(&data[i]) {
                    if !canvas.paint(x, count, band, data[i] - 0x3F, palette[current_color]) {
                        break;
                    }
                    x = x.saturating_add(count);
                }
            }
            b'#' => {
                // Color definition or selection
                i += 1;
                let start = i;
                while i < data.len() && (data[i].is_ascii_digit() || data[i] == b';') {
                    i += 1;
                }
                let params: Vec<u32> = data[start..i]
                    .split(|&b| b == b';')
                    .filter_map(|s| std::str::from_utf8(s).ok()?.parse().ok())
                    .collect();

                match params[..] {
                    // Color selection: #<index>
                    [index] => current_color = index as usize % 256,
                    // HLS definition: #<index>;1;<hue>;<lightness>;<saturation>
                    [index, 1, hue, lightness, saturation, ..] => {
                        current_color = index as usize % 256;
                        palette[current_color] = hls_color(hue, lightness, saturation);
                    }
                    // RGB definition, in percent: #<index>;2;<red>;<green>;<blue>
                    [index, 2, red, green, blue, ..] => {
                        current_color = index as usize % 256;
                        palette[current_color] = rgb_color([red, green, blue]);
                    }
                    _ => {}
                }
                continue;
            }
            b'"' => {
                // Raster attributes — skip.
                i += 1;
                while i < data.len() && (data[i].is_ascii_digit() || data[i] == b';') {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }

    Some(PixelBuffer {
        width: size.width,
        height: size.height,
        format: PixelFormat::Rgba8,
        data: canvas.pixels,
    })
}

/// The opaque color of red, green and blue in percent.
fn rgb_color(percent: [u32; 3]) -> [u8; 4] {
    let [r, g, b] = percent.map(|value| (value.min(100) * 255 / 100) as u8);
    [r, g, b, 255]
}

/// The opaque color of a DEC hue in degrees (blue is 0, red 120, green 240) and a lightness and
/// saturation in percent.
fn hls_color(hue: u32, lightness: u32, saturation: u32) -> [u8; 4] {
    let (lightness, saturation) = (lightness.min(100), saturation.min(100));
    // The usual hue, with red at 0.
    let hue = (hue % 360 + 240) % 360;

    // In 1/10000.
    let chroma = (100 - (2 * lightness).abs_diff(100)) * saturation;
    let low = lightness * 100 - chroma / 2;
    let rising = low + chroma * (hue % 60) / 60;
    let falling = low + chroma * (60 - hue % 60) / 60;
    let high = low + chroma;

    let [r, g, b] = match hue / 60 {
        0 => [high, rising, low],
        1 => [falling, high, low],
        2 => [low, high, rising],
        3 => [low, falling, high],
        4 => [rising, low, high],
        _ => [high, low, falling],
    }
    .map(|value| ((value * 255 + 5000) / 10000).min(255) as u8);
    [r, g, b, 255]
}

/// The picture a decode paints, and how much more its repeats may paint.
struct SixelCanvas {
    pixels: Vec<u8>, // RGBA
    width: usize,
    height: usize,
    paints_left: usize,
}

impl SixelCanvas {
    /// A transparent canvas, or `None` if `size` is not [`decodable`].
    fn new(size: ImagePixelSize) -> Option<Self> {
        if !decodable(size) {
            return None;
        }
        let width = usize::try_from(size.width).ok()?;
        let height = usize::try_from(size.height).ok()?;
        let count = width * height;
        Some(Self {
            pixels: vec![0; count * 4],
            width,
            height,
            paints_left: count * MAX_PAINTS_PER_PIXEL,
        })
    }

    /// Paint `count` equal sixels (1 pixel wide, 6 pixels tall) from column `x` of `band`, as
    /// far as they are inside the picture. Returns whether the decode may go on: `false`, with
    /// nothing or not all of it painted, once its repeats painted too much.
    fn paint(&mut self, x: usize, count: usize, band: usize, bits: u8, color: [u8; 4]) -> bool {
        let count = count.min(self.width.saturating_sub(x));
        if count == 0 {
            return true;
        }
        for bit in 0..6 {
            let y = band * 6 + bit;
            if y >= self.height {
                break;
            }
            if bits & (1 << bit) != 0 {
                // One paint is paid for by the byte that asked for it.
                let Some(paints_left) = self.paints_left.checked_sub(count - 1) else {
                    return false;
                };
                self.paints_left = paints_left;
                let start = (y * self.width + x) * 4;
                for pixel in self.pixels[start..start + count * 4].as_chunks_mut::<4>().0 {
                    *pixel = color;
                }
            }
        }
        true
    }
}

/// Encode an RGB or RGBA pixel buffer as sixel DCS data (without the ESC P q / ESC \
/// wrapper).
///
/// Uses a fixed 216-color palette (6x6x6 RGB cube): the same bytes for the same pixels as
/// ever, but gradients show bands. [`encode_adaptive`] picks the colors for the picture.
pub fn encode(pixels: &PixelBuffer) -> Option<Vec<u8>> {
    encode_cancellable(pixels, || false).expect("uncancelled Sixel")
}

/// Encode with checkpoints inside band fill, palette and RLE traversal.
///
/// # Errors
/// * Interrupted when cancellation is requested; no partial body is returned.
pub fn encode_cancellable(
    pixels: &PixelBuffer,
    mut cancelled: impl FnMut() -> bool,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut check = || {
        if cancelled() {
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Sixel cancelled",
            ))
        } else {
            Ok(())
        }
    };
    check()?;
    if pixels.width == 0 || pixels.height == 0 || pixels.format == PixelFormat::Png {
        return Ok(None);
    }

    let width = pixels.width as usize;
    let height = pixels.height as usize;
    let bpp = match pixels.format {
        PixelFormat::Rgba8 => 4,
        PixelFormat::Rgb8 => 3,
        PixelFormat::Png => return Ok(None),
    };
    let Some(pixel_count) = width.checked_mul(height) else {
        return Ok(None);
    };
    if pixel_count.checked_mul(bpp).is_none() {
        return Ok(None);
    }

    let mut out = Vec::with_capacity(pixel_count);

    // Raster attributes: Pan=1; Pad=1; Ph=width; Pv=height
    // Formatting straight into `out` (a Vec, which cannot fail to write) allocates nothing.
    let _ = write!(out, "\"1;1;{width};{height}");

    // Build a simple 216-color palette (6x6x6 RGB cube).
    for r in 0..6u8 {
        check()?;
        for g in 0..6u8 {
            for b in 0..6u8 {
                let idx = (r as u16) * 36 + (g as u16) * 6 + (b as u16);
                let rp = (r as u32) * 100 / 5;
                let gp = (g as u32) * 100 / 5;
                let bp = (b as u32) * 100 / 5;
                let _ = write!(out, "#{idx};2;{rp};{gp};{bp}");
            }
        }
    }

    // Encode pixel data in sixel bands (6 rows per band).
    let num_bands = height.div_ceil(6);
    let mut band_data = SixelBand::new();
    for band in 0..num_bands {
        band_data.fill(pixels, band, quantize_color, &mut check)?;
        let mut band_has_output = false;

        // Palette order is part of the established byte representation.
        for color_idx in 0..216 {
            check()?;
            if !band_data.contains(color_idx) {
                continue;
            }
            let columns = &band_data.columns[color_idx];

            // Select color.
            if band_has_output {
                out.push(b'$'); // Carriage return (same band, different color).
            }
            let _ = write!(out, "#{color_idx}");

            // Emit sixel characters with run-length encoding.
            let mut i = 0;
            while i < columns.len() {
                check()?;
                let ch = columns[i];
                let sixel_char = ch + 0x3F;
                // Count consecutive identical characters.
                let mut run = 1;
                while i + run < columns.len() && columns[i + run] == ch {
                    if run % 256 == 0 {
                        check()?;
                    }
                    run += 1;
                }
                if run > 3 {
                    let _ = write!(out, "!{run}");
                    out.push(sixel_char);
                } else {
                    for _ in 0..run {
                        out.push(sixel_char);
                    }
                }
                i += run;
            }

            band_has_output = true;
        }

        // New line (next band), except for the last band.
        if band + 1 < num_bands {
            out.push(b'-');
        }
    }

    Ok(Some(out))
}

/// Quantize once, retaining the established round-to-nearest cube mapping.
fn quantize_color(rgb: [u8; 3]) -> usize {
    let level = |value: u8| usize::from((u16::from(value) + 25) / 51).min(5);
    level(rgb[0]) * 36 + level(rgb[1]) * 6 + level(rgb[2])
}

/// Reusable band-local scratch: at most 216 full-width column buffers.
/// Buffers are allocated only for encountered colors; no image-sized cache is kept.
struct SixelBand {
    columns: [Vec<u8>; 216],
    used: [u64; 4],
}

impl SixelBand {
    fn new() -> Self {
        Self {
            columns: std::array::from_fn(|_| Vec::new()),
            used: [0; 4],
        }
    }

    fn contains(&self, color: usize) -> bool {
        self.used[color / 64] & (1u64 << (color % 64)) != 0
    }

    fn fill(
        &mut self,
        pixels: &PixelBuffer,
        band: usize,
        mut quantize: impl FnMut([u8; 3]) -> usize,
        check: &mut impl FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        for color in 0..216 {
            if self.contains(color) {
                for chunk in self.columns[color].chunks_mut(256) {
                    check()?;
                    chunk.fill(0);
                }
            }
        }
        self.used.fill(0);
        let width = pixels.width as usize;
        let height = pixels.height as usize;
        let bpp = if pixels.format == PixelFormat::Rgba8 {
            4
        } else {
            3
        };
        for bit in 0..6 {
            let y = band * 6 + bit;
            if y >= height {
                break;
            }
            for x in 0..width {
                if x % 256 == 0 {
                    check()?;
                }
                let offset = (y * width + x) * bpp;
                let Some(rgb) = pixels.data.get(offset..offset + 3) else {
                    continue;
                };
                // Preserve truncated RGBA semantics: a missing alpha is opaque.
                if bpp == 4
                    && pixels
                        .data
                        .get(offset + 3)
                        .is_some_and(|&alpha| alpha < 128)
                {
                    continue;
                }
                let color = quantize([rgb[0], rgb[1], rgb[2]]);
                if !self.contains(color) {
                    self.columns[color].resize(width, 0);
                    self.used[color / 64] |= 1u64 << (color % 64);
                }
                self.columns[color][x] |= 1 << bit;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimated_size_saturates_on_huge_repeat_counts() {
        let size = estimate_pixel_size(b"!4294967295~!4294967295~~");
        assert_eq!(size.width, u32::MAX);
    }

    #[test]
    fn cancellable_encoding_preserves_wire_and_stops_inside_band_steps() {
        let pixels = PixelBuffer {
            width: 769,
            height: 13,
            format: PixelFormat::Rgba8,
            data: (0..769 * 13 * 4).map(|i| (i % 251) as u8).collect(),
        };
        let expected = encode(&pixels).unwrap();
        let mut total = 0;
        let actual = encode_cancellable(&pixels, || {
            total += 1;
            false
        })
        .unwrap()
        .unwrap();
        assert_eq!(actual, expected);
        assert!(total > 216 * 3);
        for stop in [1, 8, 20, total / 3, total / 2, total - 1] {
            let mut steps = 0;
            let error = encode_cancellable(&pixels, || {
                steps += 1;
                steps == stop
            })
            .unwrap_err();
            assert_eq!(steps, stop);
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        }
    }

    #[test]
    fn band_work_quantizes_each_drawable_pixel_once_and_reuses_scratch() {
        let width = 640;
        let height = 13;
        let mut pixels = PixelBuffer {
            width,
            height,
            format: PixelFormat::Rgba8,
            data: [255, 0, 0, 255].repeat(width as usize * height as usize),
        };
        let mut scratch = SixelBand::new();
        let mut quantizations = 0;
        for band in 0..(height as usize).div_ceil(6) {
            scratch
                .fill(
                    &pixels,
                    band,
                    |rgb| {
                        quantizations += 1;
                        quantize_color(rgb)
                    },
                    &mut || Ok(()),
                )
                .unwrap();
            assert_eq!(
                scratch
                    .used
                    .iter()
                    .map(|word| word.count_ones())
                    .sum::<u32>(),
                1
            );
            assert!(scratch.contains(180));
            assert_eq!(
                scratch.columns.iter().map(Vec::len).sum::<usize>(),
                width as usize
            );
            let bits = if band == 2 { 1 } else { 63 };
            assert!(scratch.columns[180].iter().all(|&column| column == bits));
        }
        assert_eq!(quantizations, width as usize * height as usize);
        let allocation = scratch.columns[180].as_ptr();

        // An empty intervening band must clear old bits without quantization.
        for pixel in pixels.data.as_chunks_mut::<4>().0 {
            pixel[3] = 127;
        }
        scratch
            .fill(
                &pixels,
                0,
                |_| panic!("transparent pixels must not be quantized"),
                &mut || Ok(()),
            )
            .unwrap();
        assert_eq!(scratch.used, [0; 4]);
        assert!(scratch.columns[180].iter().all(|&column| column == 0));
        pixels.data[..4].copy_from_slice(&[255, 0, 0, 128]);
        let mut quantizations = 0;
        scratch
            .fill(
                &pixels,
                0,
                |rgb| {
                    quantizations += 1;
                    quantize_color(rgb)
                },
                &mut || Ok(()),
            )
            .unwrap();
        assert_eq!(quantizations, 1);
        assert_eq!(scratch.columns[180].as_ptr(), allocation);
        assert_eq!(scratch.columns[180][0], 1);
        assert!(scratch.columns[180][1..].iter().all(|&column| column == 0));
    }

    #[test]
    fn band_masks_cover_all_colors_with_width_bounded_scratch() {
        let mut data = Vec::new();
        for color in 0..216u16 {
            data.extend_from_slice(&[
                (color / 36 * 51) as u8,
                (color / 6 % 6 * 51) as u8,
                (color % 6 * 51) as u8,
            ]);
        }
        let pixels = PixelBuffer {
            width: 216,
            height: 1,
            format: PixelFormat::Rgb8,
            data,
        };
        let mut scratch = SixelBand::new();
        let mut quantizations = 0;
        scratch
            .fill(
                &pixels,
                0,
                |rgb| {
                    quantizations += 1;
                    quantize_color(rgb)
                },
                &mut || Ok(()),
            )
            .unwrap();
        assert_eq!(quantizations, 216);
        assert_eq!(scratch.used, [u64::MAX, u64::MAX, u64::MAX, (1 << 24) - 1]);
        assert_eq!(
            scratch.columns.iter().map(Vec::len).sum::<usize>(),
            216 * 216
        );
        for color in 0..216 {
            assert!(scratch.contains(color));
            assert_eq!(scratch.columns[color][color], 1);
        }
    }

    #[test]
    fn estimate_without_a_declared_size() {
        // Heights are to the lowest pixel set, as in xterm: a band's empty rows, and the newline
        // encoders end the last band with, add none.
        for (data, width, height) in [
            (&b"~~"[..], 2, 6),
            (b"~~-~~", 2, 12),
            (b"~~-~~-", 2, 12),
            (b"~~-~~-??", 2, 12),
            (b"~~-@@", 2, 7),
            (b"-~", 1, 12),
            (b"!3@", 3, 1),
            (b"??", 2, 1),
        ] {
            let size = estimate_pixel_size(data);
            assert_eq!((size.width, size.height), (width, height), "{data:?}");
        }
    }

    #[test]
    fn estimate_with_repeat() {
        // "!10~" = 10 repetitions of '~' = 10 columns
        let data = b"!10~";
        let size = estimate_pixel_size(data);
        assert_eq!(size.width, 10);
        assert_eq!(size.height, 6);
    }

    #[test]
    fn estimate_with_raster_attributes() {
        // Raster attributes: "1;1;80;48" -> 80x48 pixels
        let data = b"\"1;1;80;48~";
        let size = estimate_pixel_size(data);
        assert_eq!(size.width, 80);
        assert_eq!(size.height, 48);
    }

    /// The color of the pixel at `x`, `y`.
    fn pixel(buffer: &PixelBuffer, x: usize, y: usize) -> [u8; 4] {
        let offset = (y * buffer.width as usize + x) * 4;
        buffer.data[offset..offset + 4].try_into().unwrap()
    }

    #[test]
    fn a_huge_repeat_ends_with_its_row() {
        let red = [255, 0, 0, 255];
        // As large as a count can be, which no loop would finish.
        let repeat = "!99999999999999999999~".repeat(3);
        let data = format!("\"1;1;8;64#1;2;100;0;0{repeat}-~{repeat}$~-");

        let shown = decode(data.as_bytes()).unwrap();

        assert_eq!((shown.width, shown.height), (8, 64));
        for x in 0..8 {
            assert_eq!(pixel(&shown, x, 0), red);
            assert_eq!(pixel(&shown, x, 11), red);
            assert_eq!(pixel(&shown, x, 12), [0; 4]);
        }
    }

    #[test]
    fn repeats_paint_a_picture_only_so_often() {
        let red = "#1;2;100;0;0!4096~$".repeat(MAX_PAINTS_PER_PIXEL);
        let green = "#2;2;0;100;0!4096~$".repeat(500_000);

        let shown = decode(format!("\"1;1;4096;6{red}{green}").as_bytes()).unwrap();
        assert_eq!(pixel(&shown, 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&shown, 4095, 5), [255, 0, 0, 255]);

        // Blank sixels only move, and single ones cost no more than their bytes.
        let blank = "!4096?$".repeat(100_000);
        let single = "~$".repeat(1000);
        let shown = decode(format!("\"1;1;4096;6{blank}{single}#2;2;0;100;0~").as_bytes()).unwrap();
        assert_eq!(pixel(&shown, 0, 0), [0, 255, 0, 255]);
    }

    #[test]
    fn sizes_that_cannot_be_held_are_refused() {
        for size in ["4294967295;4294967295", "4097;4096", "1;16777217"] {
            assert!(
                decode(format!("\"1;1;{size}~").as_bytes()).is_none(),
                "{size}"
            );
        }
        assert!(decode(b"!4294967295~").is_none());
    }

    #[test]
    fn an_empty_declared_size_is_measured_instead() {
        let shown = decode(b"\"1;1;0;0~~").unwrap();
        assert_eq!((shown.width, shown.height), (2, 6));
    }

    #[test]
    fn hls_colors_are_converted() {
        let color = |definition: &str| {
            let shown = decode(format!("#1;1;{definition}~").as_bytes()).unwrap();
            pixel(&shown, 0, 0)
        };

        assert_eq!(color("0;50;100"), [0, 0, 255, 255]);
        assert_eq!(color("360;50;100"), [0, 0, 255, 255]);
        assert_eq!(color("60;50;100"), [255, 0, 255, 255]);
        assert_eq!(color("120;50;100"), [255, 0, 0, 255]);
        assert_eq!(color("180;50;100"), [255, 255, 0, 255]);
        assert_eq!(color("240;50;100"), [0, 255, 0, 255]);
        assert_eq!(color("300;50;100"), [0, 255, 255, 255]);
        assert_eq!(color("0;0;100"), [0, 0, 0, 255]);
        assert_eq!(color("0;100;100"), [255, 255, 255, 255]);
        assert_eq!(color("77;50;0"), [128, 128, 128, 255]);
        // Out of range
        assert_eq!(color("4294967295;4294967295;4294967295"), [255; 4]);
    }

    #[test]
    fn registers_start_with_the_vt340_colors() {
        let shown = decode(b"#1~#7~#15~#17~").unwrap();

        assert_eq!(pixel(&shown, 0, 0), [51, 51, 204, 255]);
        assert_eq!(pixel(&shown, 1, 0), [135, 135, 135, 255]);
        assert_eq!(pixel(&shown, 2, 0), [204, 204, 204, 255]);
        assert_eq!(pixel(&shown, 3, 0), [51, 51, 204, 255]);
    }

    #[test]
    fn rgb_colors_out_of_range_are_the_brightest() {
        let shown = decode(b"#1;2;4294967295;101;0~").unwrap();
        assert_eq!(pixel(&shown, 0, 0), [255, 255, 0, 255]);
    }

    #[test]
    fn decode_minimal_sixel() {
        // A single pixel column: all 6 pixels set in color 0
        // '#0;2;100;0;0' sets color 0 to red, then '~' = 0x3F + 0x3F = all bits set
        let data = b"#0;2;100;0;0~";
        let buf = decode(data).unwrap();
        assert_eq!(buf.width, 1);
        assert_eq!(buf.height, 6);
        // First pixel should be red (255, 0, 0, 255).
        assert_eq!(&buf.data[0..4], &[255, 0, 0, 255]);
    }
}
