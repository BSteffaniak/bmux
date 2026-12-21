//! A spatial index of a layer's items (display items, fragments) by the rows they span.
//!
//! Items are bucketed into fixed bands of layer px. Items spanning many bands (page-tall
//! wrappers) are kept aside and checked on every query, so no item is stored more than a few
//! times and a query costs what the visible bands hold.

/// Band height in CSS px.
const BAND: f32 = 256.0;

/// Items spanning more bands than this are kept in the tall list.
const MAX_SPAN: i64 = 8;

/// The items of one layer by vertical extent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RowIndex {
    /// The first band's number.
    first: i64,
    /// Items by band.
    bands: Vec<Vec<u32>>,
    /// Items spanning many bands, with their extents.
    tall: Vec<(u32, f32, f32)>,
}

#[allow(clippy::cast_possible_truncation)]
// Band numbers of document positions are far inside i64.
fn band(y: f32) -> i64 {
    (y / BAND).floor() as i64
}

impl RowIndex {
    /// Index items given as `(item, top, bottom)` in layer px.
    #[must_use]
    pub fn new(items: &[(u32, f32, f32)]) -> Self {
        let finite = |&&(_, top, bottom): &&(u32, f32, f32)| top.is_finite() && bottom.is_finite();
        let mut first = i64::MAX;
        let mut last = i64::MIN;
        for &(_, top, bottom) in items.iter().filter(finite) {
            let (a, b) = (band(top), band(bottom.max(top)));
            if b - a <= MAX_SPAN {
                first = first.min(a);
                last = last.max(b);
            }
        }
        let mut index = Self {
            first: if first == i64::MAX { 0 } else { first },
            bands: Vec::new(),
            tall: Vec::new(),
        };
        if first <= last {
            let count = usize::try_from(last - first + 1).unwrap_or(0);
            index.bands = vec![Vec::new(); count];
        }
        for &(item, top, bottom) in items {
            if !(top.is_finite() && bottom.is_finite()) {
                index.tall.push((item, f32::NEG_INFINITY, f32::INFINITY));
                continue;
            }
            let (a, b) = (band(top), band(bottom.max(top)));
            if b - a > MAX_SPAN {
                index.tall.push((item, top, bottom.max(top)));
                continue;
            }
            for number in a..=b {
                if let Some(slot) = usize::try_from(number - index.first)
                    .ok()
                    .and_then(|slot| index.bands.get_mut(slot))
                {
                    slot.push(item);
                }
            }
        }
        index
    }

    /// Add the items that may lie within `top..bottom` (layer px) to `out`, unsorted and
    /// possibly more than once.
    pub fn query(&self, top: f32, bottom: f32, out: &mut Vec<u32>) {
        if !matches!(
            top.partial_cmp(&bottom),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
        ) {
            return;
        }
        for &(item, from, to) in &self.tall {
            if from <= bottom && to >= top {
                out.push(item);
            }
        }
        let (a, b) = (band(top).max(self.first), band(bottom));
        for number in a..=b {
            match usize::try_from(number - self.first)
                .ok()
                .and_then(|slot| self.bands.get(slot))
            {
                Some(slot) => out.extend_from_slice(slot),
                None => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(index: &RowIndex, top: f32, bottom: f32) -> Vec<u32> {
        let mut out = Vec::new();
        index.query(top, bottom, &mut out);
        out.sort_unstable();
        out.dedup();
        out
    }

    #[test]
    fn queries_return_every_item_in_range() {
        let items = [
            (0, 0.0, 10.0),
            (1, 300.0, 320.0),
            (2, -600.0, -500.0),
            (3, 0.0, 100_000.0),
            (4, 1000.0, 1300.0),
        ];
        let index = RowIndex::new(&items);
        assert_eq!(found(&index, 0.0, 5.0), vec![0, 3]);
        assert_eq!(found(&index, 310.0, 1100.0), vec![1, 3, 4]);
        assert_eq!(found(&index, -550.0, -540.0), vec![2]);
        assert_eq!(found(&index, 5000.0, 6000.0), vec![3]);
        assert_eq!(found(&index, 200_000.0, 300_000.0), Vec::<u32>::new());
        assert_eq!(found(&index, 10.0, 0.0), Vec::<u32>::new());
    }
}
