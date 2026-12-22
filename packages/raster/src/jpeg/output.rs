//! Turning decoded MCU rows into output pixels: upsampling of subsampled
//! components ("fancy" triangle filtering, with rows held back until the next
//! MCU row supplies their neighbours) and color conversion.

use super::frame::{ColorSpace, Component, Frame, MAX_COMPONENTS, Ratio};

/// Output row geometry for one image.
#[derive(Clone, Copy)]
pub(super) struct Rows {
    pub(super) width: usize,
    /// Samples per decoded row (the width rounded up to whole MCUs).
    pub(super) padded: usize,
    /// MCU rows in the image.
    pub(super) mcu_rows: usize,
}

impl Rows {
    pub(super) fn new(frame: &Frame<'_>, mcu_rows: usize) -> Self {
        let width = frame.width;
        let padded = match frame.ratio {
            Ratio::None | Ratio::V => width.div_ceil(8) * 8,
            Ratio::H | Ratio::Hv => width.div_ceil(16) * 16,
            Ratio::Generic(h, _) => width.div_ceil(h * 8) * (h * 8),
        };
        Self {
            width,
            padded,
            mcu_rows,
        }
    }
}

fn corrupt() -> String {
    "corrupt JPEG component geometry".to_owned()
}

impl Frame<'_> {
    /// Convert the samples of MCU row `i` (and rows held back from the previous
    /// one) into `pixels`, starting at `*written`.
    pub(super) fn emit_rows(
        &mut self,
        pixels: &mut [u8],
        i: usize,
        rows: Rows,
        written: &mut usize,
        scratch: &mut [i16],
    ) -> Result<(), String> {
        let output = self.output;
        let channels = output.components();
        let vertical = self
            .components
            .iter()
            .any(|c| matches!(c.ratio, Ratio::Hv | Ratio::V));
        let mut count = self.components.len();
        if channels < count && output == ColorSpace::Luma {
            count = channels;
        }
        let input = self.input;
        let mut emit = |rows_out: usize, samples: [&[i16]; MAX_COMPONENTS]| -> Result<(), String> {
            let Some(rest) = pixels.get_mut(*written..) else {
                return Ok(());
            };
            for (row, out) in rest
                .chunks_exact_mut(rows.width * channels)
                .take(rows_out)
                .enumerate()
            {
                let mut planes: [&[i16]; MAX_COMPONENTS] = [&[]; MAX_COMPONENTS];
                for (plane, source) in planes.iter_mut().zip(samples).take(count) {
                    *plane = source
                        .get(row * rows.padded..(row + 1) * rows.padded)
                        .ok_or("missing JPEG samples")?;
                }
                convert(&planes, input, output, out, rows.width)?;
                *written += rows.width * channels;
            }
            Ok(())
        };
        if self.sampled && output != ColorSpace::Luma {
            for component in &mut self.components {
                upsample(component, rows.mcu_rows, i, scratch, vertical)?;
            }
            if vertical {
                if i > 0 {
                    let mut samples: [&[i16]; MAX_COMPONENTS] = [&[]; MAX_COMPONENTS];
                    for (s, c) in samples.iter_mut().zip(&self.components) {
                        *s = &c.held;
                    }
                    emit(self.row_factor * self.v_max, samples)?;
                }
                for component in &mut self.components {
                    if component.ratio != Ratio::H {
                        let size = component.v * component.width_stride * component.ratio.samples();
                        let start = component
                            .samples
                            .len()
                            .checked_sub(size)
                            .ok_or_else(corrupt)?;
                        if size == 0 || component.held.len() != size {
                            return Err(corrupt());
                        }
                        component.held.copy_from_slice(&component.samples[start..]);
                    }
                }
            }
            let mut samples: [&[i16]; MAX_COMPONENTS] = [&[]; MAX_COMPONENTS];
            for (s, c) in samples.iter_mut().zip(&self.components) {
                *s = if c.ratio == Ratio::None {
                    &c.samples
                } else {
                    &c.upsampled
                };
            }
            let last_held = vertical && i != rows.mcu_rows.saturating_sub(1);
            emit(
                (8 - usize::from(last_held)) * self.row_factor * self.v_max,
                samples,
            )?;
        } else {
            let mut samples: [&[i16]; MAX_COMPONENTS] = [&[]; MAX_COMPONENTS];
            for (s, c) in samples.iter_mut().zip(&self.components) {
                *s = &c.samples;
            }
            let factor = match self.ratio {
                Ratio::Generic(_, v) => v,
                _ => 1,
            };
            emit(8 * factor * self.row_factor, samples)?;
        }
        Ok(())
    }
}

