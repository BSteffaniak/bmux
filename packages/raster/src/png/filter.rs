//! PNG row filters (PNG 9.2): undo them when decoding, choose and apply them when encoding.

/// Reverse `filter` on `row` (the filtered bytes after the filter type byte) into `out`,
/// given the previous reconstructed row (zeros above the first row).
pub(crate) fn unfilter(
    filter: u8,
    bpp: usize,
    row: &[u8],
    prev: &[u8],
    out: &mut [u8],
) -> Result<(), &'static str> {
    debug_assert!(row.len() == out.len() && prev.len() == out.len());
    match filter {
        0 => out.copy_from_slice(row),
        2 => {
            for ((o, &r), &p) in out.iter_mut().zip(row).zip(prev) {
                *o = r.wrapping_add(p);
            }
        }
        1 | 3 | 4 => match bpp {
            1 => unfilter_pixels::<1>(filter, row, prev, out),
            2 => unfilter_pixels::<2>(filter, row, prev, out),
            3 if filter == 4 => unfilter_paeth_rgb(row, prev, out),
            3 => unfilter_pixels::<3>(filter, row, prev, out),
            4 if filter == 4 => unfilter_paeth_rgba(row, prev, out),
            4 => unfilter_pixels::<4>(filter, row, prev, out),
            6 => unfilter_pixels::<6>(filter, row, prev, out),
            _ => unfilter_pixels::<8>(filter, row, prev, out),
        },
        _ => return Err("invalid PNG filter type"),
    }
    Ok(())
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Sse41 = paeth_sse41::unfilter_rgb];
    fn unfilter_paeth_rgb(row: &[u8], prev: &[u8], out: &mut [u8]) {
        unfilter_pixels::<3>(4, row, prev, out);
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Sse41 = paeth_sse41::unfilter_rgba];
    fn unfilter_paeth_rgba(row: &[u8], prev: &[u8], out: &mut [u8]) {
        unfilter_pixels::<4>(4, row, prev, out);
    }
}

/// Undoing Paeth with a pixel's bytes side by side in a register. Each pixel needs the one
/// before it, so wider registers would not help; Sub and Average gain nothing from this.
#[cfg(target_arch = "x86_64")]
mod paeth_sse41 {
    use std::arch::x86_64::{
        __m128i, _mm_abs_epi16, _mm_add_epi8, _mm_add_epi16, _mm_blendv_epi8, _mm_cmpeq_epi16,
        _mm_cvtepu8_epi16, _mm_cvtsi32_si128, _mm_cvtsi128_si32, _mm_min_epi16, _mm_packus_epi16,
        _mm_setzero_si128, _mm_sub_epi16,
    };

    #[target_feature(enable = "sse4.1")]
    pub(super) fn unfilter_rgb(row: &[u8], prev: &[u8], out: &mut [u8]) {
        unfilter::<3>(row, prev, out);
    }

    #[target_feature(enable = "sse4.1")]
    pub(super) fn unfilter_rgba(row: &[u8], prev: &[u8], out: &mut [u8]) {
        unfilter::<4>(row, prev, out);
    }

    #[target_feature(enable = "sse4.1")]
    #[inline]
    fn unfilter<const BPP: usize>(row: &[u8], prev: &[u8], out: &mut [u8]) {
        let (row, prev) = (row.as_chunks::<BPP>().0, prev.as_chunks::<BPP>().0);
        let mut left = _mm_setzero_si128();
        let mut up_left = _mm_setzero_si128();
        for ((r, p), o) in row.iter().zip(prev).zip(out.as_chunks_mut::<BPP>().0) {
            let up = load(p);
            let along = _mm_sub_epi16(up, up_left);
            let down = _mm_sub_epi16(left, up_left);
            let from_left = _mm_abs_epi16(along);
            let from_up = _mm_abs_epi16(down);
            let from_up_left = _mm_abs_epi16(_mm_add_epi16(along, down));
            let least = _mm_min_epi16(from_left, _mm_min_epi16(from_up, from_up_left));
            let predicted = _mm_blendv_epi8(up_left, up, _mm_cmpeq_epi16(least, from_up));
            let predicted = _mm_blendv_epi8(predicted, left, _mm_cmpeq_epi16(least, from_left));
            // The bytes wrap on their own; the high ones stay zero.
            left = _mm_add_epi8(load(r), predicted);
            up_left = up;
            let bytes = _mm_cvtsi128_si32(_mm_packus_epi16(left, left)).to_le_bytes();
            o.copy_from_slice(&bytes[..BPP]);
        }
    }

