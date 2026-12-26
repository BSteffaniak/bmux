//! NeuQuant: Anthony Dekker's Kohonen-network colour quantizer (1994), with the
//! alpha handling from pngnq, as GIF encoders have long used it.
//!
//! Dekker, A. H. (1994). Kohonen neural networks for optimal colour quantization.
//! Network: Computation in Neural Systems, 5(3), 351-367.
//!
//! Training uses only `+ - * /`, absolute values and rounding, so its results are
//! the same on every system.

const CHANNELS: usize = 4;
/// Radius decreases by a factor of 1/30 each cycle.
const RADIUS_DEC: i32 = 30;
const ALPHA_BIAS_SHIFT: i32 = 10;
const INIT_ALPHA: i32 = 1 << ALPHA_BIAS_SHIFT;
const GAMMA: f64 = 1024.0;
const BETA: f64 = 1.0 / GAMMA;
const BETA_GAMMA: f64 = BETA * GAMMA;
/// Four primes near 500; no image length is assumed divisible by all of them.
const PRIMES: [usize; 4] = [499, 491, 478, 503];

#[derive(Clone, Copy)]
struct Neuron {
    r: f64,
    g: f64,
    b: f64,
    a: f64,
}

impl Neuron {
    /// Move towards `target` by `alpha`.
    fn approach(&mut self, alpha: f64, target: Self) {
        self.b -= alpha * (self.b - target.b);
        self.g -= alpha * (self.g - target.g);
        self.r -= alpha * (self.r - target.r);
        self.a -= alpha * (self.a - target.a);
    }
}

#[derive(Clone, Copy)]
struct Color {
    r: i32,
    g: i32,
    b: i32,
    a: i32,
}

/// A palette trained on an image's RGBA pixels, with a nearest-colour index.
pub(super) struct NeuQuant {
    network: Vec<Neuron>,
    colormap: Vec<Color>,
    netindex: [usize; 256],
    bias: Vec<f64>,
    freq: Vec<f64>,
    sample_factor: i32,
    netsize: usize,
}

impl NeuQuant {
    /// Train `colors` (64 to 256) entries on `pixels` (RGBA). `sample_factor` (1 to 30)
    /// trains on every n-th pixel: 1 is best, 10 a good compromise.
    pub(super) fn new(sample_factor: i32, colors: usize, pixels: &[u8]) -> Self {
        let freq = 1.0 / colors as f64;
        let mut quant = Self {
            network: (0..colors)
                .map(|i| {
                    let tmp = (i as f64) * 256.0 / (colors as f64);
                    // Dark entries start transparent.
                    let a = if i < 16 { i as f64 * 16.0 } else { 255.0 };
                    Neuron {
                        r: tmp,
                        g: tmp,
                        b: tmp,
                        a,
                    }
                })
                .collect(),
            colormap: vec![
                Color {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 255,
                };
                colors
            ],
            netindex: [0; 256],
            bias: vec![0.0; colors],
            freq: vec![freq; colors],
            sample_factor,
            netsize: colors,
        };
        quant.learn(pixels);
        quant.build_colormap();
        quant.build_netindex();
        quant
    }

    /// The palette as RGB triples.
    pub(super) fn color_map_rgb(&self) -> Vec<u8> {
        self.colormap
            .iter()
            .flat_map(|c| [c.r, c.g, c.b].map(|v| u8::try_from(v).unwrap_or(u8::MAX)))
            .collect()
    }

    /// The palette entry closest to an RGBA pixel.
    pub(super) fn index_of(&self, pixel: [u8; 4]) -> usize {
        let [r, g, b, a] = pixel;
        self.search_netindex(b, g, r, a)
    }

    /// Move the neighbours of neuron `i` within `rad` towards `target`, less the further away.
    fn alter_neighbour(&mut self, alpha: f64, rad: i32, i: i32, target: Neuron) {
        let lo = (i - rad).max(0);
        let hi = (i + rad).min(i32::try_from(self.netsize).unwrap_or(i32::MAX));
        let mut j = i + 1;
        let mut k = i - 1;
        let mut q = 0;
        while j < hi || k > lo {
            let rad_sq = f64::from(rad) * f64::from(rad);
            let alpha = (alpha * (rad_sq - f64::from(q) * f64::from(q))) / rad_sq;
            q += 1;
            if j < hi {
                self.neuron(j).approach(alpha, target);
                j += 1;
            }
            if k > lo {
                self.neuron(k).approach(alpha, target);
                k -= 1;
            }
        }
    }

    fn neuron(&mut self, i: i32) -> &mut Neuron {
        &mut self.network[usize::try_from(i).unwrap_or(0)]
    }

    /// Find the closest neuron (updating frequencies) and return the best one after bias.
    fn contest(&mut self, target: Neuron) -> i32 {
        let mut best_d = f64::MAX;
        let mut best_bias_d = best_d;
        let mut best_pos = 0;
        let mut best_bias_pos = -1;
        for (i, ((n, bias), freq)) in self
            .network
            .iter()
            .zip(&mut self.bias)
            .zip(&mut self.freq)
            .enumerate()
        {
            let mut dist = (n.b - target.b).abs();
            dist += (n.r - target.r).abs();
            if dist < best_d || dist < best_bias_d + *bias {
                dist += (n.g - target.g).abs();
                dist += (n.a - target.a).abs();
                if dist < best_d {
                    best_d = dist;
                    best_pos = i;
                }
                let bias_dist = dist - *bias;
                if bias_dist < best_bias_d {
                    best_bias_d = bias_dist;
                    best_bias_pos = i32::try_from(i).unwrap_or(-1);
                }
            }
            *freq -= BETA * *freq;
            *bias += BETA_GAMMA * *freq;
        }
        self.freq[best_pos] += BETA;
        self.bias[best_pos] -= BETA_GAMMA;
        best_bias_pos
    }

