//! Simple and normal loop filters (RFC 6386 section 15), as libwebp computes
//! them. `p` indexes the first pixel after the edge and `step` crosses it.

#[inline]
fn sclip1(v: i32) -> i32 {
    v.clamp(-128, 127)
}

#[inline]
fn sclip2(v: i32) -> i32 {
    v.clamp(-16, 15)
}

#[inline]
fn clip1(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline]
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

// The normal filter works on the taps `[p3, p2, p1, p0, q0, q1, q2, q3]`.

fn tap_filter2(v: &mut [i32; 8]) {
    let (p1, p0, q0, q1) = (v[2], v[3], v[4], v[5]);
    let a = 3 * (q0 - p0) + sclip1(p1 - q1);
    v[3] = i32::from(clip1(p0 + sclip2((a + 3) >> 3)));
    v[4] = i32::from(clip1(q0 - sclip2((a + 4) >> 3)));
}

fn tap_filter4(v: &mut [i32; 8]) {
    let (p1, p0, q0, q1) = (v[2], v[3], v[4], v[5]);
    let a = 3 * (q0 - p0);
    let a1 = sclip2((a + 4) >> 3);
    let a2 = sclip2((a + 3) >> 3);
    let a3 = (a1 + 1) >> 1;
    v[2] = i32::from(clip1(p1 + a3));
    v[3] = i32::from(clip1(p0 + a2));
    v[4] = i32::from(clip1(q0 - a1));
    v[5] = i32::from(clip1(q1 - a3));
}

fn tap_filter6(v: &mut [i32; 8]) {
    let (p2, p1, p0, q0, q1, q2) = (v[1], v[2], v[3], v[4], v[5], v[6]);
    let a = sclip1(3 * (q0 - p0) + sclip1(p1 - q1));
    let a1 = (27 * a + 63) >> 7;
    let a2 = (18 * a + 63) >> 7;
    let a3 = (9 * a + 63) >> 7;
    v[1] = i32::from(clip1(p2 + a3));
    v[2] = i32::from(clip1(p1 + a2));
    v[3] = i32::from(clip1(p0 + a1));
    v[4] = i32::from(clip1(q0 - a1));
    v[5] = i32::from(clip1(q1 - a2));
    v[6] = i32::from(clip1(q2 - a3));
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

/// Whether the normal filter applies, from the taps `[p3, p2, p1, p0, q0, q1, q2, q3]`.
fn needs_filter2(v: &[i32; 8], t: i32, it: i32) -> bool {
    let [p3, p2, p1, p0, q0, q1, q2, q3] = *v;
    4 * (p0 - q0).abs() + (p1 - q1).abs() <= t
        && (p3 - p2).abs() <= it
        && (p2 - p1).abs() <= it
        && (p1 - p0).abs() <= it
        && (q3 - q2).abs() <= it
        && (q2 - q1).abs() <= it
        && (q1 - q0).abs() <= it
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

/// Normal filter along `len` pixels of an edge; `macroblock_edge` selects the
/// six-tap variant used on macroblock boundaries.
pub(super) fn normal(
    buf: &mut [u8],
    p: usize,
    (step, advance, len): (usize, usize, usize),
    strength: Strength,
    macroblock_edge: bool,
) {
    let thresh2 = 2 * strength.thresh + 1;
    for i in 0..len {
        let first = p + i * advance - 4 * step;
        let taps = &mut buf[first..=first + 7 * step];
        let mut v: [i32; 8] = std::array::from_fn(|k| i32::from(taps[k * step]));
        if !needs_filter2(&v, thresh2, strength.interior) {
            continue;
        }
        let hev =
            (v[2] - v[3]).abs() > strength.hev_thresh || (v[5] - v[4]).abs() > strength.hev_thresh;
        if hev {
            tap_filter2(&mut v);
        } else if macroblock_edge {
            tap_filter6(&mut v);
        } else {
            tap_filter4(&mut v);
        }
        for k in 1..7 {
            taps[k * step] = v[k] as u8;
        }
    }
}