    /// A pixel's bytes in 16-bit lanes, wide enough for the predictor's differences.
    #[target_feature(enable = "sse4.1")]
    #[inline]
    fn load<const BPP: usize>(pixel: &[u8; BPP]) -> __m128i {
        let mut bytes = [0; 4];
        bytes[..BPP].copy_from_slice(pixel);
        _mm_cvtepu8_epi16(_mm_cvtsi32_si128(i32::from_le_bytes(bytes)))
    }
}

/// Sub, Average and Paeth, one pixel of `BPP` bytes at a time with its neighbors in
/// registers (rows are whole pixels).
fn unfilter_pixels<const BPP: usize>(filter: u8, row: &[u8], prev: &[u8], out: &mut [u8]) {
    let mut left = [0_u8; BPP];
    let mut up_left = [0_u8; BPP];
    let pixels = row
        .as_chunks::<BPP>()
        .0
        .iter()
        .zip(prev.as_chunks::<BPP>().0)
        .zip(out.as_chunks_mut::<BPP>().0);
    match filter {
        1 => {
            for ((r, _), o) in pixels {
                for i in 0..BPP {
                    left[i] = r[i].wrapping_add(left[i]);
                }
                *o = left;
            }
        }
        3 => {
            for ((r, p), o) in pixels {
                for i in 0..BPP {
                    let average = ((u16::from(left[i]) + u16::from(p[i])) >> 1) as u8;
                    left[i] = r[i].wrapping_add(average);
                }
                *o = left;
            }
        }
        _ => {
            for ((r, p), o) in pixels {
                for i in 0..BPP {
                    left[i] = r[i].wrapping_add(paeth_select(left[i], p[i], up_left[i]));
                    up_left[i] = p[i];
                }
                *o = left;
            }
        }
    }
}

/// The Paeth predictor as PNG 9.4 states it.
#[cfg(test)]
fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let (a16, b16, c16) = (i16::from(a), i16::from(b), i16::from(c));
    let pa = (b16 - c16).abs();
    let pb = (a16 - c16).abs();
    let pc = (a16 + b16 - 2 * c16).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Row filter types, in the order adaptive selection tries them.
const ADAPTIVE: [u8; 4] = [2, 1, 3, 4];

/// Bytes per block of the cost and Paeth loops: lanes the compiler keeps in vector registers.
const LANES: usize = 32;

/// The sum of absolute signed byte values: adaptive selection's cost.
pub(crate) fn cost(bytes: &[u8]) -> u64 {
    let (blocks, rest) = bytes.as_chunks::<LANES>();
    let mut sum = 0_u64;
    for block in blocks {
        // At most 32 * 128: no overflow.
        let mut acc = 0_u32;
        for &b in block {
            // `|b as i8|` as the smaller of `b` and `-b`: an unsigned byte minimum and a
            // byte sum, which baseline SSE2 has (`pminub`, `psadbw`).
            acc += u32::from(b.min(b.wrapping_neg()));
        }
        sum += u64::from(acc);
    }
    sum + rest
        .iter()
        .map(|&b| u64::from((b as i8).unsigned_abs()))
        .sum::<u64>()
}

/// Bytes filtered and costed at a time by adaptive selection: a trial filter whose cost so
/// far already exceeds the best complete one is abandoned at the next segment boundary.
const SEGMENT: usize = 512;

/// Filter `row` into `out` with whichever of Up, Sub, Average and Paeth minimizes the sum of
/// absolute signed byte values (ties favor the later filter, Paeth last, but the first filter
/// leaving only zeros wins at once), returning the filter type. `scratch` (as long as `out`)
/// holds trial filterings.
pub(crate) fn filter_adaptive(
    bpp: usize,
    prev: &[u8],
    row: &[u8],
    out: &mut [u8],
    scratch: &mut [u8],
) -> u8 {
    if row == prev {
        // Up leaves only zeros, and is tried first.
        out.fill(0);
        return 2;
    }
    let mut best = (u64::MAX, 0);
    // The best filtering so far and the buffer for the next trial, swapped on improvement.
    let (mut kept, mut trial) = (&mut *out, &mut *scratch);
    let mut in_out = true;
    for filter in ADAPTIVE {
        // Filter and cost a segment at a time, giving up once this filter cannot win.
        let mut total = 0_u64;
        let mut start = 0;
        while start < row.len() && total <= best.0 {
            let end = (start + SEGMENT).min(row.len());
            total += filter_range(filter, bpp, prev, row, trial, start, end);
            start = end;
        }
        if start == row.len() && total <= best.0 {
            best = (total, filter);
            std::mem::swap(&mut kept, &mut trial);
            in_out = !in_out;
            if total == 0 {
                break;
            }
        }
    }
    // `in_out` tracks whether `kept` is `out`; otherwise the result is in `scratch`.
    if !in_out {
        out.copy_from_slice(scratch);
    }
    best.1
}