fn upsample(
    component: &mut Component,
    mcu_rows: usize,
    i: usize,
    scratch: &mut [i16],
    vertical: bool,
) -> Result<(), String> {
    let stride = component.width_stride;
    match component.ratio {
        Ratio::V | Ratio::Hv => {
            let filter = if component.ratio == Ratio::V {
                vertical_filter
            } else {
                hv_filter
            };
            let written = stride * component.ratio.samples();
            if stride == 0 {
                return Err(corrupt());
            }
            if i > 0 {
                // The previous MCU row's last row, now that the row below is known.
                let below = component.samples.get(..stride).ok_or_else(corrupt)?;
                let dest = component.held.get_mut(..written).ok_or_else(corrupt)?;
                filter(&component.row, &component.row_up, below, scratch, dest)?;
            }
            let rows = component.samples.len() / stride;
            if component.samples.len() != rows * stride * component.v {
                return Err(corrupt());
            }
            let mut dest_start = 0;
            for pos in 0..rows {
                let samples = &component.samples;
                let current = row(samples, stride, pos)?;
                let (up, down): (&[i16], &[i16]) = if i == 0 && pos == 0 {
                    (row(samples, stride, pos)?, row(samples, stride, pos + 1)?)
                } else if i > 0 && pos == 0 {
                    (&component.row, row(samples, stride, pos + 1)?)
                } else if i == mcu_rows.saturating_sub(1) && pos == rows - 1 {
                    (row(samples, stride, pos - 1)?, row(samples, stride, pos)?)
                } else if pos > 0 && pos < rows - 1 {
                    (
                        row(samples, stride, pos - 1)?,
                        row(samples, stride, pos + 1)?,
                    )
                } else {
                    // Hold the last row back until the next MCU row arrives.
                    let previous = row(samples, stride, pos - 1)?;
                    if component.row_up.len() != stride || component.row.len() != stride {
                        return Err(corrupt());
                    }
                    component.row_up.copy_from_slice(previous);
                    component.row.copy_from_slice(current);
                    break;
                };
                let dest = component
                    .upsampled
                    .get_mut(dest_start..dest_start + written)
                    .ok_or_else(corrupt)?;
                dest_start += written;
                filter(current, up, down, scratch, dest)?;
            }
        }
        Ratio::H => {
            let len = component.samples.len() * 2;
            if len > component.upsampled.len() {
                component
                    .upsampled
                    .try_reserve_exact(len - component.upsampled.len())
                    .map_err(|_| "JPEG decoding buffers exceed available memory".to_owned())?;
            }
            component.upsampled.resize(len, 0);
            if vertical {
                let held = component.held.len();
                let start = len.checked_sub(held).ok_or_else(corrupt)?;
                component
                    .held
                    .copy_from_slice(&component.upsampled[start..]);
            }
            if stride == 0 {
                return Err(corrupt());
            }
            for (row, out) in component
                .samples
                .chunks_exact(stride)
                .zip(component.upsampled.chunks_exact_mut(stride * 2))
            {
                horizontal(row, out);
            }
        }
        Ratio::Generic(h, v) => {
            if stride == 0 || h == 0 {
                return Err(corrupt());
            }
            for (row, out) in component
                .samples
                .chunks_exact(stride)
                .zip(component.upsampled.chunks_exact_mut(stride * h * v))
            {
                for target in out.chunks_exact_mut(stride * h) {
                    for (&sample, run) in row.iter().zip(target.chunks_exact_mut(h)) {
                        run.fill(sample);
                    }
                }
            }
        }
        Ratio::None => {}
    }
    Ok(())
}

