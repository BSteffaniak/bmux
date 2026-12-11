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

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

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
///
/// Items are kept in a vector by *order* (their position in index order, with a hole where an
/// item was removed until holes outnumber items and the orders are compacted), and each bucket
/// is a sorted vector of orders, so a query gathers orders, sorts and deduplicates them (or
/// marks them in a bitmap when they are many) and reads entries by position.
#[derive(Debug, Clone)]
pub struct PlaneIndex {
    cell_size: f64,
    /// Entries by order; `None` where an item was removed.
    entries: Vec<Option<Entry>>,
    /// Live entries.
    live: usize,
    /// Order of each item.
    orders: BTreeMap<ItemId, u32>,
    /// Orders of the items touching each grid cell, keyed `(row, column)`, ascending.
    buckets: BTreeMap<(i64, i64), Vec<u32>>,
    /// Orders of the items too large for the grid, ascending.
    wide: Vec<u32>,
    /// The bounds of every item, while known.
    bounds: Cell<Option<WorldBounds>>,
    /// A query's gathered orders and bitmap, kept between queries (taken while one runs, so a
    /// query nested in another's `accept` starts with empty ones).
    scratch: RefCell<(Vec<u32>, Vec<u64>)>,
    stats: Cell<PlaneQueryStats>,
}

impl PartialEq for PlaneIndex {
    fn eq(&self, other: &Self) -> bool {
        self.cell_size.to_bits() == other.cell_size.to_bits()
            && self.live == other.live
            && self
                .entries
                .iter()
                .flatten()
                .eq(other.entries.iter().flatten())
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
            entries: Vec::new(),
            live: 0,
            orders: BTreeMap::new(),
            buckets: BTreeMap::new(),
            wide: Vec::new(),
            bounds: Cell::new(Some(WorldBounds::EMPTY)),
            scratch: RefCell::new((Vec::new(), Vec::new())),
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
        index.entries.reserve(items.len());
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
    pub const fn len(&self) -> usize {
        self.live
    }

    /// Whether the index holds no item.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.live == 0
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
    ///
    /// # Panics
    ///
    /// When the index would hold more than `u32::MAX` items.
    pub fn insert(&mut self, id: ItemId, rect: WorldRect) -> bool {
        if !rect.is_valid() {
            return false;
        }
        let order = if let Some(order) = self.orders.get(&id).copied() {
            self.unbucket(order);
            self.bounds.set(None);
            order
        } else {
            let order = u32::try_from(self.entries.len()).expect("at most u32::MAX items");
            self.entries.push(None);
            self.live += 1;
            self.orders.insert(id, order);
            if let Some(mut bounds) = self.bounds.get() {
                bounds.include(&rect);
                self.bounds.set(Some(bounds));
            }
            order
        };
        let cells = self.cells_of(&rect);
        let wide = Self::is_wide(cells);
        self.entries[order as usize] = Some(Entry {
            id,
            rect,
            cells,
            wide,
        });
        self.bucket(order, cells, wide);
        true
    }

    /// Remove `id`. Returns its rectangle when it was present.
    pub fn remove(&mut self, id: ItemId) -> Option<WorldRect> {
        let order = self.orders.remove(&id)?;
        self.unbucket(order);
        let entry = self.entries.get_mut(order as usize)?.take()?;
        self.live -= 1;
        self.bounds.set(None);
        let holes = self.entries.len() - self.live;
        if holes > 64 && holes > self.live {
            self.compact();
        }
        Some(entry.rect)
    }

    /// The rectangle of `id`.
    #[must_use]
    pub fn rect(&self, id: ItemId) -> Option<WorldRect> {
        let order = self.orders.get(&id)?;
        self.entry(*order).map(|entry| entry.rect)
    }

    /// Whether `id` is indexed.
    #[must_use]
    pub fn contains(&self, id: ItemId) -> bool {
        self.orders.contains_key(&id)
    }

    /// Every item and its rectangle, in index order.
    pub fn iter(&self) -> impl Iterator<Item = (ItemId, WorldRect)> + '_ {
        self.entries
            .iter()
            .flatten()
            .map(|entry| (entry.id, entry.rect))
    }