/// The Paeth predictor computed as a running minimum (the same choice as
/// [`paeth_predictor`]), which compiles to conditional selects.
#[inline]
fn paeth_select(a: u8, b: u8, c: u8) -> u8 {
    let (a16, b16, c16) = (i16::from(a), i16::from(b), i16::from(c));
    let pa = (b16 - c16).abs();
    let pb = (a16 - c16).abs();
    let pc = ((a16 - c16) + (b16 - c16)).abs();
    let (mut out, mut min) = (a, pa);
    if pb < min {
        min = pb;
        out = b;
    }
    if pc < min {
        out = c;
    }
    out
}

/// The Paeth predictor (the same choice as [`paeth_predictor`]) in eight-bit arithmetic and
/// selects only, so loops over it vectorize sixteen or thirty-two bytes at a time.
///
/// `pa = |b - c|` and `pb = |a - c|` are byte differences. `pc = |(a - c) + (b - c)|` is
/// `pa + pb` when `a` and `b` lie on the same side of `c` (saturating is safe: `pc` then
/// only needs to compare as no smaller than either) and `|pa - pb|` otherwise.
#[inline]
fn paeth_bytes(a: u8, b: u8, c: u8) -> u8 {
    let pa = b.abs_diff(c);
    let pb = a.abs_diff(c);
    let pc = if (a < c) == (b < c) {
        pa.saturating_add(pb)
    } else {
        pa.abs_diff(pb)
    };
    let b_or_c = if pb <= pc { b } else { c };
    if (pa <= pb) & (pa <= pc) { a } else { b_or_c }
}

#[cfg(test)]
pub(crate) fn apply(filter: u8, bpp: usize, prev: &[u8], row: &[u8], out: &mut [u8]) {
    filter_range(filter, bpp, prev, row, out, 0, row.len());
}

/// Filter the bytes `start..end` of the row only (the filters read the unfiltered row and
/// previous row, so any range can be filtered on its own), returning their [`cost`].
fn filter_range(
    filter: u8,
    bpp: usize,
    prev: &[u8],
    row: &[u8],
    out: &mut [u8],
    start: usize,
    end: usize,
) -> u64 {
    // Bytes of the first pixel have no left neighbor.
    let n = bpp.min(row.len());
    let first = start..end.min(n);
    for i in first.clone() {
        let up = prev[i];
        out[i] = row[i].wrapping_sub(match filter {
            1 => 0,
            3 => up >> 1,
            _ => up,
        });
    }
    let total = if first.is_empty() {
        0
    } else {
        cost(&out[first])
    };
    let start = start.max(n);
    if start >= end {
        return total;
    }
    total
        + filter_bytes(
            filter,
            &row[start..end],
            Neighbors {
                left: &row[start - n..end - n],
                up: &prev[start..end],
                up_left: &prev[start - n..end - n],
            },
            &mut out[start..end],
        )
}