fn row(samples: &[i16], stride: usize, r: usize) -> Result<&[i16], String> {
    samples
        .get(r * stride..(r + 1) * stride)
        .ok_or_else(corrupt)
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Ssse3];
    /// Double the width: each output pair weights its nearest input 3:1.
    fn horizontal(input: &[i16], output: &mut [i16]) {
        let n = input.len();
        if n < 3 || output.len() != 2 * n {
            return;
        }
        output[0] = input[0];
        output[1] = (input[0] * 3 + input[1] + 2) >> 2;
        for (pair, window) in output[2..]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(input.windows(3))
        {
            let near = 3 * window[1] + 2;
            pair[0] = (near + window[0]) >> 2;
            pair[1] = (near + window[2]) >> 2;
        }
        output[2 * n - 2] = (3 * input[n - 1] + input[n - 2] + 2) >> 2;
        output[2 * n - 1] = input[n - 1];
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Ssse3];
    /// Double the height: rows above and below `input`, weighting it 3:1.
    fn vertical_filter(
        input: &[i16],
        up: &[i16],
        down: &[i16],
        _scratch: &mut [i16],
        output: &mut [i16],
    ) -> Result<(), String> {
        let n = input.len();
        if up.len() != n || down.len() != n || output.len() != 2 * n {
            return Err(corrupt());
        }
        let (top, bottom) = output.split_at_mut(n);
        for ((t, &x), &u) in top.iter_mut().zip(input).zip(up) {
            *t = (3 * x + 2 + u) >> 2;
        }
        for ((b, &x), &d) in bottom.iter_mut().zip(input).zip(down) {
            *b = (3 * x + 2 + d) >> 2;
        }
        Ok(())
    }
}

fn hv_filter(
    input: &[i16],
    up: &[i16],
    down: &[i16],
    scratch: &mut [i16],
    output: &mut [i16],
) -> Result<(), String> {
    let n = input.len();
    if output.len() != 4 * n {
        return Err(corrupt());
    }
    let scratch = scratch.get_mut(..2 * n).ok_or_else(corrupt)?;
    vertical_filter(input, up, down, &mut [], scratch)?;
    let (top, bottom) = scratch.split_at(n);
    let (out_top, out_bottom) = output.split_at_mut(2 * n);
    horizontal(top, out_top);
    horizontal(bottom, out_bottom);
    Ok(())
}

/// Blend two 8-bit values as `a * b / 255`, rounded.
#[inline(always)]
const fn blend(a: u8, b: u8) -> u8 {
    let t = a as i32 * b as i32 + 128;
    ((t + (t >> 8)) >> 8) as u8
}

