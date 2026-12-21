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
            3 => unfilter_pixels::<3>(filter, row, prev, out),
            4 => unfilter_pixels::<4>(filter, row, prev, out),
            6 => unfilter_pixels::<6>(filter, row, prev, out),
            _ => unfilter_pixels::<8>(filter, row, prev, out),
        },
        _ => return Err("invalid PNG filter type"),
    }
    Ok(())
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
            apply_range(filter, bpp, prev, row, trial, start, end);
            total += cost(&trial[start..end]);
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
    apply_range(filter, bpp, prev, row, out, 0, row.len());
}

/// [`apply`] for the bytes `start..end` of the row only (the filters read the unfiltered
/// row and previous row, so any range can be filtered on its own).
fn apply_range(
    filter: u8,
    bpp: usize,
    prev: &[u8],
    row: &[u8],
    out: &mut [u8],
    start: usize,
    end: usize,
) {
    // Bytes of the first pixel have no left neighbor.
    let n = bpp.min(row.len());
    for i in start..end.min(n) {
        let up = prev[i];
        out[i] = row[i].wrapping_sub(match filter {
            1 => 0,
            3 => up >> 1,
            _ => up,
        });
    }
    let start = start.max(n);
    if start >= end {
        return;
    }
    let out = &mut out[start..end];
    let cur = &row[start..end];
    let left = &row[start - n..end - n];
    let up = &prev[start..end];
    let up_left = &prev[start - n..end - n];
    match filter {
        1 => {
            for ((o, &r), &l) in out.iter_mut().zip(cur).zip(left) {
                *o = r.wrapping_sub(l);
            }
        }
        2 => {
            for ((o, &r), &p) in out.iter_mut().zip(cur).zip(up) {
                *o = r.wrapping_sub(p);
            }
        }
        3 => {
            for (((o, &r), &l), &p) in out.iter_mut().zip(cur).zip(left).zip(up) {
                // The floor of the mean without widening.
                *o = r.wrapping_sub((l & p) + ((l ^ p) >> 1));
            }
        }
        _ => {
            let (out, out_rest) = out.as_chunks_mut::<LANES>();
            let (cur, cur_rest) = cur.as_chunks::<LANES>();
            let (left, left_rest) = left.as_chunks::<LANES>();
            let (up, up_rest) = up.as_chunks::<LANES>();
            let (up_left, up_left_rest) = up_left.as_chunks::<LANES>();
            for ((((o, c), l), u), d) in out.iter_mut().zip(cur).zip(left).zip(up).zip(up_left) {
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
}

#[cfg(test)]
mod tests {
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
