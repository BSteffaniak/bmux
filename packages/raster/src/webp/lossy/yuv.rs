//! YUV 4:2:0 to RGB as libwebp outputs it by default: "fancy" upsampling
//! (a 9-3-3-1 bilinear filter of the four nearest chroma samples) and its
//! 14-bit fixed-point BT.601 conversion.

/// `v * coeff / 256`, as the high half of a sixteen-bit product so lanes stay narrow.
#[inline(always)]
const fn mult_hi(v: u8, coeff: u16) -> u16 {
    ((((v as u32) << 8) * coeff as u32) >> 16) as u16
}

/// `v / 64` as a sample.
#[inline(always)]
fn clip8(v: u16) -> u8 {
    (v >> 6).min(255) as u8
}

/// The sums before each subtraction fit sixteen bits, and a negative result is black.
#[inline(always)]
fn yuv_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    let y = mult_hi(y, 19077);
    [
        clip8((y + mult_hi(v, 26149)).saturating_sub(14234)),
        clip8((y + 8708).saturating_sub(mult_hi(u, 6419) + mult_hi(v, 13320))),
        clip8((y + mult_hi(u, 33050)).saturating_sub(17685)),
        255,
    ]
}

/// The two samples between chroma columns 0 and 1 of the nearer row (`n`) and the farther.
#[inline(always)]
fn upsample(n0: u8, n1: u8, f0: u8, f1: u8) -> [u8; 2] {
    let [n0, n1, f0, f1] = [n0, n1, f0, f1].map(u16::from);
    let avg = n0 + n1 + f0 + f1 + 8;
    let diag1 = (avg + 2 * (n1 + f0)) >> 3;
    let diag2 = (avg + 2 * (n0 + f1)) >> 3;
    [((diag1 + n0) >> 1) as u8, ((diag2 + n1) >> 1) as u8]
}

/// One upsampled chroma value for every luma column of a row, from the
/// nearer chroma row `near` and the farther row `far`.
#[inline(always)]
fn upsample_row(near: &[u8], far: &[u8], out: &mut [u8]) {
    const LANES: usize = 16;
    let width = out.len();
    let end = |x: usize| ((3 * u16::from(near[x]) + u16::from(far[x]) + 2) >> 2) as u8;
    out[0] = end(0);
    let pairs = (width - 1) / 2;
    let (near0, near1) = (&near[..pairs], &near[1..][..pairs]);
    let (far0, far1) = (&far[..pairs], &far[1..][..pairs]);
    let blocks = pairs / LANES;
    let (out_blocks, out_rest) = out[1..=2 * pairs].as_chunks_mut::<{ 2 * LANES }>();
    for ((((o, n0), n1), f0), f1) in out_blocks
        .iter_mut()
        .zip(near0.as_chunks::<LANES>().0)
        .zip(near1.as_chunks::<LANES>().0)
        .zip(far0.as_chunks::<LANES>().0)
        .zip(far1.as_chunks::<LANES>().0)
    {
        // Computed apart, then interleaved: both vectorize.
        let (mut left, mut right) = ([0; LANES], [0; LANES]);
        for i in 0..LANES {
            [left[i], right[i]] = upsample(n0[i], n1[i], f0[i], f1[i]);
        }
        for i in 0..LANES {
            o[2 * i] = left[i];
            o[2 * i + 1] = right[i];
        }
    }
    for (x, pair) in (blocks * LANES..).zip(out_rest.as_chunks_mut::<2>().0) {
        *pair = upsample(near0[x], near1[x], far0[x], far1[x]);
    }
    if width.is_multiple_of(2) {
        out[width - 1] = end(pairs);
    }
}

/// Planes of a decoded frame: luma and the two half-resolution chroma planes.
pub(super) struct Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub uv_stride: usize,
}

/// Convert the top-left `width` x `height` pixels to RGBA (alpha 255).
pub(super) fn to_rgba<'a>(planes: &Planes<'a>, width: usize, height: usize, rgba: &mut [u8]) {
    let chroma_rows = height.div_ceil(2);
    let mut u_row = vec![0; width];
    let mut v_row = vec![0; width];
    for (y, out) in rgba.chunks_exact_mut(width * 4).take(height).enumerate() {
        let near = y >> 1;
        let far = if y == 0 {
            0
        } else if y & 1 == 1 {
            (near + 1).min(chroma_rows - 1)
        } else {
            near - 1
        };
        let chroma_w = width.div_ceil(2);
        let stride = planes.uv_stride;
        let row =
            |plane: &'a [u8], r: usize| -> &'a [u8] { &plane[r * stride..r * stride + chroma_w] };
        convert_row(
            &planes.y[y * planes.y_stride..y * planes.y_stride + width],
            [row(planes.u, near), row(planes.u, far)],
            [row(planes.v, near), row(planes.v, far)],
            [&mut u_row, &mut v_row],
            out,
        );
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// One row of pixels from its luma and, for each chroma plane, the nearer and the farther
    /// row. `upsampled` is room for a row of each.
    fn convert_row(
        luma: &[u8],
        u: [&[u8]; 2],
        v: [&[u8]; 2],
        upsampled: [&mut [u8]; 2],
        out: &mut [u8],
    ) {
        let [u_row, v_row] = upsampled;
        upsample_row(u[0], u[1], u_row);
        upsample_row(v[0], v[1], v_row);
        let pixels = out.as_chunks_mut::<4>().0.iter_mut();
        for (px, ((&y, u), v)) in pixels.zip(luma.iter().zip(u_row).zip(v_row)) {
            *px = yuv_to_rgba(y, *u, *v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The conversion as libwebp states it, in wide arithmetic.
    #[test]
    fn narrow_arithmetic_converts_every_color_alike() {
        let hi = |v: u8, coeff: i32| (i32::from(v) * coeff) >> 8;
        let clip = |v: i32| (v >> 6).clamp(0, 255) as u8;
        for y in (0..=255).step_by(3) {
            for u in 0..=255 {
                for v in (0..=255).step_by(5) {
                    let luma = hi(y, 19077);
                    let expected = [
                        clip(luma + hi(v, 26149) - 14234),
                        clip(luma - hi(u, 6419) - hi(v, 13320) + 8708),
                        clip(luma + hi(u, 33050) - 17685),
                        255,
                    ];
                    assert_eq!(yuv_to_rgba(y, u, v), expected, "{y} {u} {v}");
                }
            }
        }
    }
}