/// One row of planes into one row of output samples.
fn convert(
    planes: &[&[i16]; MAX_COMPONENTS],
    input: ColorSpace,
    output: ColorSpace,
    out: &mut [u8],
    width: usize,
) -> Result<(), String> {
    let row = |p: usize| planes[p].get(..width);
    match (input, output) {
        (ColorSpace::Rgb, ColorSpace::Rgb) => {
            if let (Some(r), Some(g), Some(b)) = (row(0), row(1), row(2)) {
                for (((px, &r), &g), &b) in
                    out.as_chunks_mut::<3>().0.iter_mut().zip(r).zip(g).zip(b)
                {
                    *px = [r as u8, g as u8, b as u8];
                }
            }
        }
        (ColorSpace::YCbCr | ColorSpace::Luma, ColorSpace::Luma) => {
            if let Some(y) = row(0) {
                for (o, &y) in out.iter_mut().zip(y) {
                    *o = y as u8;
                }
            }
        }
        (ColorSpace::YCbCr, ColorSpace::Rgb) => {
            ycbcr_row(planes, out, width);
        }
        (ColorSpace::Ycck, ColorSpace::Rgb) => {
            ycbcr_row(planes, out, width);
            if let Some(k) = row(3) {
                for (px, &k) in out.as_chunks_mut::<3>().0.iter_mut().zip(k) {
                    let k = k as u8;
                    for channel in px {
                        *channel = blend(255 - *channel, k);
                    }
                }
            }
        }
        (ColorSpace::Cmyk, ColorSpace::Rgb) => {
            if let (Some(c), Some(m), Some(y), Some(k)) = (row(0), row(1), row(2), row(3)) {
                for ((((px, &c), &m), &y), &k) in out
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(c)
                    .zip(m)
                    .zip(y)
                    .zip(k)
                {
                    let k = k as u8;
                    *px = [blend(c as u8, k), blend(m as u8, k), blend(y as u8, k)];
                }
            }
        }
        (ColorSpace::Bands(2), _) => {
            if let (Some(a), Some(b), Some(target)) = (row(0), row(1), out.get_mut(..width * 2)) {
                for ((px, &a), &b) in target.as_chunks_mut::<2>().0.iter_mut().zip(a).zip(b) {
                    *px = [a as u8, b as u8];
                }
            }
        }
        (ColorSpace::Bands(_), _) => {
            return Err("unsupported JPEG component count".to_owned());
        }
        (ColorSpace::Luma, ColorSpace::Rgb) => {
            if let Some(y) = row(0) {
                for (px, &y) in out.as_chunks_mut::<3>().0.iter_mut().zip(y) {
                    px.fill(y as u8);
                }
            }
        }
        _ => return Err("unsupported JPEG color conversion".to_owned()),
    }
    Ok(())
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Ssse3];
    /// BT.601 full-range YCbCr to RGB in 14-bit fixed point.
    fn ycbcr_row(planes: &[&[i16]; MAX_COMPONENTS], out: &mut [u8], width: usize) {
        let (Some(y), Some(cb), Some(cr), Some(out)) = (
            planes[0].get(..width),
            planes[1].get(..width),
            planes[2].get(..width),
            out.get_mut(..width * 3),
        ) else {
            return;
        };
        // Sixteen pixels at a time vectorize; the tail goes one by one.
        const LANES: usize = 16;
        let (pixels, tail) = out.as_chunks_mut::<{ 3 * LANES }>();
        let (y, y_tail) = y.as_chunks::<LANES>();
        let (cb, cb_tail) = cb.as_chunks::<LANES>();
        let (cr, cr_tail) = cr.as_chunks::<LANES>();
        for (px, ((y, cb), cr)) in pixels.iter_mut().zip(y.iter().zip(cb).zip(cr)) {
            // Interleaved stores of whole lanes vectorize (as st3 on aarch64).
            for i in 0..LANES {
                let [r, g, b] = ycbcr(y[i], cb[i], cr[i]);
                px[3 * i] = r;
                px[3 * i + 1] = g;
                px[3 * i + 2] = b;
            }
        }
        for (((px, &y), &cb), &cr) in tail
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(y_tail)
            .zip(cb_tail)
            .zip(cr_tail)
        {
            *px = ycbcr(y, cb, cr);
        }
    }
}

#[inline(always)]
fn ycbcr(y: i16, cb: i16, cr: i16) -> [u8; 3] {
    const Y: i32 = 16384;
    const CR_R: i32 = 22970;
    const CB_B: i32 = 29032;
    const CR_G: i32 = -11700;
    const CB_G: i32 = -5638;
    const ROUND: i32 = (1 << 13) - 1;
    let y = i32::from(y) * Y + ROUND;
    let cb = i32::from(cb.wrapping_sub(128));
    let cr = i32::from(cr.wrapping_sub(128));
    let r = (y + cr * CR_R) >> 14;
    let g = (y + cr * CR_G + cb * CB_G) >> 14;
    let b = (y + cb * CB_B) >> 14;
    [
        r.clamp(0, 255) as u8,
        g.clamp(0, 255) as u8,
        b.clamp(0, 255) as u8,
    ]
}