    fn learn(&mut self, pixels: &[u8]) {
        let netsize = i32::try_from(self.netsize).unwrap_or(i32::MAX);
        let init_rad = netsize / 8;
        let radius_bias_shift = 6;
        let radius_bias = 1 << radius_bias_shift;
        let mut bias_radius = init_rad * radius_bias;
        let alpha_dec = 30 + ((self.sample_factor - 1) / 3);
        let length = pixels.len() / CHANNELS;
        let sample_pixels = length / usize::try_from(self.sample_factor).unwrap_or(1).max(1);
        let cycles = match self.netsize >> 1 {
            n if n <= 100 => 100,
            n => n,
        };
        let delta = (sample_pixels / cycles).max(1);
        let mut alpha = INIT_ALPHA;
        let mut rad = bias_radius >> radius_bias_shift;
        if rad <= 1 {
            rad = 0;
        }
        let step = PRIMES
            .iter()
            .copied()
            .find(|&prime| !length.is_multiple_of(prime))
            .unwrap_or(PRIMES[3]);

        let mut pos = 0;
        let mut i = 0;
        while i < sample_pixels {
            let p = &pixels[CHANNELS * pos..][..CHANNELS];
            let target = Neuron {
                r: f64::from(p[0]),
                g: f64::from(p[1]),
                b: f64::from(p[2]),
                a: f64::from(p[3]),
            };
            let j = self.contest(target);
            let alpha_f = f64::from(alpha) / f64::from(INIT_ALPHA);
            self.neuron(j).approach(alpha_f, target);
            if rad > 0 {
                self.alter_neighbour(alpha_f, rad, j, target);
            }
            pos += step;
            while pos >= length {
                pos -= length;
            }
            i += 1;
            if i % delta == 0 {
                alpha -= alpha / alpha_dec;
                bias_radius -= bias_radius / RADIUS_DEC;
                rad = bias_radius >> radius_bias_shift;
                if rad <= 1 {
                    rad = 0;
                }
            }
        }
    }

    fn build_colormap(&mut self) {
        // `as` saturates out-of-range values (and maps NaN to 0) before the clamp.
        #[allow(clippy::cast_possible_truncation)]
        let channel = |v: f64| (v.round() as i32).clamp(0, 255);
        for (color, n) in self.colormap.iter_mut().zip(&self.network) {
            *color = Color {
                r: channel(n.r),
                g: channel(n.g),
                b: channel(n.b),
                a: channel(n.a),
            };
        }
    }

    /// Sort the palette by green (selection sort) and index the first entry per green value.
    fn build_netindex(&mut self) {
        let mut previous = 0;
        let mut start = 0;
        for i in 0..self.netsize {
            let mut small_pos = i;
            let mut small_val = self.colormap[i].g;
            let colors = self.colormap.iter().enumerate();
            for (j, color) in colors.take(self.netsize).skip(i + 1) {
                if color.g < small_val {
                    small_pos = j;
                    small_val = color.g;
                }
            }
            self.colormap.swap(i, small_pos);
            // Green is clamped to 0..=255.
            let small_val = usize::try_from(small_val).unwrap_or(0);
            if small_val != previous {
                self.netindex[previous] = (start + i) >> 1;
                for index in &mut self.netindex[previous + 1..small_val] {
                    *index = i;
                }
                previous = small_val;
                start = i;
            }
        }
        let max_pos = self.netsize - 1;
        self.netindex[previous] = (start + max_pos) >> 1;
        for index in &mut self.netindex[previous + 1..] {
            *index = max_pos;
        }
    }

    /// Search outwards from the entries with the pixel's green value.
    fn search_netindex(&self, b: u8, g: u8, r: u8, a: u8) -> usize {
        let mut best_d = 1 << 30;
        let mut best = 0;
        let mut i = self.netindex[usize::from(g)];
        let mut j = i.saturating_sub(1);
        let distance = |p: Color, best_d: i32| -> Option<i32> {
            let e = p.g - i32::from(g);
            let mut dist = e * e;
            if dist >= best_d {
                return None;
            }
            for (channel, value) in [(p.b, b), (p.r, r), (p.a, a)] {
                let e = channel - i32::from(value);
                dist += e * e;
                if dist >= best_d {
                    return Some(dist);
                }
            }
            Some(dist)
        };
        while i < self.netsize || j > 0 {
            if i < self.netsize {
                let Some(dist) = distance(self.colormap[i], best_d) else {
                    break;
                };
                if dist < best_d {
                    best_d = dist;
                    best = i;
                }
                i += 1;
            }
            if j > 0 {
                let Some(dist) = distance(self.colormap[j], best_d) else {
                    break;
                };
                if dist < best_d {
                    best_d = dist;
                    best = j;
                }
                j -= 1;
            }
        }
        best
    }
}
