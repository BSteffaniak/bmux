//! Balanced line breaking for `flex-wrap: balance`: the line count is the greedy count (or
//! the requested minimum), and items are split to minimize the sum of squared line lengths
//! (a monotone dynamic program solved by divide and conquer). Zero-sized items stick to the
//! end of the preceding line when they fit.

const INFEASIBLE: f64 = f64::INFINITY;

fn to_size(value: f32) -> f64 {
    f64::from(value).clamp(0.0, f64::from(f32::MAX))
}

struct LineSizes {
    /// Prefix sums of `size + gap`, and whether the item is zero-sized.
    sums: Vec<(f64, bool)>,
    gap: f64,
    limit: f64,
}

impl LineSizes {
    const fn item_count(&self) -> usize {
        self.sums.len()
    }

    fn is_zero_item(&self, index: usize) -> bool {
        self.sums.get(index).is_some_and(|s| s.1)
    }

    fn line_size(&self, start: usize, end: usize) -> f64 {
        let before = if start == 0 {
            0.0
        } else {
            self.sums[start - 1].0
        };
        self.sums[end].0 - before - self.gap
    }

    fn line_cost(&self, start: usize, end: usize) -> f64 {
        let size = self.line_size(start, end);
        if end > start && size > self.limit {
            return INFEASIBLE;
        }
        size * size
    }

    /// The greedy line count of every suffix.
    fn suffix_greedy_line_counts(&self) -> Vec<u32> {
        let count = self.item_count();
        let mut counts = vec![0u32; count + 1];
        let mut line_end = count;
        for start in (0..count).rev() {
            while line_end > start + 1 && self.line_size(start, line_end - 1) > self.limit {
                line_end -= 1;
            }
            counts[start] = 1 + counts[line_end];
        }
        counts
    }

    /// For each start, the last item that still fits on its line.
    fn fit_ends(&self) -> Vec<u32> {
        let count = self.item_count();
        let mut ends = Vec::with_capacity(count);
        let mut fit_end = 0;
        for start in 0..count {
            if fit_end < start {
                fit_end = start;
            }
            while fit_end + 1 < count && self.line_size(start, fit_end + 1) <= self.limit {
                fit_end += 1;
            }
            ends.push(u32::try_from(fit_end).unwrap_or(u32::MAX));
        }
        ends
    }
}

struct Row<'a> {
    sizes: &'a LineSizes,
    fit_ends: &'a [u32],
    prev: &'a [f64],
    nonzero_ends: &'a [u32],
    max_end: usize,
}

/// One row of the dynamic program for starts `start_lo..=start_hi`, whose optimal break
/// columns lie in `col_lo..col_hi` (monotone in the start).
fn fill_row(
    row: &Row<'_>,
    cur: &mut [f64],
    opts: &mut [u32],
    (start_lo, start_hi): (usize, usize),
    (col_lo, col_hi): (usize, usize),
) {
    if start_lo > start_hi {
        return;
    }
    let start = start_lo + (start_hi - start_lo) / 2;
    let first_col =
        col_lo + row.nonzero_ends[col_lo..col_hi].partition_point(|&end| (end as usize) < start);
    let mut min_cost = INFEASIBLE;
    let mut min_col = None;
    for col in first_col..col_hi {
        let end = row.nonzero_ends[col] as usize;
        let cost = row.sizes.line_cost(start, end);
        if cost == INFEASIBLE {
            break;
        }
        let total = cost + row.prev[end + 1];
        if total <= min_cost {
            min_cost = total;
            min_col = Some(col);
        }
    }
    let mut min_end = min_col.map(|col| row.nonzero_ends[col] as usize);
    let zero_end = (row.fit_ends[start] as usize).min(row.max_end);
    if row.sizes.is_zero_item(zero_end + 1) {
        let cost = row.sizes.line_cost(start, zero_end) + row.prev[zero_end + 1];
        if cost < min_cost
            || ((cost - min_cost).abs() <= f64::EPSILON && min_end.is_none_or(|end| end < zero_end))
        {
            min_cost = cost;
            min_end = Some(zero_end);
        }
    }
    cur[start] = min_cost;
    opts[start] = u32::try_from(min_end.unwrap_or(start)).unwrap_or(u32::MAX);
    if start > start_lo {
        let hi = min_col.map_or(col_hi, |col| col + 1);
        fill_row(row, cur, opts, (start_lo, start - 1), (col_lo, hi));
    }
    if start < start_hi {
        let lo = min_col.unwrap_or(first_col);
        fill_row(row, cur, opts, (start + 1, start_hi), (lo, col_hi));
    }
}

