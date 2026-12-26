//! Moving a selection by pages and to the ends of a list whose rows may be disabled.

/// The row a page key selects, or `None` when the selection cannot move that way.
///
/// A page is the viewport less one row of overlap, and at least one row. The selection lands
/// on the last enabled row within that page, or, when the page holds only disabled rows, on
/// the first enabled row after it. Without a selection, the first enabled row is chosen.
pub fn page(
    len: usize,
    current: Option<usize>,
    forward: bool,
    viewport: u64,
    height: impl Fn(usize) -> u64,
    enabled: impl Fn(usize) -> bool,
) -> Option<usize> {
    let Some(current) = current.filter(|&row| row < len) else {
        return first(len, enabled);
    };
    let step = viewport.saturating_sub(1).max(1);
    let mut passed = 0_u64;
    let mut target = None;
    for distance in 1..len {
        let row = if forward {
            current.checked_add(distance).filter(|&row| row < len)
        } else {
            current.checked_sub(distance)
        };
        let Some(row) = row else { break };
        passed = passed.saturating_add(height(row));
        if passed > step && target.is_some() {
            break;
        }
        if enabled(row) {
            target = Some(row);
        }
    }
    target
}

/// The first enabled row.
pub fn first(len: usize, enabled: impl Fn(usize) -> bool) -> Option<usize> {
    (0..len).find(|&row| enabled(row))
}

/// The last enabled row.
pub fn last(len: usize, enabled: impl Fn(usize) -> bool) -> Option<usize> {
    (0..len).rev().find(|&row| enabled(row))
}

#[cfg(test)]
mod tests {
    use super::{first, last, page};

    #[test]
    fn pages_keep_one_row_of_overlap_and_stop_at_the_ends() {
        let next = |current, forward| page(30, Some(current), forward, 6, |_| 1, |_| true);
        assert_eq!(next(0, true), Some(5));
        assert_eq!(next(27, true), Some(29));
        assert_eq!(next(29, true), None);
        assert_eq!(next(7, false), Some(2));
        assert_eq!(next(2, false), Some(0));
        assert_eq!(next(0, false), None);
    }

    #[test]
    fn pages_skip_disabled_rows_both_ways() {
        let next = |current, forward, disabled: &[usize]| {
            page(
                12,
                Some(current),
                forward,
                4,
                |_| 1,
                |row| !disabled.contains(&row),
            )
        };
        assert_eq!(next(0, true, &[3]), Some(2), "the page's last enabled row");
        assert_eq!(
            next(0, true, &[1, 2, 3, 4]),
            Some(5),
            "past a disabled page"
        );
        assert_eq!(next(6, false, &[3, 4, 5]), Some(2));
        assert_eq!(next(8, true, &[9, 10, 11]), None);
    }

    #[test]
    fn tall_rows_count_their_height_and_tiny_viewports_move_one_row() {
        assert_eq!(page(9, Some(0), true, 7, |_| 3, |_| true), Some(2));
        assert_eq!(page(9, Some(0), true, 2, |_| 3, |_| true), Some(1));
        assert_eq!(page(9, Some(4), false, 0, |_| 1, |_| true), Some(3));
    }

    #[test]
    fn missing_selections_and_empty_lists_are_safe() {
        assert_eq!(page(3, None, false, 5, |_| 1, |row| row > 0), Some(1));
        assert_eq!(page(3, Some(9), true, 5, |_| 1, |_| true), Some(0));
        assert_eq!(page(0, Some(0), true, 5, |_| 1, |_| true), None);
        assert_eq!(first(3, |row| row == 1), Some(1));
        assert_eq!(last(3, |row| row == 1), Some(1));
        assert_eq!(last(0, |_| true), None);
    }
}