/// The bytes a filter predicts each byte of a range from, each as long as the range.
#[derive(Clone, Copy)]
struct Neighbors<'a> {
    left: &'a [u8],
    up: &'a [u8],
    up_left: &'a [u8],
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma = avx2::filter_bytes, Sse41 = sse41::filter_bytes];
    /// Apply `filter` to `cur`, whose bytes all have their `near` neighbors, returning the
    /// [`cost`] of `out`.
    fn filter_bytes(filter: u8, cur: &[u8], near: Neighbors<'_>, out: &mut [u8]) -> u64 {
        match filter {
            1 => {
                for ((o, &r), &l) in out.iter_mut().zip(cur).zip(near.left) {
                    *o = r.wrapping_sub(l);
                }
            }
            2 => {
                for ((o, &r), &p) in out.iter_mut().zip(cur).zip(near.up) {
                    *o = r.wrapping_sub(p);
                }
            }
            3 => {
                for (((o, &r), &l), &p) in out.iter_mut().zip(cur).zip(near.left).zip(near.up) {
                    // The floor of the mean without widening.
                    *o = r.wrapping_sub((l & p) + ((l ^ p) >> 1));
                }
            }
            _ => {
                let (out, out_rest) = out.as_chunks_mut::<LANES>();
                let (cur, cur_rest) = cur.as_chunks::<LANES>();
                let (left, left_rest) = near.left.as_chunks::<LANES>();
                let (up, up_rest) = near.up.as_chunks::<LANES>();
                let (up_left, up_left_rest) = near.up_left.as_chunks::<LANES>();
                for ((((o, c), l), u), d) in out.iter_mut().zip(cur).zip(left).zip(up).zip(up_left)
                {
                    for j in 0..LANES {
                        o[j] = c[j].wrapping_sub(paeth_bytes(l[j], u[j], d[j]));
                    }
                }
                for ((((o, &r), &a), &b), &c) in out_rest
                    .iter_mut()
                    .zip(cur_rest)
                    .zip(left_rest)
                    .zip(up_rest)
                    .zip(up_left_rest)
                {
                    *o = r.wrapping_sub(paeth_bytes(a, b, c));
                }
            }
        }
        cost(out)
    }
}

/// The filters with intrinsics: left to itself the compiler widens the comparisons and the
/// cost, and newer instructions gain nothing. Each tier's module names its register's
/// operations alike.
#[cfg(target_arch = "x86_64")]
macro_rules! filters {
    ($feature:literal, $lanes:literal) => {
        use super::Neighbors;

        /// [`super::filter_bytes`].
        #[target_feature(enable = $feature)]
        pub(super) fn filter_bytes(
            filter: u8,
            cur: &[u8],
            near: Neighbors<'_>,
            out: &mut [u8],
        ) -> u64 {
            match filter {
                // Closures take on the features of the function they are in.
                1 => filter_with(cur, near, out, |left, _, _| left, |left, _, _| left),
                2 => filter_with(cur, near, out, |_, up, _| up, |_, up, _| up),
                3 => filter_with(
                    cur,
                    near,
                    out,
                    |l, u, _| average(l, u),
                    |l, u, _| (l & u) + ((l ^ u) >> 1),
                ),
                _ => filter_with(cur, near, out, |l, u, d| paeth(l, u, d), super::paeth_bytes),
            }
        }

        /// Subtract what `predict` makes of the neighbors (`predict_byte` for a tail shorter
        /// than a register) and sum the cost.
        #[target_feature(enable = $feature)]
        #[inline]
        fn filter_with(
            cur: &[u8],
            near: Neighbors<'_>,
            out: &mut [u8],
            predict: impl Fn(Reg, Reg, Reg) -> Reg,
            predict_byte: impl Fn(u8, u8, u8) -> u8,
        ) -> u64 {
            let (cur, cur_rest) = cur.as_chunks::<$lanes>();
            let (left, left_rest) = near.left.as_chunks::<$lanes>();
            let (up, up_rest) = near.up.as_chunks::<$lanes>();
            let (up_left, up_left_rest) = near.up_left.as_chunks::<$lanes>();
            let (out, out_rest) = out.as_chunks_mut::<$lanes>();
            let mut sum = zero();
            for ((((o, c), l), u), d) in out.iter_mut().zip(cur).zip(left).zip(up).zip(up_left) {
                let value = sub(load(c), predict(load(l), load(u), load(d)));
                // The sums stay in 64-bit lanes: no overflow.
                sum = add_u64(sum, sum_bytes(abs(value), zero()));
                store(o, value);
            }
            let mut sums = [0; $lanes];
            store(&mut sums, sum);
            let mut total = sums
                .as_chunks()
                .0
                .iter()
                .map(|&lane| u64::from_le_bytes(lane))
                .sum();
            for ((((o, &r), &a), &b), &c) in out_rest
                .iter_mut()
                .zip(cur_rest)
                .zip(left_rest)
                .zip(up_rest)
                .zip(up_left_rest)
            {
                *o = r.wrapping_sub(predict_byte(a, b, c));
                total += u64::from(o.cast_signed().unsigned_abs());
            }
            total
        }

        #[target_feature(enable = $feature)]
        #[inline]
        fn load(bytes: &[u8; $lanes]) -> Reg {
            // SAFETY: `bytes` is a register's length of readable bytes; the load needs no
            // alignment.
            // simulation-safe: only what is loaded reaches a result, not the address.
            unsafe { load_unaligned(bytes.as_ptr().cast()) }
        }

        #[target_feature(enable = $feature)]
        #[inline]
        fn store(bytes: &mut [u8; $lanes], value: Reg) {
            // SAFETY: `bytes` is a register's length of writable bytes; the store needs no
            // alignment.
            unsafe { store_unaligned(bytes.as_mut_ptr().cast(), value) }
        }

        /// The mean rounded down: `mean_up` rounds up, by the low bit of the sum.
        #[target_feature(enable = $feature)]
        #[inline]
        fn average(left: Reg, up: Reg) -> Reg {
            sub(mean_up(left, up), and(xor(left, up), splat(1)))
        }

        /// [`super::paeth_bytes`].
        #[target_feature(enable = $feature)]
        #[inline]
        fn paeth(a: Reg, b: Reg, c: Reg) -> Reg {
            let (a_below, b_below) = (saturating_sub(c, a), saturating_sub(c, b));
            let pa = or(b_below, saturating_sub(b, c));
            let pb = or(a_below, saturating_sub(a, c));
            let same_side = equal(equal(a_below, zero()), equal(b_below, zero()));
            let apart = or(saturating_sub(pa, pb), saturating_sub(pb, pa));
            let pc = select(apart, saturating_add(pa, pb), same_side);
            let least = min(pb, pc);
            let b_or_c = select(c, b, equal(least, pb));
            select(b_or_c, a, equal(min(least, pa), pa))
        }
    };
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::{
        __m256i as Reg, _mm256_abs_epi8 as abs, _mm256_add_epi64 as add_u64,
        _mm256_adds_epu8 as saturating_add, _mm256_and_si256 as and, _mm256_avg_epu8 as mean_up,
        _mm256_blendv_epi8 as select, _mm256_cmpeq_epi8 as equal,
        _mm256_loadu_si256 as load_unaligned, _mm256_min_epu8 as min, _mm256_or_si256 as or,
        _mm256_sad_epu8 as sum_bytes, _mm256_set1_epi8 as splat, _mm256_setzero_si256 as zero,
        _mm256_storeu_si256 as store_unaligned, _mm256_sub_epi8 as sub,
        _mm256_subs_epu8 as saturating_sub, _mm256_xor_si256 as xor,
    };

    filters!("avx2", 32);
}

