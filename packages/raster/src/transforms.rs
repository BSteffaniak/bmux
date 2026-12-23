//! RGBA8 sampling and source-over compositing in encoded channel space.
use crate::Raster;
use std::io::{Error, Result};

mod bands;

fn length(width: u32, height: u32, channels: usize) -> Result<usize> {
    if width == 0 || height == 0 {
        return Err(Error::other("empty raster"));
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(channels))
        .filter(|&n| n <= isize::MAX as usize)
        .ok_or_else(|| Error::other("invalid raster dimensions"))
}
fn validate(source: &Raster) -> Result<()> {
    if length(source.width, source.height, 4)? != source.rgba.len() {
        return Err(Error::other("invalid RGBA length"));
    }
    Ok(())
}
/// Convert tightly packed RGB8 or RGBA8 samples to straight-alpha RGBA8.
pub fn from_pixels(width: u32, height: u32, channels: u8, data: Vec<u8>) -> Result<Raster> {
    if !matches!(channels, 3 | 4) || data.len() != length(width, height, usize::from(channels))? {
        return Err(Error::other("invalid pixel buffer"));
    }
    let rgba = if channels == 4 {
        data
    } else {
        let mut rgba = Vec::with_capacity(length(width, height, 4)?);
        for px in data.as_chunks::<3>().0 {
            rgba.extend_from_slice(px);
            rgba.push(255);
        }
        rgba
    };
    Ok(Raster {
        width,
        height,
        rgba,
    })
}
fn offset(width: u32, x: u32, y: u32) -> usize {
    (y as usize * width as usize + x as usize) * 4
}
/// Allocate a transparent canvas.
pub fn blank(width: u32, height: u32) -> Result<Raster> {
    Ok(Raster {
        width,
        height,
        rgba: vec![0; length(width, height, 4)?],
    })
}

