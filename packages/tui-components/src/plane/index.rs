//! A deterministic spatial index over item rectangles.
//!
//! Items are bucketed in a uniform grid of square world cells. A bucket lists the items whose
//! rectangle touches that grid cell, keyed `(row, column)` in a `BTreeMap`, so one grid row of a
//! query is one ordered range lookup. A query is first clamped to the grid cells that hold any
//! item, then visits only the buckets it overlaps; the items it *examines* (exact rectangle
//! tests) are those in its buckets, which scales with what is near the query rather than with
//! the total item count. [`PlaneQueryStats`] reports that count.
//!
//! Every query returns items in index order: the order in which they were first inserted. Index
//! order is paint order, so the topmost item at a point is the last one in that order.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use super::geometry::{ItemId, WorldBounds, WorldRect};

/// Work done by the most recent query of a [`PlaneIndex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlaneQueryStats {
    /// Grid buckets visited.
    pub buckets: usize,
    /// Items whose rectangle was tested exactly.
    pub examined: usize,
    /// Items the query returned.
    pub matched: usize,
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    id: ItemId,
    rect: WorldRect,
    /// Grid cells covered, inclusive: `(column0, row0, column1, row1)`.
    cells: (i64, i64, i64, i64),
    /// Covers more than [`PlaneIndex::MAX_ITEM_BUCKETS`] cells: kept out of the grid and
    /// examined by every query.
    wide: bool,
}

/// A uniform-grid spatial index of item rectangles. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct PlaneIndex {
    cell_size: f64,
    /// Entries by order (a monotonically increasing insertion sequence).
    entries: BTreeMap<u64, Entry>,
    /// Order of each item.
    orders: BTreeMap<ItemId, u64>,
    /// Orders of the items touching each grid cell, keyed `(row, column)`.
    buckets: BTreeMap<(i64, i64), BTreeSet<u64>>,
    /// Orders of the items too large for the grid.
    wide: BTreeSet<u64>,
    next_order: u64,
    stats: Cell<PlaneQueryStats>,
}

impl PartialEq for PlaneIndex {
    fn eq(&self, other: &Self) -> bool {
        self.cell_size.to_bits() == other.cell_size.to_bits() && self.entries == other.entries
    }
}

impl PlaneIndex {
    /// The grid cell size used when none is given or the given one is unusable.
    pub const DEFAULT_CELL_SIZE: f64 = 32.0;

    /// The most grid cells one item is bucketed in. Larger items (zones spanning much of the
    /// plane) are kept in a separate list that every query examines, so one huge item never
    /// costs memory or insertion time in proportion to its area.
    pub const MAX_ITEM_BUCKETS: u64 = 1024;

    /// An empty index whose grid cells are `cell_size` world units square
    /// ([`Self::DEFAULT_CELL_SIZE`] when `cell_size` is not finite and positive).
    #[must_use]
    pub fn new(cell_size: f64) -> Self {
        Self {
            cell_size: if cell_size.is_finite() && cell_size > 0.0 {
                cell_size
            } else {
                Self::DEFAULT_CELL_SIZE
            },
            entries: BTreeMap::new(),
            orders: BTreeMap::new(),
            buckets: BTreeMap::new(),
            wide: BTreeSet::new(),
            next_order: 0,
            stats: Cell::new(PlaneQueryStats::default()),
        }
    }

    /// An index of `items`, in that order, with a grid cell size of twice the items' mean
    /// typical side (the square root of an item's area, or a quarter of its longer side if
    /// that is larger; at least one world unit), so a typical item touches a few cells and a
    /// cell holds a few items.
    #[must_use]
    pub fn from_items(items: impl IntoIterator<Item = (ItemId, WorldRect)>) -> Self {
        let items: Vec<(ItemId, WorldRect)> = items.into_iter().collect();
        let (sum, count) = items.iter().filter(|(_, rect)| rect.is_valid()).fold(
            (0.0_f64, 0_u32),
            |(sum, count), (_, rect)| {
                let side = (rect.width * rect.height)
                    .sqrt()
                    .max(rect.width.max(rect.height) * 0.25);
                (sum + side, count.saturating_add(1))
            },
        );
        let cell_size = if count == 0 {
            Self::DEFAULT_CELL_SIZE
        } else {
            (2.0 * sum / f64::from(count)).max(1.0)
        };
        let mut index = Self::new(cell_size);
        for (id, rect) in items {
            index.insert(id, rect);
        }
        index
    }

    /// Grid cell size in world units.
    #[must_use]
    pub const fn cell_size(&self) -> f64 {
        self.cell_size
    }

    /// Number of items.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index holds no item.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of non-empty grid buckets.
    #[must_use]
    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    /// Insert `id` at `rect`, or move it there when already present (keeping its order).
    ///
    /// A new item goes on top: last in index order. Returns `false`, and leaves the index
    /// unchanged, when `rect` is not [valid](WorldRect::is_valid).
    pub fn insert(&mut self, id: ItemId, rect: WorldRect) -> bool {
        if !rect.is_valid() {
            return false;
        }
        let order = if let Some(order) = self.orders.get(&id).copied() {
            self.unbucket(order);
            order
        } else {
            let order = self.next_order;
            self.next_order += 1;
            self.orders.insert(id, order);
            order
        };
        let cells = self.cells_of(&rect);
        let span = |from: i64, to: i64| u64::try_from(i128::from(to) - i128::from(from) + 1);
        let wide = match (span(cells.0, cells.2), span(cells.1, cells.3)) {
            (Ok(columns), Ok(rows)) => columns.saturating_mul(rows) > Self::MAX_ITEM_BUCKETS,
            _ => true,
        };
        if wide {
            self.wide.insert(order);
        } else {
            for row in cells.1..=cells.3 {
                for column in cells.0..=cells.2 {
                    self.buckets.entry((row, column)).or_default().insert(order);
                }
            }
        }
        self.entries.insert(
            order,
            Entry {
                id,
                rect,
                cells,
                wide,
            },
        );
        true
    }

