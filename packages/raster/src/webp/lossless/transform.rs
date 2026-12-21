//! The four VP8L transforms (RFC 9649 section 4), applied in reverse.

use super::super::zeroed;

pub(super) enum Transform {
    Predictor {
        bits: u32,
        width: usize,
        data: Vec<u32>,
    },
    Color {
        bits: u32,
        width: usize,
        data: Vec<u32>,
    },
    SubtractGreen,
    ColorIndexing {
        bits: u32,
        /// Width of the image after expansion.
        width: usize,
        palette: Vec<u32>,
    },
}

/// The palette, delta-decoded and padded with transparent black to cover
/// every index a packed pixel can hold.
pub(super) fn expand_palette(coded: &[u32], bits: u32) -> Vec<u32> {
    let size = 1usize << (8 >> bits);
    let mut palette = vec![0u32; size.max(coded.len())];
    let mut previous = 0;
    for (slot, &delta) in palette.iter_mut().zip(coded) {
        previous = add_pixels(previous, delta);
        *slot = previous;
    }
    palette
}

/// Per-channel addition modulo 256.
#[inline]
const fn add_pixels(a: u32, b: u32) -> u32 {
    let alpha_green = (a & 0xff00_ff00).wrapping_add(b & 0xff00_ff00);
    let red_blue = (a & 0x00ff_00ff).wrapping_add(b & 0x00ff_00ff);
    (alpha_green & 0xff00_ff00) | (red_blue & 0x00ff_00ff)
}

#[inline]
const fn average2(a: u32, b: u32) -> u32 {
    (((a ^ b) & 0xfefe_fefe) >> 1) + (a & b)
}

#[inline]
const fn channel(p: u32, shift: u32) -> i32 {
    ((p >> shift) & 0xff) as i32
}

#[inline]
fn select(top: u32, left: u32, top_left: u32) -> u32 {
    let mut pa_minus_pb = 0;
    for shift in [24, 16, 8, 0] {
        let (t, l, tl) = (
            channel(top, shift),
            channel(left, shift),
            channel(top_left, shift),
        );
        pa_minus_pb += (l - tl).abs() - (t - tl).abs();
    }
    if pa_minus_pb <= 0 { top } else { left }
}

#[inline]
const fn clip255(v: i32) -> u32 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u32
    }
}

#[inline]
fn clamped_add_subtract_full(a: u32, b: u32, c: u32) -> u32 {
    let mut out = 0;
    for shift in [24, 16, 8, 0] {
        let v = channel(a, shift) + channel(b, shift) - channel(c, shift);
        out |= clip255(v) << shift;
    }
    out
}

#[inline]
fn clamped_add_subtract_half(a: u32, b: u32, c: u32) -> u32 {
    let avg = average2(a, b);
    let mut out = 0;
    for shift in [24, 16, 8, 0] {
        let (x, y) = (channel(avg, shift), channel(c, shift));
        out |= clip255(x + (x - y) / 2) << shift;
    }
    out
}

/// The prediction of mode `mode` from the left, top, top-left and top-right pixels.
#[inline]
fn predict(mode: u32, left: u32, top: u32, top_left: u32, top_right: u32) -> u32 {
    match mode {
        1 => left,
        2 => top,
        3 => top_right,
        4 => top_left,
        5 => average2(average2(left, top_right), top),
        6 => average2(left, top_left),
        7 => average2(left, top),
        8 => average2(top_left, top),
        9 => average2(top, top_right),
        10 => average2(average2(left, top_left), average2(top, top_right)),
        11 => select(top, left, top_left),
        12 => clamped_add_subtract_full(left, top, top_left),
        13 => clamped_add_subtract_half(left, top, top_left),
        // Modes 0, 14 and 15: opaque black.
        _ => 0xff00_0000,
    }
}

#[inline]
const fn color_delta(predictor: u8, color: u8) -> i32 {
    (predictor as i8 as i32 * color as i8 as i32) >> 5
}

impl Transform {
    /// Undo this transform on `data`, an image of height `height`.
    pub(super) fn inverse(&self, mut data: Vec<u32>, height: usize) -> Result<Vec<u32>, String> {
        match self {
            Self::Predictor {
                bits,
                width,
                data: modes,
            } => {
                predictor_inverse(&mut data, *width, *bits, modes);
                Ok(data)
            }
            Self::Color {
                bits,
                width,
                data: codes,
            } => {
                let tiles_per_row = (width + (1 << bits) - 1) >> bits;
                for (y, row) in data.chunks_exact_mut(*width).enumerate() {
                    let tile_row = &codes[(y >> bits) * tiles_per_row..];
                    for (x, p) in row.iter_mut().enumerate() {
                        let code = tile_row[x >> bits];
                        let [g2r, g2b, r2b, _] = code.to_le_bytes();
                        let argb = *p;
                        let green = (argb >> 8) as u8;
                        let mut red = (argb >> 16) as i32 & 0xff;
                        let mut blue = argb as i32 & 0xff;
                        red = (red + color_delta(g2r, green)) & 0xff;
                        blue += color_delta(g2b, green);
                        blue = (blue + color_delta(r2b, red as u8)) & 0xff;
                        *p = (argb & 0xff00_ff00) | (red as u32) << 16 | blue as u32;
                    }
                }
                Ok(data)
            }
            Self::SubtractGreen => {
                for p in &mut data {
                    let green = (*p >> 8) & 0xff;
                    let red_blue = ((*p & 0x00ff_00ff) + (green << 16 | green)) & 0x00ff_00ff;
                    *p = (*p & 0xff00_ff00) | red_blue;
                }
                Ok(data)
            }
            Self::ColorIndexing {
                bits,
                width,
                palette,
            } => {
                let mut out = zeroed::<u32>(width * height)?;
                let coded_width = (width + (1 << bits) - 1) >> bits;
                let per_pixel = 8 >> bits;
                let mask = (1u32 << per_pixel) - 1;
                let x_mask = (1usize << bits) - 1;
                for (src, dst) in data
                    .chunks_exact(coded_width)
                    .zip(out.chunks_exact_mut(*width))
                {
                    for (x, p) in dst.iter_mut().enumerate() {
                        let packed = (src[x >> bits] >> 8) & 0xff;
                        let index = (packed >> (per_pixel * (x & x_mask) as u32)) & mask;
                        *p = palette[index as usize];
                    }
                }
                Ok(out)
            }
        }
    }
}

fn predictor_inverse(data: &mut [u32], width: usize, bits: u32, modes: &[u32]) {
    if data.is_empty() {
        return;
    }
    let tiles_per_row = (width + (1 << bits) - 1) >> bits;
    // First row: black for the first pixel, then the left neighbour.
    data[0] = add_pixels(data[0], 0xff00_0000);
    for x in 1..width {
        data[x] = add_pixels(data[x], data[x - 1]);
    }
    for y in 1..data.len() / width {
        let row = y * width;
        let mode_row = &modes[(y >> bits) * tiles_per_row..];
        // First column: the top neighbour.
        data[row] = add_pixels(data[row], data[row - width]);
        for x in 1..width {
            let i = row + x;
            let mode = (mode_row[x >> bits] >> 8) & 0xf;
            // The top-right of the last column is the first pixel of this row.
            let pred = predict(
                mode,
                data[i - 1],
                data[i - width],
                data[i - width - 1],
                data[i - width + 1],
            );
            data[i] = add_pixels(data[i], pred);
        }
    }
}
