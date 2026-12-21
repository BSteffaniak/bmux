//! YUV 4:2:0 to RGB as libwebp outputs it by default: "fancy" upsampling
//! (a 9-3-3-1 bilinear filter of the four nearest chroma samples) and its
//! 14-bit fixed-point BT.601 conversion.

#[inline]
const fn mult_hi(v: i32, coeff: i32) -> i32 {
    (v * coeff) >> 8
}

#[inline]
const fn clip8(v: i32) -> u8 {
    if v & !0x3fff == 0 {
        (v >> 6) as u8
    } else if v < 0 {
        0
    } else {
        255
    }
}

#[inline]
fn yuv_to_rgba(y: u8, u: i32, v: i32) -> [u8; 4] {
    let y = mult_hi(i32::from(y), 19077);
    [
        clip8(y + mult_hi(v, 26149) - 14234),
        clip8(y - mult_hi(u, 6419) - mult_hi(v, 13320) + 8708),
        clip8(y + mult_hi(u, 33050) - 17685),
        255,
    ]
}

/// One upsampled chroma value for every luma column of a row, from the
/// nearer chroma row `near` and the farther row `far`.
fn upsample_row(near: &[u8], far: &[u8], width: usize, out: &mut [i32]) {
    let n = |x: usize| i32::from(near[x]);
    let f = |x: usize| i32::from(far[x]);
    out[0] = (3 * n(0) + f(0) + 2) >> 2;
    let pairs = (width - 1) / 2;
    let windows = near.windows(2).zip(far.windows(2)).take(pairs);
    for ((n, f), pair) in windows.zip(out[1..].as_chunks_mut::<2>().0.iter_mut()) {
        let (n0, n1, f0, f1) = (
            i32::from(n[0]),
            i32::from(n[1]),
            i32::from(f[0]),
            i32::from(f[1]),
        );
        let avg = n0 + n1 + f0 + f1 + 8;
        let diag1 = (avg + 2 * (n1 + f0)) >> 3;
        let diag2 = (avg + 2 * (n0 + f1)) >> 3;
        pair[0] = (diag1 + n0) >> 1;
        pair[1] = (diag2 + n1) >> 1;
    }
    if width.is_multiple_of(2) {
        let last = (width - 1) / 2;
        out[width - 1] = (3 * n(last) + f(last) + 2) >> 2;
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
    let mut u_row = vec![0i32; width];
    let mut v_row = vec![0i32; width];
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
        upsample_row(row(planes.u, near), row(planes.u, far), width, &mut u_row);
        upsample_row(row(planes.v, near), row(planes.v, far), width, &mut v_row);
        let luma = &planes.y[y * planes.y_stride..y * planes.y_stride + width];
        let pixels = out.as_chunks_mut::<4>().0.iter_mut();
        for (px, ((&y, &u), &v)) in pixels.zip(luma.iter().zip(&u_row).zip(&v_row)) {
            *px = yuv_to_rgba(y, u, v);
        }
    }
}
