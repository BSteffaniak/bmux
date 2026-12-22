//! Gaussian blurs of whole images, a few lines side by side.

use crate::lanes::{floor_positive, round_positive, whole_byte};

/// What averages the pixels of a line.
#[derive(Debug, Clone, PartialEq)]
pub enum Kernel {
    /// Three boxes one after another, which together approximate a Gaussian (SVG
    /// `feGaussianBlur`), each reaching so many pixels before and after.
    Boxes([(usize, usize); 3]),
    /// A small Gaussian's weights, the middle one the pixel's own.
    Weights(Vec<f32>),
}

impl Kernel {
    /// The kernel of a Gaussian of standard deviation `sigma` pixels, `None` for one that
    /// blurs nothing.
    #[must_use]
    pub fn new(sigma: f32) -> Option<Self> {
        if !(sigma > 0.0 && sigma.is_finite()) {
            return None;
        }
        if sigma >= 2.0 {
            let d = (sigma * 3.0 * core::f32::consts::TAU.sqrt() / 4.0 + 0.5).floor();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Bounded next.
            let d = (d as usize).clamp(1, MAX_BOX);
            let r = d / 2;
            return Some(Self::Boxes(if d % 2 == 1 {
                [(r, r); 3]
            } else {
                [(r, r - 1), (r - 1, r), (r, r)]
            }));
        }
        // Positive and small.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let radius = (sigma * 3.0).ceil() as usize;
        #[allow(clippy::cast_precision_loss)] // Small radii.
        let mut weights: Vec<f32> = (0..=2 * radius)
            .map(|i| {
                let x = i as f32 - radius as f32;
                libm::expf(-(x * x) / (2.0 * sigma * sigma))
            })
            .collect();
        let total: f32 = weights.iter().sum();
        for w in &mut weights {
            *w /= total;
        }
        Some(Self::Weights(weights))
    }
}

/// The widest box: sums of so many bytes, and their quotients by it, are exact in `f32`.
const MAX_BOX: usize = 4096;

/// A premultiplied pixel [`blur_rows`] and [`blur_columns`] average: bytes round to nearest after
/// each pass, floats do not.
pub trait Pixel: Copy {
    /// The channels as they are summed.
    fn load(self) -> [f32; 4];
    /// The pixel of averaged channels.
    fn store(channels: [f32; 4]) -> Self;
    /// The average of `size` samples that add up to `sum`.
    fn average(sum: f32, size: f32) -> f32;
    /// The value of a weighted sum.
    fn weighted(sum: f32) -> f32;
}

impl Pixel for [f32; 4] {
    #[inline(always)]
    fn load(self) -> [f32; 4] {
        self
    }

    #[inline(always)]
    fn store(channels: [f32; 4]) -> Self {
        channels
    }

    #[inline(always)]
    fn average(sum: f32, size: f32) -> f32 {
        sum * (1.0 / size)
    }

    #[inline(always)]
    fn weighted(sum: f32) -> f32 {
        sum
    }
}

impl Pixel for [u8; 4] {
    #[inline(always)]
    fn load(self) -> [f32; 4] {
        self.map(f32::from)
    }

    #[inline(always)]
    fn store(channels: [f32; 4]) -> Self {
        channels.map(whole_byte)
    }

    /// Whole numbers divided as integers are: see [`MAX_BOX`].
    #[inline(always)]
    fn average(sum: f32, size: f32) -> f32 {
        floor_positive((sum + floor_positive(size * 0.5)) / size)
    }

    #[inline(always)]
    fn weighted(sum: f32) -> f32 {
        round_positive(sum.clamp(0.0, 255.0)) as f32
    }
}

/// Blur each row of `data`, `width` pixels long, as if transparent beyond its ends.
pub fn blur_rows<P: Pixel>(data: &mut [P], width: usize, kernel: &Kernel) {
    if let Some(height) = data.len().checked_div(width) {
        blur_lines(data, (height, width), (width, 1), kernel);
    }
}