    /// The bounds of every item ([`WorldBounds::EMPTY`] when there is none).
    #[must_use]
    pub fn bounds(&self) -> WorldBounds {
        if let Some(bounds) = self.bounds.get() {
            return bounds;
        }
        let bounds = WorldBounds::union_of(self.iter().map(|(_, rect)| rect));
        self.bounds.set(Some(bounds));
        bounds
    }

    /// Work done by the most recent query.
    #[must_use]
    pub const fn last_query(&self) -> PlaneQueryStats {
        self.stats.get()
    }

    /// Items whose rectangle touches or overlaps `area` (edges inclusive), in index order.
    #[must_use]
    pub fn query(&self, area: WorldBounds) -> Vec<(ItemId, WorldRect)> {
        let mut found = Vec::new();
        self.query_into(area, &mut found);
        found
    }

    /// [`Self::query`] into `found` (cleared first), so a caller querying every frame reuses
    /// one vector.
    pub fn query_into(&self, area: WorldBounds, found: &mut Vec<(ItemId, WorldRect)>) {
        self.query_where_into(area, |rect| rect.intersects(&area), found);
    }

    /// Items in the buckets `area` overlaps for which `accept(rect)` holds, in index order.
    ///
    /// `area` must contain every rectangle `accept` can accept (a conservative region); the
    /// buckets bound the work, `accept` decides the result.
    pub fn query_where(
        &self,
        area: WorldBounds,
        accept: impl FnMut(&WorldRect) -> bool,
    ) -> Vec<(ItemId, WorldRect)> {
        let mut found = Vec::new();
        self.query_where_into(area, accept, &mut found);
        found
    }

    /// [`Self::query_where`] into `found` (cleared first).
    pub fn query_where_into(
        &self,
        area: WorldBounds,
        mut accept: impl FnMut(&WorldRect) -> bool,
        found: &mut Vec<(ItemId, WorldRect)>,
    ) {
        found.clear();
        let mut stats = PlaneQueryStats::default();
        if self.live > 0 && area.contains(&self.bounds()) {
            // Every bucket overlaps the area and every item is a candidate: examine them all,
            // in order, as gathering them would.
            stats.buckets = self.buckets.len();
            found.reserve(self.live);
            for entry in self.entries.iter().flatten() {
                stats.examined += 1;
                if accept(&entry.rect) {
                    found.push((entry.id, entry.rect));
                }
            }
        } else {
            let (mut candidates, mut bits) = self.scratch.take();
            self.candidates(area, &mut stats, &mut candidates, &mut bits);
            for &order in &candidates {
                let Some(entry) = self.entry(order) else {
                    continue;
                };
                stats.examined += 1;
                if accept(&entry.rect) {
                    found.push((entry.id, entry.rect));
                }
            }
            candidates.clear();
            self.scratch.replace((candidates, bits));
        }
        stats.matched = found.len();
        self.stats.set(stats);
    }

    fn entry(&self, order: u32) -> Option<&Entry> {
        self.entries.get(order as usize)?.as_ref()
    }

