//! Simple and normal loop filters (RFC 6386 section 15), as libwebp computes
//! them. `p` indexes the first pixel after the edge and `step` crosses it.

#[inline(always)]
fn sclip1(v: i32) -> i32 {
    v.clamp(-128, 127)
}

#[inline(always)]
fn sclip2(v: i32) -> i32 {
    v.clamp(-16, 15)
}

#[inline(always)]
fn clip1(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline(always)]
fn at(buf: &[u8], i: usize) -> i32 {
    i32::from(buf[i])
}

fn filter2(buf: &mut [u8], p: usize, step: usize) {
    let (p1, p0, q0, q1) = (
        at(buf, p - 2 * step),
        at(buf, p - step),
        at(buf, p),
        at(buf, p + step),
    );
    let a = 3 * (q0 - p0) + sclip1(p1 - q1);
    let a1 = sclip2((a + 4) >> 3);
    let a2 = sclip2((a + 3) >> 3);
    buf[p - step] = clip1(p0 + a2);
    buf[p] = clip1(q0 - a1);
}

fn needs_filter(buf: &[u8], p: usize, step: usize, t: i32) -> bool {
    let (p1, p0, q0, q1) = (
        at(buf, p - 2 * step),
        at(buf, p - step),
        at(buf, p),
        at(buf, p + step),
    );
    4 * (p0 - q0).abs() + (p1 - q1).abs() <= t
}

/// Simple filter along `len` pixels of an edge: `p` is the first pixel after
/// the edge, `step` crosses the edge and `advance` moves along it.
pub(super) fn simple(
    buf: &mut [u8],
    p: usize,
    step: usize,
    advance: usize,
    len: usize,
    thresh: i32,
) {
    let thresh2 = 2 * thresh + 1;
    for i in 0..len {
        let q = p + i * advance;
        if needs_filter(buf, q, step, thresh2) {
            filter2(buf, q, step);
        }
    }
}

/// Edge strengths of the normal filter.
#[derive(Clone, Copy)]
pub(super) struct Strength {
    pub thresh: i32,
    pub interior: i32,
    pub hev_thresh: i32,
}

/// Normal filter along `len` pixels of an edge (8 or 16); `macroblock_edge` selects the
/// six-tap variant used on macroblock boundaries.
pub(super) fn normal(
    buf: &mut [u8],
    p: usize,
    (step, advance, len): (usize, usize, usize),
    strength: Strength,
    macroblock_edge: bool,
) {
    let edge = &mut buf[p - 4 * step..];
    match (advance == 1, len == 16) {
        (true, true) => across_rows::<16>(edge, step, strength, macroblock_edge),
        (true, false) => across_rows::<8>(edge, step, strength, macroblock_edge),
        (false, true) => across_columns::<16>(edge, advance, strength, macroblock_edge),
        (false, false) => across_columns::<8>(edge, advance, strength, macroblock_edge),
    }
}