/// Preserve both historical nearest-coordinate evaluation orders at f32 boundaries.
pub fn nearest(
    source: &Raster,
    width: u32,
    height: u32,
    cancellable_path: bool,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Raster> {
    validate(source)?;
    let mut output = blank(width, height)?;
    let sample = |i: u32, src: u32, dst: u32| {
        let center = i as f32 + 0.5;
        let pos = if cancellable_path {
            center * src as f32 / dst as f32
        } else {
            center * (src as f32 / dst as f32)
        };
        (pos as u32).min(src - 1)
    };
    for y in 0..height {
        check()?;
        let sy = sample(y, source.height, height);
        for x in 0..width {
            if x.is_multiple_of(256) {
                check()?;
            }
            let i = offset(source.width, sample(x, source.width, width), sy);
            let j = offset(width, x, y);
            output.rgba[j..j + 4].copy_from_slice(&source.rgba[i..i + 4]);
        }
    }
    Ok(output)
}
/// Blend clipped RGBA pixels, preserving the original f32 normalization and truncation.
pub fn overlay(dst: &mut Raster, src: &Raster, left: i64, top: i64) -> Result<()> {
    validate(dst)?;
    validate(src)?;
    for y in 0..src.height {
        let dy = top.saturating_add(i64::from(y));
        if !(0..i64::from(dst.height)).contains(&dy) {
            continue;
        }
        for x in 0..src.width {
            let dx = left.saturating_add(i64::from(x));
            if !(0..i64::from(dst.width)).contains(&dx) {
                continue;
            }
            let i = offset(src.width, x, y);
            let j = offset(dst.width, dx as u32, dy as u32);
            let s = &src.rgba[i..i + 4];
            let d = &mut dst.rgba[j..j + 4];
            match s[3] {
                0 => (),
                255 => d.copy_from_slice(s),
                _ => {
                    let fa = f32::from(s[3]) / 255.;
                    let ba = f32::from(d[3]) / 255.;
                    let alpha = ba + fa - ba * fa;
                    for c in 0..3 {
                        let fg = f32::from(s[c]) / 255. * fa;
                        let bg = f32::from(d[c]) / 255. * ba;
                        d[c] = (255. * ((fg + bg * (1. - fa)) / alpha)) as u8;
                    }
                    d[3] = (255. * alpha) as u8;
                }
            }
        }
    }
    Ok(())
}
/// Equivalent image-0.25.10 Lanczos3 passes for RGBA8, retaining f32 operation
/// order/rounding. Checkpoints occur before each output row, and before each 64
/// source rows it takes.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)] // Validated raster dimensions and clamped channel output.
pub fn lanczos3(
    source: &Raster,
    width: u32,
    height: u32,
    mut cancelled: impl FnMut() -> bool,
) -> std::io::Result<Raster> {
    validate(source)?;
    if (source.width, source.height) == (width, height) {
        if cancelled() {
            return Err(interrupted());
        }
        return Ok(source.clone());
    }
    let stride = source.width as usize * 4;
    resample(
        (source.width, source.height),
        (width, height),
        |y, weights, sums| add_rows(&source.rgba[y * stride..], stride, weights, sums),
        narrow_row,
        cancelled,
    )
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// Add the rows starting `stride` apart in `rows`, each times its weight, to `sums`: in row
    /// order for every sample, so the rounding does not depend on how many go at a time.
    fn add_rows(rows: &[u8], stride: usize, weights: &[f32], sums: &mut [f32]) {
        // A cache line of each row, which is as many samples as keep their sums in registers.
        const LANES: usize = 64;
        let (blocks, rest) = sums.as_chunks_mut::<LANES>();
        let done = blocks.len() * LANES;
        for (n, block) in blocks.iter_mut().enumerate() {
            let mut sum = *block;
            for (y, &w) in weights.iter().enumerate() {
                let at = y * stride + n * LANES;
                let row: &[u8; LANES] = rows[at..at + LANES].try_into().expect("one block");
                for (sum, &sample) in sum.iter_mut().zip(row) {
                    *sum += f32::from(sample) * w;
                }
            }
            *block = sum;
        }
        for (n, sum) in rest.iter_mut().enumerate() {
            for (y, &w) in weights.iter().enumerate() {
                *sum += f32::from(rows[y * stride + done + n]) * w;
            }
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// One output row from a row of vertical sums.
    fn resample_row(row: &[f32], columns: &Weights, out: &mut [f32]) {
        let pixels = row.as_chunks::<4>().0;
        let (groups, rest) = out.as_chunks_mut::<16>();
        // Four pixels side by side: each waits for its own previous tap only.
        let mut x = 0;
        for group in groups {
            let taps: [(&[[f32; 4]], &[f32]); 4] = std::array::from_fn(|i| {
                let (left, weights) = columns.at(x + i);
                (&pixels[left..left + weights.len()], weights)
            });
            let common = taps.iter().map(|(_, w)| w.len()).min().unwrap_or(0);
            let shared = taps.map(|(pixels, weights)| (&pixels[..common], &weights[..common]));
            let mut sums = [[0.; 4]; 4];
            for i in 0..common {
                for (sum, (pixels, weights)) in sums.iter_mut().zip(shared) {
                    add_tap(sum, pixels[i], weights[i]);
                }
            }
            for ((sum, (pixels, weights)), out) in
                sums.iter_mut().zip(taps).zip(group.as_chunks_mut::<4>().0)
            {
                for (&pixel, &w) in pixels[common..].iter().zip(&weights[common..]) {
                    add_tap(sum, pixel, w);
                }
                *out = *sum;
            }
            x += 4;
        }
        for out in rest.as_chunks_mut::<4>().0 {
            let (left, weights) = columns.at(x);
            let mut sum = [0.; 4];
            for (&pixel, &w) in pixels[left..].iter().zip(weights) {
                add_tap(&mut sum, pixel, w);
            }
            *out = sum;
            x += 1;
        }
    }
}

#[inline(always)]
fn add_tap(sum: &mut [f32; 4], pixel: [f32; 4], weight: f32) {
    for (sum, sample) in sum.iter_mut().zip(pixel) {
        *sum += sample * weight;
    }
}

/// A value of at least zero rounded to an integer, halves up (`round`, which the oldest CPUs
/// need a library call for).
#[inline(always)]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)] // Callers clamp.
fn round_positive(v: f32) -> i32 {
    let whole = v as i32;
    whole + i32::from(v - whole as f32 >= 0.5)
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// Samples clamped and rounded to bytes.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to bytes.
    fn narrow_row(row: &[f32], out: &mut [u8]) {
        for (out, v) in out.iter_mut().zip(row) {
            *out = round_positive(v.clamp(0., 255.)) as u8;
        }
    }
}

/// Resize the first frame of a 16-bit PNG at native precision before narrowing to RGBA8.
/// The RGBA8 decoder alone cannot represent these intermediate samples.
pub fn lanczos3_png16(
    bytes: &[u8],
    size: (u32, u32),
    target: (u32, u32),
    max_alloc: usize,
) -> Result<Raster> {
    let decoder = crate::png::Decoder::new(
        bytes,
        &crate::png::Options {
            max_width: u32::MAX,
            max_height: u32::MAX,
            budget: max_alloc as u64,
            text: true,
            icc_profile: true,
        },
    )
    .map_err(Error::other)?;
    let header = decoder.header();
    let layout = decoder.layout();
    if (header.width, header.height) != size || !layout.sixteen_bit {
        return Err(Error::other("invalid 16-bit PNG"));
    }
    let color = layout.color;
    let channels = color.channels();
    let n = length(size.0, size.1, 2 * channels)?;
    if decoder.output_len() != Some(n) || n > max_alloc {
        return Err(Error::other("PNG exceeds allocation limit"));
    }
    let mut samples = vec![0; n];
    decoder
        .decode_into(&mut samples, || false)
        .map_err(Error::other)?;
    let sample = |x, y| {
        let i = (offset(size.0, x, y) / 4) * channels * 2;
        let channel = |c: usize| {
            f32::from(u16::from_be_bytes([
                samples[i + 2 * c],
                samples[i + 2 * c + 1],
            ]))
        };
        let first = channel(0);
        match color {
            crate::png::ColorType::Rgba => [first, channel(1), channel(2), channel(3)],
            crate::png::ColorType::Rgb => [first, channel(1), channel(2), 65535.],
            crate::png::ColorType::GrayAlpha => [first, first, first, channel(1)],
            // Decoding expands palettes, so only gray remains.
            crate::png::ColorType::Gray | crate::png::ColorType::Indexed => {
                [first, first, first, 65535.]
            }
        }
    };
    let narrow = |row: &[f32], out: &mut [u8]| {
        for (out, v) in out.iter_mut().zip(row) {
            *out = ((v.clamp(0., 65535.).round() as u32 + 128) / 257) as u8;
        }
    };
    let add_rows = |y: usize, weights: &[f32], sums: &mut [f32]| {
        for (y, &w) in (y as u32..).zip(weights) {
            for (x, sum) in (0..).zip(sums.as_chunks_mut::<4>().0) {
                add_tap(sum, sample(x, y), w);
            }
        }
    };
    resample(size, target, add_rows, narrow, || false)
}

/// The source pixels each output position along one side is made of, and their weights.
struct Weights {
    /// The first source position, and where its weights start in `values`, per output position
    /// and one more.
    starts: Vec<(usize, usize)>,
    values: Vec<f32>,
}

impl Weights {
    /// Lanczos3 weights from `size` positions to `target`. Their number is at most about six
    /// for each position of the longer side.
    fn new(size: u32, target: u32, mut check: impl FnMut() -> Result<()>) -> Result<Self> {
        fn kernel(x: f32) -> f32 {
            fn sinc(x: f32) -> f32 {
                let a = x * std::f32::consts::PI;
                if x == 0.0 { 1.0 } else { libm::sinf(a) / a }
            }
            if x.abs() < 3.0 {
                sinc(x) * sinc(x / 3.0)
            } else {
                0.0
            }
        }
        let ratio = size as f32 / target as f32;
        let sratio = ratio.max(1.0);
        let support = 3.0 * sratio;
        let mut starts = Vec::with_capacity(target as usize + 1);
        let mut values = Vec::new();
        for pos in 0..target {
            if pos.is_multiple_of(64) {
                check()?;
            }
            let center = (pos as f32 + 0.5) * ratio;
            let left = ((center - support).floor() as i64).clamp(0, i64::from(size) - 1) as u32;
            let right = ((center + support).ceil() as i64)
                .clamp(i64::from(left) + 1, i64::from(size)) as u32;
            let center = center - 0.5;
            let start = values.len();
            starts.push((left as usize, start));
            let mut sum = 0.0;
            for i in left..right {
                if (i - left) % 1024 == 1023 {
                    check()?;
                }
                let value = kernel((i as f32 - center) / sratio);
                values.push(value);
                sum += value;
            }
            for value in &mut values[start..] {
                *value /= sum;
            }
        }
        starts.push((size as usize, values.len()));
        Ok(Self { starts, values })
    }

    /// The first source position and the weights of output position `at`.
    #[inline(always)]
    fn at(&self, at: usize) -> (usize, &[f32]) {
        let (left, start) = self.starts[at];
        (left, &self.values[start..self.starts[at + 1].1])
    }
}

/// Resample every row, `add_rows(y, weights, sums)` adding the source rows from `y` on times
/// their weights to a row of RGBA sums, and `narrow` making bytes of an output row.
///
/// Cancellation is asked before each output row, and within one before each 64 source rows.
fn resample(
    (sw, sh): (u32, u32),
    (width, height): (u32, u32),
    add_rows: impl Fn(usize, &[f32], &mut [f32]) + Sync,
    narrow: impl Fn(&[f32], &mut [u8]) + Sync,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Raster> {
    let mut output = blank(width, height)?;
    let mut check = || {
        if cancelled() {
            Err(interrupted())
        } else {
            Ok(())
        }
    };
    check()?;
    let columns = Weights::new(sw, width, &mut check)?;
    let rows = Weights::new(sh, height, &mut check)?;
    let row_len = width as usize * 4;
    // One output row at a time, so neither pass keeps more than a row of floats.
    let resample_band = |first: usize, band: &mut [u8], check: &mut dyn FnMut() -> Result<()>| {
        let mut vertical = vec![0.0_f32; sw as usize * 4];
        let mut horizontal = vec![0.0_f32; row_len];
        for (y, out) in (first..).zip(band.chunks_exact_mut(row_len)) {
            let (top, weights) = rows.at(y);
            vertical.fill(0.0);
            for (n, weights) in weights.chunks(64).enumerate() {
                check()?;
                add_rows(top + n * 64, weights, &mut vertical);
            }
            resample_row(&vertical, &columns, &mut horizontal);
            narrow(&horizontal, out);
        }
        Ok(())
    };
    let work = u64::from(sw) * u64::from(sh).max(u64::from(height));
    bands::run(&mut output.rgba, row_len, work, &resample_band, &mut check)?;
    Ok(output)
}

fn interrupted() -> Error {
    Error::new(std::io::ErrorKind::Interrupted, "resampling cancelled")
}

#[cfg(test)]
mod resize_cancellation_tests {
    use bmux_cpu_dispatch::testing::for_each_tier;

    use super::*;

    /// Each sample on its own as image-0.25.10 computes it, adding its taps in order.
    fn reference(source: &Raster, width: u32, height: u32) -> Vec<u8> {
        let columns = Weights::new(source.width, width, || Ok(())).unwrap();
        let rows = Weights::new(source.height, height, || Ok(())).unwrap();
        let mut out = Vec::new();
        for y in 0..height as usize {
            let (top, ws) = rows.at(y);
            let vertical: Vec<f32> = (0..source.width as usize * 4)
                .map(|x| {
                    ws.iter().zip(top..).fold(0., |sum, (w, y)| {
                        sum + f32::from(source.rgba[y * source.width as usize * 4 + x]) * w
                    })
                })
                .collect();
            for x in 0..width as usize {
                let (left, ws) = columns.at(x);
                for c in 0..4 {
                    let sum = ws
                        .iter()
                        .zip(left..)
                        .fold(0., |sum, (w, x)| sum + vertical[x * 4 + c] * w);
                    out.push(sum.clamp(0., 255.).round() as u8);
                }
            }
        }
        out
    }

    #[test]
    fn every_tier_and_thread_count_matches_one_sample_at_a_time() {
        let photo = |width: u32, height: u32| {
            let mut seed = 0x2545_f491_u32;
            let rgba = (0..width * height * 4)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed as u8
                })
                .collect();
            Raster {
                width,
                height,
                rgba,
            }
        };
        for (source, width, height) in [
            (photo(37, 29), 111, 90),
            (photo(211, 157), 50, 31),
            (photo(64, 300), 131, 3),
            // Large enough for threads.
            (photo(801, 603), 322, 250),
        ] {
            let expected = reference(&source, width, height);
            for_each_tier(|tier| {
                let actual = lanczos3(&source, width, height, || false).unwrap();
                assert!(actual.rgba == expected, "{tier} {width}x{height}");
            });
        }
    }

    #[test]
    fn rounding_matches_round() {
        for v in (0..=1020).map(|i| i as f32 / 4.) {
            for v in [v.next_down().max(0.), v, v.next_up()] {
                assert_eq!(round_positive(v), v.round() as i32, "{v}");
            }
        }
        assert_eq!(round_positive(f32::NAN), 0);
    }

    #[test]
    fn nearest_preserves_historical_half_pixel_boundary() {
        let src = from_pixels(2, 1, 4, vec![0, 0, 0, 0, 255, 255, 255, 255]).unwrap();
        for (cancellable, expected) in [(false, 0), (true, 255)] {
            let dst = nearest(&src, 41, 1, cancellable, || Ok(())).unwrap();
            assert_eq!(&dst.rgba[80..84], &[expected; 4]);
        }
    }
    #[test]
    fn clipped_overlay_matches_source_over_golden() {
        let mut dst = from_pixels(3, 1, 4, [17, 81, 119, 91].repeat(3)).unwrap();
        let src = from_pixels(
            4,
            1,
            4,
            vec![0, 0, 0, 0, 123, 17, 255, 29, 89, 23, 4, 255, 0, 0, 0, 0],
        )
        .unwrap();
        overlay(&mut dst, &src, -1, 0).unwrap();
        assert_eq!(
            dst.rgba,
            [45, 64, 154, 109, 89, 23, 4, 255, 17, 81, 119, 91]
        );
    }
    #[test]
    fn sixteen_bit_lanczos_rounds_after_filtering() {
        let mut data = vec![];
        for y in 0..3 {
            for x in 0..7 {
                for sample in [
                    (x * 11701 + y * 15337) % 65536,
                    (x * 18911 + y * 3001) % 65536,
                    (x * 34567 + y * 21) % 65536,
                    (x * 11389 + y * 731) % 65536,
                ] {
                    data.extend_from_slice(&(sample as u16).to_be_bytes());
                }
            }
        }
        let layout = crate::png::Layout {
            color: crate::png::ColorType::Rgba,
            sixteen_bit: true,
        };
        let bytes = crate::png::encode(7, 3, layout, &data, crate::png::Compression::Fast).unwrap();
        assert_eq!(
            lanczos3_png16(&bytes, (7, 3), (4, 2), 65536).unwrap().rgba,
            [
                32, 27, 54, 18, 118, 175, 81, 89, 208, 106, 94, 192, 89, 145, 90, 109, 130, 44, 54,
                22, 157, 192, 81, 93, 84, 123, 94, 196, 96, 162, 90, 113
            ]
        );
    }
    #[test]
    fn lanczos_pixels_match_locked_image_and_cancel_inside_both_passes() {
        for (sw, sh, w, h, lanczos, point) in [
            (7, 13, 19, 5, 0xf2d2411a83b23b5e, 0xc9b32cffe16544e5),
            (31, 17, 8, 29, 0x7769caec22c2345d, 0xb677e60d2b4e86a5),
            (1, 9, 7, 1, 0x9c6c6fd171d29f7e, 0xeafc4e80ad6f249d),
            (20, 20, 20, 20, 0xfdd45a5274fe73cd, 0xfdd45a5274fe73cd),
        ] {
            let mut rgba = vec![];
            for y in 0..sh {
                for x in 0..sw {
                    rgba.extend_from_slice(&[
                        ((x * 71 + y * 29) % 256) as u8,
                        ((x * 17 + y * 101) % 256) as u8,
                        ((x * 89 + y * 11) % 256) as u8,
                        ((x * 31 + y * 37) % 256) as u8,
                    ]);
                }
            }
            let source = Raster {
                width: sw,
                height: sh,
                rgba,
            };
            let hash = |r: Raster| {
                r.rgba.iter().fold(0xcbf29ce484222325u64, |a, x| {
                    (a ^ u64::from(*x)).wrapping_mul(1099511628211)
                })
            };
            assert_eq!(
                hash(nearest(&source, w, h, false, || Ok(())).unwrap()),
                point
            );
            let mut total = 0;
            let actual = lanczos3(&source, w, h, || {
                total += 1;
                false
            })
            .unwrap();
            assert_eq!(hash(actual), lanczos, "{sw}x{sh} -> {w}x{h}");
            for stop in [1, total / 3 + 1, total * 2 / 3 + 1, total] {
                let mut steps = 0;
                let error = lanczos3(&source, w, h, || {
                    steps += 1;
                    steps == stop
                })
                .err()
                .unwrap();
                assert_eq!(steps, stop);
                assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
            }
        }
    }
}