    /// The orders of the items in the buckets `area` overlaps, ascending and without repeats,
    /// into `candidates`.
    fn candidates(
        &self,
        area: WorldBounds,
        stats: &mut PlaneQueryStats,
        candidates: &mut Vec<u32>,
        bits: &mut Vec<u64>,
    ) {
        candidates.clear();
        candidates.extend_from_slice(&self.wide);
        let (Some(&(first_row, _)), Some(&(last_row, _))) =
            (self.buckets.keys().next(), self.buckets.keys().next_back())
        else {
            return;
        };
        if area.min_x.is_nan() || area.min_y.is_nan() || area.max_x.is_nan() || area.max_y.is_nan()
        {
            return;
        }
        let (column0, row0) = (self.cell(area.min_x), self.cell(area.min_y));
        let (column1, row1) = (self.cell(area.max_x), self.cell(area.max_y));
        let (row0, row1) = (row0.max(first_row), row1.min(last_row));
        if row0 > row1 || column0 > column1 {
            return;
        }
        for row in row0..=row1 {
            for (_, orders) in self.buckets.range((row, column0)..=(row, column1)) {
                stats.buckets += 1;
                candidates.extend_from_slice(orders);
            }
        }
        // Many candidates: mark them in a bitmap over the orders and read it back in order;
        // few: sort them. Either way ascending, each once.
        let words = self.entries.len().div_ceil(64);
        if candidates.len() > words * 4 {
            bits.clear();
            bits.resize(words, 0);
            for &order in candidates.iter() {
                bits[order as usize / 64] |= 1 << (order % 64);
            }
            candidates.clear();
            for (word, &set) in (0_u32..).zip(bits.iter()) {
                let mut set = set;
                while set != 0 {
                    candidates.push(word * 64 + set.trailing_zeros());
                    set &= set - 1;
                }
            }
        } else {
            candidates.sort_unstable();
            candidates.dedup();
        }
    }

    /// Whether an item covering grid `cells` is too large for the grid.
    fn is_wide(cells: (i64, i64, i64, i64)) -> bool {
        let span = |from: i64, to: i64| u64::try_from(i128::from(to) - i128::from(from) + 1);
        match (span(cells.0, cells.2), span(cells.1, cells.3)) {
            (Ok(columns), Ok(rows)) => columns.saturating_mul(rows) > Self::MAX_ITEM_BUCKETS,
            _ => true,
        }
    }

    /// Insert `order` into a sorted vector of orders.
    fn insert_sorted(orders: &mut Vec<u32>, order: u32) {
        // New items have the largest order: appended.
        if orders.last().is_none_or(|&last| last < order) {
            orders.push(order);
        } else if let Err(at) = orders.binary_search(&order) {
            orders.insert(at, order);
        }
    }

    fn bucket(&mut self, order: u32, cells: (i64, i64, i64, i64), wide: bool) {
        if wide {
            Self::insert_sorted(&mut self.wide, order);
        } else {
            for row in cells.1..=cells.3 {
                for column in cells.0..=cells.2 {
                    Self::insert_sorted(self.buckets.entry((row, column)).or_default(), order);
                }
            }
        }
    }

    fn unbucket(&mut self, order: u32) {
        let Some((cells, wide)) = self.entry(order).map(|entry| (entry.cells, entry.wide)) else {
            return;
        };
        if wide {
            if let Ok(at) = self.wide.binary_search(&order) {
                self.wide.remove(at);
            }
            return;
        }
        for row in cells.1..=cells.3 {
            for column in cells.0..=cells.2 {
                if let Some(bucket) = self.buckets.get_mut(&(row, column)) {
                    if let Ok(at) = bucket.binary_search(&order) {
                        bucket.remove(at);
                    }
                    if bucket.is_empty() {
                        self.buckets.remove(&(row, column));
                    }
                }
            }
        }
    }

    /// Renumber the live entries `0..len` in index order, dropping the holes, and rebuild the
    /// buckets.
    fn compact(&mut self) {
        let entries: Vec<Entry> = std::mem::take(&mut self.entries)
            .into_iter()
            .flatten()
            .collect();
        self.orders.clear();
        self.buckets.clear();
        self.wide.clear();
        self.entries.reserve(entries.len());
        for (order, entry) in (0_u32..).zip(entries) {
            self.orders.insert(entry.id, order);
            self.bucket(order, entry.cells, entry.wide);
            self.entries.push(Some(entry));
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