/// The number of items on each balanced line.
pub fn balanced_line_item_counts(
    item_sizes: &[f32],
    line_limit: f32,
    gap: f32,
    min_line_count: usize,
) -> Vec<usize> {
    let count = item_sizes.len();
    if count == 0 {
        return Vec::new();
    }
    let gap = to_size(gap);
    let limit = f64::from(line_limit);
    let mut sums = Vec::with_capacity(count);
    let mut sum = 0.0;
    for &size in item_sizes {
        let size = to_size(size);
        sum += size + gap;
        sums.push((sum, size == 0.0));
    }
    let sizes = LineSizes { sums, gap, limit };
    let suffix_greedy = sizes.suffix_greedy_line_counts();
    let line_count = (suffix_greedy[0] as usize).max(min_line_count.clamp(1, count));
    if line_count == count {
        return vec![1; count];
    }
    let fit_ends = sizes.fit_ends();
    let nonzero_ends: Vec<u32> = (0..count - 1)
        .filter(|&end| !sizes.is_zero_item(end + 1))
        .map(|end| u32::try_from(end).unwrap_or(u32::MAX))
        .collect();
    let mut prev: Vec<f64> = (0..count)
        .map(|start| sizes.line_cost(start, count - 1))
        .collect();
    let mut cur = vec![INFEASIBLE; count];
    let mut opts = vec![0u32; (line_count - 1) * count];
    for lines in 2..=line_count {
        let max_end = count - lines;
        let mut first_start = 0;
        while first_start < max_end && suffix_greedy[first_start] as usize > lines {
            cur[first_start] = INFEASIBLE;
            first_start += 1;
        }
        let col_hi = nonzero_ends.partition_point(|&end| (end as usize) <= max_end);
        let row = Row {
            sizes: &sizes,
            fit_ends: &fit_ends,
            prev: &prev,
            nonzero_ends: &nonzero_ends,
            max_end,
        };
        let opts_row = &mut opts[(lines - 2) * count..(lines - 1) * count];
        fill_row(
            &row,
            &mut cur,
            opts_row,
            (first_start, max_end),
            (0, col_hi),
        );
        std::mem::swap(&mut prev, &mut cur);
    }
    let mut counts = Vec::with_capacity(line_count);
    let mut start = 0;
    for lines in (2..=line_count).rev() {
        let end = opts[(lines - 2) * count + start] as usize;
        counts.push(end - start + 1);
        start = end + 1;
    }
    counts.push(count - start);
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_sized_items_stick_to_the_previous_line() {
        assert_eq!(
            balanced_line_item_counts(&[70.0, 0.0, 20.0], 100.0, 10.0, 1),
            [2, 1]
        );
        assert_eq!(
            balanced_line_item_counts(&[150.0, 0.0, 30.0], 100.0, 0.0, 1),
            [1, 2]
        );
        assert_eq!(
            balanced_line_item_counts(&[70.0, 0.0, 0.0], 100.0, 0.0, 2),
            [2, 1]
        );
    }

    #[test]
    fn balances_lines() {
        // Greedy gives [3, 1]; balanced gives [2, 2].
        assert_eq!(balanced_line_item_counts(&[30.0; 4], 100.0, 0.0, 1), [2, 2]);
    }
}