#[cfg(target_arch = "x86_64")]
mod sse41 {
    use std::arch::x86_64::{
        __m128i as Reg, _mm_abs_epi8 as abs, _mm_add_epi64 as add_u64,
        _mm_adds_epu8 as saturating_add, _mm_and_si128 as and, _mm_avg_epu8 as mean_up,
        _mm_blendv_epi8 as select, _mm_cmpeq_epi8 as equal, _mm_loadu_si128 as load_unaligned,
        _mm_min_epu8 as min, _mm_or_si128 as or, _mm_sad_epu8 as sum_bytes, _mm_set1_epi8 as splat,
        _mm_setzero_si128 as zero, _mm_storeu_si128 as store_unaligned, _mm_sub_epi8 as sub,
        _mm_subs_epu8 as saturating_sub, _mm_xor_si128 as xor,
    };

    filters!("sse4.1", 16);
}

#[cfg(test)]
mod tests {
    use bmux_cpu_dispatch::testing::{assert_tiers_equal, for_each_tier};

    use super::*;

    #[test]
    fn every_filter_round_trips_at_every_pixel_size() {
        for bpp in [1, 2, 3, 4, 6, 8] {
            let width = 7 * bpp;
            let prev: Vec<u8> = (0..width).map(|i| (i * 37 + 11) as u8).collect();
            let row: Vec<u8> = (0..width).map(|i| (i * i * 13 + 5) as u8).collect();
            for filter in 1..=4 {
                let mut filtered = vec![0; width];
                apply(filter, bpp, &prev, &row, &mut filtered);
                let mut restored = vec![0; width];
                unfilter(filter, bpp, &filtered, &prev, &mut restored).unwrap();
                assert_eq!(restored, row, "filter {filter} bpp {bpp}");
            }
            let mut filtered = vec![0; width];
            let chosen = filter_adaptive(bpp, &prev, &row, &mut filtered, &mut vec![0; width]);
            let mut restored = vec![0; width];
            unfilter(chosen, bpp, &filtered, &prev, &mut restored).unwrap();
            assert_eq!(restored, row);
        }
        assert!(unfilter(5, 1, &[0], &[0], &mut [0]).is_err());
    }