/// Blur each column of `data`, `width` pixels wide, as if transparent beyond its ends.
pub fn blur_columns<P: Pixel>(data: &mut [P], width: usize, kernel: &Kernel) {
    if let Some(height) = data.len().checked_div(width) {
        blur_lines(data, (width, 1), (height, width), kernel);
    }
}

/// Lines blurred side by side.
const LINES: usize = 4;

/// A pixel of each of [`LINES`] lines.
type Lanes = [f32; LINES * 4];

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// Blur every line of `data`. `lines` and `pixels` give the number of lines and of the pixels
    /// in one, each with how far apart they are in `data`.
    fn blur_lines<P: Pixel>(
        data: &mut [P],
        lines: (usize, usize),
        pixels: (usize, usize),
        kernel: &Kernel,
    ) {
        let mut from: Vec<Lanes> = vec![[0.0; LINES * 4]; pixels.0];
        let mut to = from.clone();
        for first in (0..lines.0).step_by(LINES) {
            let count = LINES.min(lines.0 - first);
            for (i, lanes) in from.iter_mut().enumerate() {
                for (line, lane) in lanes.as_chunks_mut::<4>().0[..count].iter_mut().enumerate() {
                    *lane = data[(first + line) * lines.1 + i * pixels.1].load();
                }
            }
            match kernel {
                Kernel::Boxes(boxes) => {
                    for &(left, right) in boxes {
                        box_blur::<P>(&from, &mut to, left, right);
                        std::mem::swap(&mut from, &mut to);
                    }
                }
                Kernel::Weights(weights) => {
                    weighted_blur::<P>(&from, &mut to, weights);
                    std::mem::swap(&mut from, &mut to);
                }
            }
            for (i, lanes) in from.iter().enumerate() {
                for (line, lane) in lanes.as_chunks::<4>().0[..count].iter().enumerate() {
                    data[(first + line) * lines.1 + i * pixels.1] = P::store(*lane);
                }
            }
        }
    }
}

/// Average `left` samples before and `right` after each position.
#[inline(always)]
fn box_blur<P: Pixel>(line: &[Lanes], out: &mut [Lanes], left: usize, right: usize) {
    #[allow(clippy::cast_precision_loss)] // At most `MAX_BOX`.
    let size = (left + right + 1) as f32;
    let mut sum: Lanes = [0.0; LINES * 4];
    // The window of position 0.
    for p in line.iter().take(right + 1) {
        for (sum, v) in sum.iter_mut().zip(p) {
            *sum += v;
        }
    }
    for (i, out) in out.iter_mut().enumerate() {
        for (out, sum) in out.iter_mut().zip(&sum) {
            *out = P::average(*sum, size);
        }
        if let Some(add) = line.get(i + right + 1) {
            for (sum, v) in sum.iter_mut().zip(add) {
                *sum += v;
            }
        }
        if let Some(remove) = i.checked_sub(left) {
            for (sum, v) in sum.iter_mut().zip(&line[remove]) {
                *sum -= v;
            }
        }
    }
}

/// Add up the pixels around each position by their weights.
#[inline(always)]
fn weighted_blur<P: Pixel>(line: &[Lanes], out: &mut [Lanes], weights: &[f32]) {
    let radius = weights.len() / 2;
    for (i, out) in out.iter_mut().enumerate() {
        let mut sum: Lanes = [0.0; LINES * 4];
        // Weights of what lies before the line.
        let skipped = radius.saturating_sub(i);
        for (p, w) in line[i + skipped - radius..].iter().zip(&weights[skipped..]) {
            for (sum, v) in sum.iter_mut().zip(p) {
                *sum = v.mul_add(*w, *sum);
            }
        }
        for (out, sum) in out.iter_mut().zip(&sum) {
            *out = P::weighted(*sum);
        }
    }
}

#[cfg(test)]
mod tests {
    use bmux_cpu_dispatch::testing::for_each_tier;

    use super::*;

