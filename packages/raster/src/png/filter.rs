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

/// The sum of absolute signed byte values: adaptive selection's cost.
fn cost(bytes: &[u8]) -> u64 {
    bytes
        .chunks(64)
        .map(|chunk| {
            let sum: u32 = chunk
                .iter()
                .map(|&b| u32::from((b as i8).unsigned_abs()))
                .sum();
            u64::from(sum)
        })
        .sum()
}

/// Filter `row` into `out` with whichever of Up, Sub, Average and Paeth minimizes the sum of
/// absolute signed byte values (ties favor the later filter, Paeth last), returning the
/// filter type.
pub(crate) fn filter_adaptive(bpp: usize, prev: &[u8], row: &[u8], out: &mut [u8]) -> u8 {
    let mut best = (u64::MAX, 0);
    for filter in ADAPTIVE {
        apply(filter, bpp, prev, row, out);
        let cost = cost(out);
        if cost <= best.0 {
            best = (cost, filter);
            if cost == 0 {
                return filter;
            }
        }
    }
    if best.1 != 4 {
        apply(best.1, bpp, prev, row, out);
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

/// The Paeth predictor written with selects only (the same choice as
/// [`paeth_predictor`]), so loops over it vectorize.
#[inline]
fn paeth_bytes(a: u8, b: u8, c: u8) -> u8 {
    let (a16, b16, c16) = (i16::from(a), i16::from(b), i16::from(c));
    let pa = (b16 - c16).abs();
    let pb = (a16 - c16).abs();
    let pc = (a16 + b16 - 2 * c16).abs();
    let b_or_c = if pb <= pc { b } else { c };
    if pa <= pb && pa <= pc { a } else { b_or_c }
}

fn apply(filter: u8, bpp: usize, prev: &[u8], row: &[u8], out: &mut [u8]) {
    let n = bpp.min(row.len());
    let (head, tail) = out.split_at_mut(n);
    match filter {
        1 => {
            head.copy_from_slice(&row[..n]);
            for ((o, &r), &left) in tail.iter_mut().zip(&row[n..]).zip(row) {
                *o = r.wrapping_sub(left);
            }
        }
        2 => {
            for ((o, &r), &p) in out.iter_mut().zip(row).zip(prev) {
                *o = r.wrapping_sub(p);
            }
        }
        3 => {
            for ((o, &r), &p) in head.iter_mut().zip(row).zip(prev) {
                *o = r.wrapping_sub(p >> 1);
            }
            for (((o, &r), &left), &p) in tail.iter_mut().zip(&row[n..]).zip(row).zip(&prev[n..]) {
                // The floor of the mean without widening.
                *o = r.wrapping_sub((left & p) + ((left ^ p) >> 1));
            }
        }
        _ => {
            for ((o, &r), &p) in head.iter_mut().zip(row).zip(prev) {
                *o = r.wrapping_sub(p);
            }
            for ((((o, &r), &left), &p), &up_left) in tail
                .iter_mut()
                .zip(&row[n..])
                .zip(row)
                .zip(&prev[n..])
                .zip(prev)
            {
                *o = r.wrapping_sub(paeth_bytes(left, p, up_left));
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
            let chosen = filter_adaptive(bpp, &prev, &row, &mut filtered);
            let mut restored = vec![0; width];
            unfilter(chosen, bpp, &filtered, &prev, &mut restored).unwrap();
            assert_eq!(restored, row);
        }
        assert!(unfilter(5, 1, &[0], &[0], &mut [0]).is_err());
    }

    #[test]
    fn branch_free_paeth_matches_the_definition() {
        for a in 0..=255 {
            for b in (0..=255).step_by(3) {
                for c in (0..=255).step_by(5) {
                    assert_eq!(paeth_select(a, b, c), paeth_predictor(a, b, c));
                    assert_eq!(paeth_bytes(a, b, c), paeth_predictor(a, b, c));
                }
            }
        }
    }
}