    /// Remove `id`. Returns its rectangle when it was present.
    pub fn remove(&mut self, id: ItemId) -> Option<WorldRect> {
        let order = self.orders.remove(&id)?;
        self.unbucket(order);
        self.entries.remove(&order).map(|entry| entry.rect)
    }

    /// The rectangle of `id`.
    #[must_use]
    pub fn rect(&self, id: ItemId) -> Option<WorldRect> {
        let order = self.orders.get(&id)?;
        self.entries.get(order).map(|entry| entry.rect)
    }

    /// Whether `id` is indexed.
    #[must_use]
    pub fn contains(&self, id: ItemId) -> bool {
        self.orders.contains_key(&id)
    }

    /// Every item and its rectangle, in index order.
    pub fn iter(&self) -> impl Iterator<Item = (ItemId, WorldRect)> + '_ {
        self.entries.values().map(|entry| (entry.id, entry.rect))
    }

    /// The bounds of every item ([`WorldBounds::EMPTY`] when there is none).
    #[must_use]
    pub fn bounds(&self) -> WorldBounds {
        WorldBounds::union_of(self.entries.values().map(|entry| entry.rect))
    }

    /// Work done by the most recent query.
    #[must_use]
    pub const fn last_query(&self) -> PlaneQueryStats {
        self.stats.get()
    }

    /// Items whose rectangle touches or overlaps `area` (edges inclusive), in index order.
    #[must_use]
    pub fn query(&self, area: WorldBounds) -> Vec<(ItemId, WorldRect)> {
        self.query_where(area, |rect| rect.intersects(&area))
    }

    /// Items in the buckets `area` overlaps for which `accept(rect)` holds, in index order.
    ///
    /// `area` must contain every rectangle `accept` can accept (a conservative region); the
    /// buckets bound the work, `accept` decides the result.
    pub fn query_where(
        &self,
        area: WorldBounds,
        mut accept: impl FnMut(&WorldRect) -> bool,
    ) -> Vec<(ItemId, WorldRect)> {
        let mut stats = PlaneQueryStats::default();
        let candidates = self.candidates(area, &mut stats);
        let mut found = Vec::new();
        for order in candidates {
            let Some(entry) = self.entries.get(&order) else {
                continue;
            };
            stats.examined += 1;
            if accept(&entry.rect) {
                found.push((entry.id, entry.rect));
            }
        }
        stats.matched = found.len();
        self.stats.set(stats);
        found
    }

    /// Orders of the items in the buckets `area` overlaps.
    fn candidates(&self, area: WorldBounds, stats: &mut PlaneQueryStats) -> BTreeSet<u64> {
        let mut candidates = self.wide.clone();
        let (Some(&(first_row, _)), Some(&(last_row, _))) =
            (self.buckets.keys().next(), self.buckets.keys().next_back())
        else {
            return candidates;
        };
        if area.min_x.is_nan() || area.min_y.is_nan() || area.max_x.is_nan() || area.max_y.is_nan()
        {
            return candidates;
        }
        let (column0, row0) = (self.cell(area.min_x), self.cell(area.min_y));
        let (column1, row1) = (self.cell(area.max_x), self.cell(area.max_y));
        let (row0, row1) = (row0.max(first_row), row1.min(last_row));
        if row0 > row1 || column0 > column1 {
            return candidates;
        }
        for row in row0..=row1 {
            for (_, orders) in self.buckets.range((row, column0)..=(row, column1)) {
                stats.buckets += 1;
                candidates.extend(orders.iter().copied());
            }
        }
        candidates
    }

    fn unbucket(&mut self, order: u64) {
        let Some((cells, wide)) = self
            .entries
            .get(&order)
            .map(|entry| (entry.cells, entry.wide))
        else {
            return;
        };
        if wide {
            self.wide.remove(&order);
            return;
        }
        for row in cells.1..=cells.3 {
            for column in cells.0..=cells.2 {
                if let Some(bucket) = self.buckets.get_mut(&(row, column)) {
                    bucket.remove(&order);
                    if bucket.is_empty() {
                        self.buckets.remove(&(row, column));
                    }
                }
            }
        }
    }

    fn cells_of(&self, rect: &WorldRect) -> (i64, i64, i64, i64) {
        (
            self.cell(rect.x),
            self.cell(rect.y),
            self.cell(rect.right()),
            self.cell(rect.bottom()),
        )
    }

    /// The grid cell holding coordinate `v` (`floor(v / cell_size)`, saturating).
    fn cell(&self, v: f64) -> i64 {
        // `as` saturates far-off coordinates; floor and division keep the order of coordinates,
        // so a rectangle overlapping an area always shares a grid cell with it.
        #[allow(clippy::cast_possible_truncation)]
        let cell = (v / self.cell_size).floor() as i64;
        cell
    }
}

impl Default for PlaneIndex {
    fn default() -> Self {
        Self::new(Self::DEFAULT_CELL_SIZE)
    }
}
