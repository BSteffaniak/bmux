//! A uniform grid of buckets on the ground plane, to submit only the instances near a view.

use super::view::View;
use crate::world::Vec3;

/// The most buckets a grid holds; a finer cell size is coarsened to stay within it.
const MAX_BUCKETS: f64 = 1_048_576.0;

/// An item of the grid: the caller's id and its bounding sphere.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Item {
    id: u32,
    center: Vec3,
    radius: f64,
}

/// Static bounding spheres bucketed by their footprint on the `xz` plane.
///
/// Built once from every item (a city's buildings, road tiles, props); each frame
/// [`Self::query`] writes the ids of items that may show into a caller-owned vector, ascending,
/// each once. Moving objects (a few cars) are better tested directly with
/// [`View::sphere_visible`] (or left to [`super::Rasterizer::draw`]'s own cull) than rebuilt
/// into the grid every frame.
///
/// Storage is flat (bucket offsets into one entry list); a query allocates nothing once `out`
/// has grown to the largest answer.
///
/// Choosing the cell size: an item is entered in every bucket its sphere's square footprint
/// meets, so build time and memory grow with the sum over items of `(2 · radius / cell + 1)²`,
/// and a query visits every bucket the view's footprint meets (up to the cap of about a
/// million). A cell about the size of a typical item (a building's footprint, a road tile)
/// keeps both small. Avoid mixing a few huge spheres (a whole-city ground plane) with a fine
/// cell: split large items into tiles, or draw them directly, rather than bucket them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UniformGrid {
    cell: f64,
    origin: [f64; 2],
    columns: usize,
    rows: usize,
    items: Vec<Item>,
    /// Bucket `b` holds `entries[starts[b]..starts[b + 1]]` (indices into `items`).
    starts: Vec<usize>,
    entries: Vec<usize>,
    stamps: Vec<u32>,
    generation: u32,
}

impl UniformGrid {
    /// A grid of square buckets `cell` world units wide (coarsened to at most about a million
    /// buckets) over the given items: `(id, centre, radius)`. Items with a non-finite or
    /// negative bound are left out (never reported).
    #[must_use]
    pub fn build(cell: f64, items: impl IntoIterator<Item = (u32, Vec3, f64)>) -> Self {
        let items: Vec<Item> = items
            .into_iter()
            .filter(|(_, center, radius)| {
                center.is_finite() && radius.is_finite() && *radius >= 0.0
            })
            .map(|(id, center, radius)| Item { id, center, radius })
            .collect();
        let Some(first) = items.first() else {
            return Self::default();
        };
        let mut min = [first.center.x - first.radius, first.center.z - first.radius];
        let mut max = [first.center.x + first.radius, first.center.z + first.radius];
        for item in &items {
            min[0] = min[0].min(item.center.x - item.radius);
            min[1] = min[1].min(item.center.z - item.radius);
            max[0] = max[0].max(item.center.x + item.radius);
            max[1] = max[1].max(item.center.z + item.radius);
        }
        let extent = [(max[0] - min[0]).max(0.0), (max[1] - min[1]).max(0.0)];
        let mut cell = if cell.is_finite() && cell > 0.0 {
            cell
        } else {
            1.0
        };
        let fine = (extent[0] / cell + 1.0) * (extent[1] / cell + 1.0);
        if !fine.is_finite() || fine > MAX_BUCKETS {
            cell = (extent[0].max(extent[1]) / MAX_BUCKETS.sqrt()).max(cell) * 1.01;
        }
        let span = |extent: f64| {
            // At most about a thousand by the coarsening above; at least one.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let count = (extent / cell).floor() as usize + 1;
            count.max(1)
        };
        let (columns, rows) = (span(extent[0]), span(extent[1]));
        let mut grid = Self {
            cell,
            origin: min,
            columns,
            rows,
            stamps: vec![0; items.len()],
            items,
            starts: vec![0; columns * rows + 1],
            entries: Vec::new(),
            generation: 0,
        };
        // Count, prefix-sum, then fill.
        for index in 0..grid.items.len() {
            let range = grid.range_of(&grid.items[index]);
            grid.for_buckets(range, |bucket, starts| starts[bucket + 1] += 1);
        }
        for bucket in 0..columns * rows {
            grid.starts[bucket + 1] += grid.starts[bucket];
        }
        grid.entries = vec![0; grid.starts[columns * rows]];
        let mut cursor = grid.starts.clone();
        for index in 0..grid.items.len() {
            let range = grid.range_of(&grid.items[index]);
            for row in range[1]..=range[3] {
                for column in range[0]..=range[2] {
                    let bucket = row * columns + column;
                    grid.entries[cursor[bucket]] = index;
                    cursor[bucket] += 1;
                }
            }
        }
        grid
    }