/// The eight pixels across an edge, `[p3, p2, p1, p0, q0, q1, q2, q3]`, at `LEN` places along it.
type Taps<const LEN: usize> = [[i16; LEN]; 8];

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// Filter the edge between the fourth and fifth of eight rows `stride` apart.
    fn across_rows<const LEN: usize>(
        rows: &mut [u8],
        stride: usize,
        strength: Strength,
        macroblock_edge: bool,
    ) {
        let mut taps: Taps<LEN> = [[0; LEN]; 8];
        for (k, tap) in taps.iter_mut().enumerate() {
            for (v, &b) in tap.iter_mut().zip(&rows[k * stride..k * stride + LEN]) {
                *v = i16::from(b);
            }
        }
        filter_taps(&mut taps, strength, macroblock_edge);
        for (k, tap) in taps.iter().enumerate().take(7).skip(1) {
            for (b, &v) in rows[k * stride..k * stride + LEN].iter_mut().zip(tap) {
                *b = v as u8;
            }
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// Filter the edge between the fourth and fifth of eight columns, in `LEN` rows `stride`
    /// apart.
    fn across_columns<const LEN: usize>(
        rows: &mut [u8],
        stride: usize,
        strength: Strength,
        macroblock_edge: bool,
    ) {
        let mut taps: Taps<LEN> = [[0; LEN]; 8];
        for i in 0..LEN {
            let row = &rows[i * stride..i * stride + 8];
            for k in 0..8 {
                taps[k][i] = i16::from(row[k]);
            }
        }
        filter_taps(&mut taps, strength, macroblock_edge);
        for i in 0..LEN {
            let row = &mut rows[i * stride..i * stride + 8];
            for k in 1..7 {
                row[k] = taps[k][i] as u8;
            }
        }
    }
}

/// The normal filter at every place along an edge, which the compiler does side by side: each
/// place computes both the filter for a high edge variance and the usual one, and keeps its own.
#[inline(always)]
#[allow(clippy::needless_range_loop)] // `i` is the lane, the inner index of `taps`.
fn filter_taps<const LEN: usize>(taps: &mut Taps<LEN>, strength: Strength, macroblock_edge: bool) {
    // Strengths are at most 2 * (63 + 4) + 1.
    let edge_limit = (2 * strength.thresh + 1) as i16;
    let (interior, hev_thresh) = (strength.interior as i16, strength.hev_thresh as i16);
    if macroblock_edge {
        for i in 0..LEN {
            let v: [i16; 8] = std::array::from_fn(|k| taps[k][i]);
            let on = applies(&v, edge_limit, interior);
            let high = high_variance(&v, hev_thresh);
            let [_, p2, p1, p0, q0, q1, q2, _] = v;
            let a = 3 * (q0 - p0) + clamp7(p1 - q1);
            let c = clamp7(a);
            let near = if high {
                clamp4((a + 4) >> 3)
            } else {
                (27 * c + 63) >> 7
            };
            let near_p = if high { clamp4((a + 3) >> 3) } else { near };
            let middle = if high { 0 } else { (18 * c + 63) >> 7 };
            let far = if high { 0 } else { (9 * c + 63) >> 7 };
            taps[1][i] = keep(on, clamp8(p2 + far), p2);
            taps[2][i] = keep(on, clamp8(p1 + middle), p1);
            taps[3][i] = keep(on, clamp8(p0 + near_p), p0);
            taps[4][i] = keep(on, clamp8(q0 - near), q0);
            taps[5][i] = keep(on, clamp8(q1 - middle), q1);
            taps[6][i] = keep(on, clamp8(q2 - far), q2);
        }
    } else {
        for i in 0..LEN {
            let v: [i16; 8] = std::array::from_fn(|k| taps[k][i]);
            let on = applies(&v, edge_limit, interior);
            let high = high_variance(&v, hev_thresh);
            let [_, _, p1, p0, q0, q1, _, _] = v;
            let a = 3 * (q0 - p0) + if high { clamp7(p1 - q1) } else { 0 };
            let near = clamp4((a + 4) >> 3);
            let near_p = clamp4((a + 3) >> 3);
            let outer = if high { 0 } else { (near + 1) >> 1 };
            taps[2][i] = keep(on, clamp8(p1 + outer), p1);
            taps[3][i] = keep(on, clamp8(p0 + near_p), p0);
            taps[4][i] = keep(on, clamp8(q0 - near), q0);
            taps[5][i] = keep(on, clamp8(q1 - outer), q1);
        }
    }
}

/// Whether the edge is weak enough to be a coding artifact.
#[inline(always)]
fn applies(v: &[i16; 8], edge_limit: i16, interior: i16) -> bool {
    let [p3, p2, p1, p0, q0, q1, q2, q3] = *v;
    // Without early exits, which would keep the places apart.
    (4 * (p0 - q0).abs() + (p1 - q1).abs() <= edge_limit)
        & ((p3 - p2).abs() <= interior)
        & ((p2 - p1).abs() <= interior)
        & ((p1 - p0).abs() <= interior)
        & ((q3 - q2).abs() <= interior)
        & ((q2 - q1).abs() <= interior)
        & ((q1 - q0).abs() <= interior)
}

#[inline(always)]
fn high_variance(v: &[i16; 8], threshold: i16) -> bool {
    let [_, _, p1, p0, q0, q1, _, _] = *v;
    ((p1 - p0).abs() > threshold) | ((q1 - q0).abs() > threshold)
}

#[inline(always)]
fn keep(on: bool, filtered: i16, original: i16) -> i16 {
    if on { filtered } else { original }
}

#[inline(always)]
fn clamp4(v: i16) -> i16 {
    v.clamp(-16, 15)
}

#[inline(always)]
fn clamp7(v: i16) -> i16 {
    v.clamp(-128, 127)
}

#[inline(always)]
fn clamp8(v: i16) -> i16 {
    v.clamp(0, 255)
}

#[cfg(test)]
mod tests {
    use bmux_cpu_dispatch::testing::for_each_tier;

    use super::*;

    /// The normal filter of RFC 6386 section 15.3 at one place.
    fn reference(v: [i32; 8], strength: Strength, macroblock_edge: bool) -> [i32; 8] {
        let [p3, p2, p1, p0, q0, q1, q2, q3] = v;
        let interior = |a: i32, b: i32| (a - b).abs() <= strength.interior;
        if 4 * (p0 - q0).abs() + (p1 - q1).abs() > 2 * strength.thresh + 1
            || !(interior(p3, p2) && interior(p2, p1) && interior(p1, p0))
            || !(interior(q3, q2) && interior(q2, q1) && interior(q1, q0))
        {
            return v;
        }
        let high = (p1 - p0).abs() > strength.hev_thresh || (q1 - q0).abs() > strength.hev_thresh;
        let byte = |v: i32| v.clamp(0, 255);
        let a = 3 * (q0 - p0);
        if high {
            let a = a + sclip1(p1 - q1);
            let (near_p, near_q) = (sclip2((a + 3) >> 3), sclip2((a + 4) >> 3));
            [p3, p2, p1, byte(p0 + near_p), byte(q0 - near_q), q1, q2, q3]
        } else if macroblock_edge {
            let a = sclip1(a + sclip1(p1 - q1));
            let [a1, a2, a3] = [27, 18, 9].map(|w| (w * a + 63) >> 7);
            let p = [p3, byte(p2 + a3), byte(p1 + a2), byte(p0 + a1)];
            let q = [byte(q0 - a1), byte(q1 - a2), byte(q2 - a3), q3];
            [p[0], p[1], p[2], p[3], q[0], q[1], q[2], q[3]]
        } else {
            let (near_p, near_q) = (sclip2((a + 3) >> 3), sclip2((a + 4) >> 3));
            let outer = (near_q + 1) >> 1;
            let p = [p3, p2, byte(p1 + outer), byte(p0 + near_p)];
            let q = [byte(q0 - near_q), byte(q1 - outer), q2, q3];
            [p[0], p[1], p[2], p[3], q[0], q[1], q[2], q[3]]
        }
    }

    #[test]
    fn every_tier_filters_edges_as_the_specification_does() {
        const STRIDE: usize = 24;
        let mut seed = 0x2545_f491_u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for round in 0..3000 {
            // From smooth, where every filter runs, to noise, near black, gray and white.
            let spread = [3, 9, 30, 256][round % 4];
            let base = [0, 100, 250][round % 3];
            let image: Vec<u8> = (0..STRIDE * STRIDE)
                .map(|_| (base + next() % spread).min(255) as u8)
                .collect();
            let strength = Strength {
                thresh: (next() % 68) as i32,
                interior: (next() % 64) as i32,
                hev_thresh: (next() % 3) as i32,
            };
            let macroblock_edge = round % 2 == 0;
            for (step, advance) in [(STRIDE, 1), (1, STRIDE)] {
                for len in [8, 16] {
                    let p = 4 * STRIDE + 4;
                    let mut expected = image.clone();
                    for i in 0..len {
                        let at = |k: usize| p + i * advance + k * step - 4 * step;
                        let v = std::array::from_fn(|k| i32::from(image[at(k)]));
                        let filtered = reference(v, strength, macroblock_edge);
                        for (k, v) in filtered.into_iter().enumerate() {
                            expected[at(k)] = v as u8;
                        }
                    }
                    for_each_tier(|tier| {
                        let mut actual = image.clone();
                        normal(
                            &mut actual,
                            p,
                            (step, advance, len),
                            strength,
                            macroblock_edge,
                        );
                        assert!(actual == expected, "{tier} step {step} length {len}");
                    });
                }
            }
        }
    }
}