    /// A line blurred one pixel at a time, bytes with integers.
    fn reference(line: &[[u8; 4]], kernel: &Kernel) -> Vec<[u8; 4]> {
        let mut line = line.to_vec();
        let at = |line: &[[u8; 4]], i: usize| line.get(i).copied().unwrap_or([0; 4]);
        match kernel {
            Kernel::Boxes(boxes) => {
                for &(left, right) in boxes {
                    line = (0..line.len())
                        .map(|i| {
                            std::array::from_fn(|k| {
                                let size = (left + right + 1) as u32;
                                let sum: u32 = (i.saturating_sub(left)..=i + right)
                                    .map(|i| u32::from(at(&line, i)[k]))
                                    .sum();
                                u8::try_from((sum + size / 2) / size).unwrap()
                            })
                        })
                        .collect();
                }
                line
            }
            Kernel::Weights(weights) => (0..line.len())
                .map(|i| {
                    std::array::from_fn(|k| {
                        let mut sum = 0.0_f32;
                        for (j, w) in weights.iter().enumerate() {
                            if let Some(i) = (i + j).checked_sub(weights.len() / 2) {
                                sum = w.mul_add(f32::from(at(&line, i)[k]), sum);
                            }
                        }
                        sum.round().clamp(0.0, 255.0) as u8
                    })
                })
                .collect(),
        }
    }

    #[test]
    fn every_tier_blurs_as_one_pixel_at_a_time() {
        const WIDTH: usize = 37;
        const HEIGHT: usize = 22;
        let mut seed = 1_u32;
        let image: Vec<[u8; 4]> = (0..WIDTH * HEIGHT)
            .map(|_| {
                seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(12345);
                // Many at the ends of the range, where rounding shows.
                seed.to_le_bytes().map(|v| if v > 180 { 255 } else { v })
            })
            .collect();
        for sigma in [0.3, 0.9, 1.7, 2.0, 2.4, 3.1, 9.0, 30.0] {
            let kernel = Kernel::new(sigma).unwrap();
            let mut expected: Vec<[u8; 4]> = image
                .chunks(WIDTH)
                .flat_map(|row| reference(row, &kernel))
                .collect();
            for x in 0..WIDTH {
                let column: Vec<_> = (0..HEIGHT).map(|y| expected[y * WIDTH + x]).collect();
                for (y, p) in reference(&column, &kernel).into_iter().enumerate() {
                    expected[y * WIDTH + x] = p;
                }
            }
            let mut floats: Option<Vec<[u32; 4]>> = None;
            for_each_tier(|tier| {
                let mut actual = image.clone();
                blur_rows(&mut actual, WIDTH, &kernel);
                blur_columns(&mut actual, WIDTH, &kernel);
                assert!(actual == expected, "{tier} sigma {sigma}");
                let mut actual: Vec<_> = image
                    .iter()
                    .map(|p| p.map(|v| f32::from(v) / 255.0))
                    .collect();
                blur_rows(&mut actual, WIDTH, &kernel);
                blur_columns(&mut actual, WIDTH, &kernel);
                let actual: Vec<_> = actual.iter().map(|p| p.map(f32::to_bits)).collect();
                let first = floats.get_or_insert_with(|| actual.clone());
                assert!(*first == actual, "{tier} sigma {sigma}, floats");
            });
        }
    }

    /// Dividing in `f32` finds the integers' quotient for every sum of a box.
    #[test]
    fn averages_are_exact() {
        for size in (1..=MAX_BOX as u32).step_by(37).chain([2, 3, 4095, 4096]) {
            for quotient in 0..=255 {
                // Around each step of the quotient.
                for sum in (quotient * size).saturating_sub(size / 2 + 2)..(quotient * size) + 3 {
                    if sum <= 255 * size && (sum + size / 2) % size < 3 + size % 2 {
                        let expected = (sum + size / 2) / size;
                        let actual = <[u8; 4]>::average(sum as f32, size as f32);
                        assert_eq!(actual, expected as f32, "{sum} / {size}");
                    }
                }
            }
        }
    }

    #[test]
    fn no_kernel_without_a_spread() {
        for sigma in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(Kernel::new(sigma), None);
        }
    }
}