    /// How many items the grid holds.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the grid holds no item.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn for_buckets(&mut self, range: [usize; 4], mut visit: impl FnMut(usize, &mut Vec<usize>)) {
        for row in range[1]..=range[3] {
            for column in range[0]..=range[2] {
                visit(row * self.columns + column, &mut self.starts);
            }
        }
    }

    /// The bucket column of `x` (clamped to the grid).
    fn column(&self, x: f64) -> usize {
        Self::bucket(x - self.origin[0], self.cell, self.columns)
    }

    fn row(&self, z: f64) -> usize {
        Self::bucket(z - self.origin[1], self.cell, self.rows)
    }

    fn bucket(offset: f64, cell: f64, count: usize) -> usize {
        let index = (offset / cell).floor();
        if index.is_nan() || index <= 0.0 {
            0
        } else {
            // Clamped to the count below.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let index = index as usize;
            index.min(count - 1)
        }
    }

    /// The buckets `[first column, first row, last column, last row]` an item spans.
    fn range_of(&self, item: &Item) -> [usize; 4] {
        [
            self.column(item.center.x - item.radius),
            self.row(item.center.z - item.radius),
            self.column(item.center.x + item.radius),
            self.row(item.center.z + item.radius),
        ]
    }

    /// Write into `out` (cleared first) the ids of the items that may show in `view`: those in
    /// the buckets under the frustum's ground footprint out to `max_distance` (and to the
    /// camera's far plane), whose sphere starts within `max_distance` of the eye along the view
    /// direction and passes [`View::sphere_visible`]. Ascending, each once.
    pub fn query(&mut self, view: &View, max_distance: f64, out: &mut Vec<u32>) {
        out.clear();
        if self.items.is_empty() {
            return;
        }
        let far = view.camera().far;
        let depth = if max_distance.is_finite() && max_distance > 0.0 {
            max_distance.min(far)
        } else {
            far
        };
        let footprint = view.footprint(depth);
        let (mut min, mut max) = (footprint[0], footprint[0]);
        for point in &footprint[1..] {
            min = [min[0].min(point[0]), min[1].min(point[1])];
            max = [max[0].max(point[0]), max[1].max(point[1])];
        }
        if !(min.iter().chain(&max).all(|value| value.is_finite())) {
            return;
        }
        // Outside the grid on one side: nothing.
        let grid_max = [
            self.cell
                .mul_add(column_count(self.columns), self.origin[0]),
            self.cell.mul_add(column_count(self.rows), self.origin[1]),
        ];
        if max[0] < self.origin[0]
            || max[1] < self.origin[1]
            || min[0] > grid_max[0]
            || min[1] > grid_max[1]
        {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.stamps.fill(0);
            self.generation = 1;
        }
        let (c0, c1) = (self.column(min[0]), self.column(max[0]));
        let (r0, r1) = (self.row(min[1]), self.row(max[1]));
        let eye = view.camera().eye;
        let forward = view.lens().basis.forward;
        for row in r0..=r1 {
            for column in c0..=c1 {
                let bucket = row * self.columns + column;
                for &index in &self.entries[self.starts[bucket]..self.starts[bucket + 1]] {
                    if self.stamps[index] == self.generation {
                        continue;
                    }
                    self.stamps[index] = self.generation;
                    let item = self.items[index];
                    if forward.dot(item.center - eye) - item.radius > depth {
                        continue;
                    }
                    if view.sphere_visible(item.center, item.radius) {
                        out.push(item.id);
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
    }
}

/// A count of buckets as a length factor.
const fn column_count(count: usize) -> f64 {
    // Counts are at most about a million: exact.
    #[allow(clippy::cast_precision_loss)]
    let count = count as f64;
    count
}