    /// Rows longer than an adaptive segment, filtered in pieces, still round-trip, and
    /// adaptive selection picks the filter with the least cost over the whole row.
    #[test]
    fn segmented_filtering_round_trips_and_picks_the_cheapest() {
        let mut seed = 0x2545_f491_u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for bpp in [1, 3, 4, 8] {
            // Rows are whole pixels.
            for pixels in [1, SEGMENT / bpp - 1, SEGMENT / bpp, SEGMENT / bpp + 1, 777] {
                let width = pixels * bpp;
                let prev: Vec<u8> = (0..width).map(|_| next() as u8).collect();
                // Smooth rows (a gradient plus noise) make each filter win somewhere.
                let row: Vec<u8> = (0..width)
                    .map(|i| (i / bpp) as u8 ^ (next() % 4) as u8)
                    .collect();
                let mut costs = Vec::new();
                for filter in 1..=4 {
                    let mut filtered = vec![0; width];
                    apply(filter, bpp, &prev, &row, &mut filtered);
                    let mut restored = vec![0; width];
                    unfilter(filter, bpp, &filtered, &prev, &mut restored).unwrap();
                    assert_eq!(restored, row, "filter {filter} bpp {bpp} width {width}");
                    costs.push((cost(&filtered), filter));
                }
                let mut filtered = vec![0; width];
                let chosen = filter_adaptive(bpp, &prev, &row, &mut filtered, &mut vec![0; width]);
                let mut restored = vec![0; width];
                unfilter(chosen, bpp, &filtered, &prev, &mut restored).unwrap();
                assert_eq!(restored, row);
                let least = costs.iter().map(|&(c, _)| c).min().unwrap();
                assert_eq!(cost(&filtered), least, "bpp {bpp} width {width}");
            }
        }
    }

    #[test]
    fn every_tier_unfilters_alike() {
        let mut seed = 0x2545_f491_u32;
        let mut noise = |len: usize, mask: u8| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed as u8 & mask
                })
                .collect()
        };
        let mut inputs = Vec::new();
        for bpp in [1, 2, 3, 4, 6, 8] {
            for pixels in [1, 2, 5, 4096] {
                // Full-range differences, and small ones that tie.
                for mask in [255, 3] {
                    let (row, prev) = (noise(pixels * bpp, mask), noise(pixels * bpp, mask));
                    inputs.extend((0..=4).map(|filter| (filter, bpp, row.clone(), prev.clone())));
                }
            }
        }
        assert_tiers_equal(
            |(filter, bpp, row, prev)| {
                let mut out = vec![0; row.len()];
                unfilter(*filter, *bpp, row, prev, &mut out).unwrap();
                out
            },
            inputs,
        );
    }

    /// Every tier filters alike and costs what it wrote, over Paeth inputs with every `a` and
    /// `b` for many `c`, and over lengths around a register.
    #[test]
    fn every_tier_filters_alike() {
        let all: Vec<u8> = (0..65536 * 2).map(|i| (i / 2 % 256) as u8).collect();
        let pairs: Vec<u8> = (0..65536 * 2).map(|i| (i / 512) as u8).collect();
        let cur: Vec<u8> = (0..all.len()).map(|i| (i * i * 13 + i / 7) as u8).collect();
        let run = |filter, up_left: &[u8], len: usize| {
            let mut out = vec![0; len];
            let near = Neighbors {
                left: &all[..len],
                up: &pairs[..len],
                up_left: &up_left[..len],
            };
            let total = filter_bytes(filter, &cur[..len], near, &mut out);
            assert_eq!(total, cost(&out));
            (total, out)
        };
        for c in (0..=255).step_by(3) {
            let up_left = vec![c; all.len()];
            let expected: Vec<u8> = (0..all.len())
                .map(|i| cur[i].wrapping_sub(paeth_predictor(all[i], pairs[i], c)))
                .collect();
            for_each_tier(|tier| assert!(run(4, &up_left, all.len()).1 == expected, "{tier} {c}"));
        }
        for filter in 1..=4 {
            assert_tiers_equal(
                |&len| run(filter, &cur, len),
                [0, 1, 31, 32, 33, 63, 64, 95, 512, 4099],
            );
        }
    }

    #[test]
    fn branch_free_paeth_matches_the_definition() {
        for a in 0..=255 {
            for b in 0..=255 {
                for c in 0..=255 {
                    assert_eq!(paeth_select(a, b, c), paeth_predictor(a, b, c));
                    assert_eq!(paeth_bytes(a, b, c), paeth_predictor(a, b, c));
                }
            }
        }
    }
}
