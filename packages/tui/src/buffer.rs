//! Render buffer primitives.
//!
//! A buffer stores compact `Copy` cells ([`Cell`], 16 bytes) and the tables their long
//! graphemes and rich styles live in ([`cell`] explains the encoding). Read cells through
//! [`CellRef`] ([`Buffer::get`], [`Buffer::cells`]), which resolves them; write them through the
//! buffer's setters, which keep every wide grapheme whole.
//!
//! Optional serde decoding is for output transport only. Decoders must bound
//! allocations and validate grid length, geometry, symbols, widths, and complete
//! wide-cell topology (including continuation styles) before consuming a buffer.
//! Width/continuation flags are untrusted after decoding. A decoded
//! buffer cannot be installed into authoritative `PresentationState`.

mod cell;

pub use cell::{Cell, CellIter, CellMatcher, CellRef, CellSymbol, Cells};
pub(crate) use cell::{SharedTables, Tables, ascii_run, same_cell};

use crate::geometry::{Point, Rect, Size};
use crate::style::Style;
use crate::text::Line;

/// The columns of one row a write changed, as runs, left to right.
#[derive(Debug, Default)]
pub(crate) struct ChangedColumns(Vec<std::ops::Range<u16>>);

impl ChangedColumns {
    pub(crate) const fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// Note columns `start..end` changed; writes go left to right.
    pub(crate) fn note(&mut self, start: u16, end: u16) {
        match self.0.last_mut() {
            Some(last) if last.end >= start => last.end = last.end.max(end),
            _ => self.0.push(start..end),
        }
    }

    /// The runs noted.
    pub(crate) fn runs(&self) -> &[std::ops::Range<u16>] {
        &self.0
    }
}

/// A two-dimensional terminal render buffer.
pub struct Buffer {
    area: Rect,
    cells: Vec<Cell>,
    /// What cells name by index. Shared with clones until one adds to it; compacted as it grows
    /// (see [`SharedTables::compact`]), emptied by [`Self::reset`].
    tables: SharedTables,
    /// While logging, the cells written outside the cells a write asked for: both halves of
    /// a wide grapheme it cut, and a wide grapheme's continuation.
    spill: Option<Vec<Point>>,
}

impl std::fmt::Debug for Buffer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Buffer")
            .field("area", &self.area)
            .field("cells", &self.cells())
            .finish_non_exhaustive()
    }
}

impl PartialEq for Buffer {
    fn eq(&self, other: &Self) -> bool {
        self.area == other.area && self.cells() == other.cells()
    }
}

impl Eq for Buffer {}

impl Clone for Buffer {
    fn clone(&self) -> Self {
        Self {
            area: self.area,
            cells: self.cells.clone(),
            tables: self.tables.clone(),
            spill: None,
        }
    }

    /// Copy `source` reusing this buffer's cell storage.
    fn clone_from(&mut self, source: &Self) {
        self.area = source.area;
        self.cells.clone_from(&source.cells);
        self.tables.clone_from(&source.tables);
    }
}

impl Buffer {
    /// Create a new buffer for `area`.
    #[must_use]
    pub fn empty(area: Rect) -> Self {
        let len = usize::from(area.width) * usize::from(area.height);
        Self {
            area,
            cells: vec![Cell::BLANK; len],
            tables: SharedTables::default(),
            spill: None,
        }
    }

    /// Start logging the cells writes change outside the cells they ask for.
    pub(crate) fn log_spill(&mut self) {
        self.spill = Some(Vec::new());
    }

    /// Take the cells logged so far, leaving logging on; empty when not logging.
    pub(crate) fn take_spill(&mut self) -> Vec<Point> {
        self.spill.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// The cells logged so far and not yet taken; empty when not logging.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn pending_spill(&self) -> &[Point] {
        self.spill.as_deref().unwrap_or_default()
    }

    /// Stop logging spilled cells.
    pub(crate) fn stop_spill(&mut self) {
        self.spill = None;
    }

    fn spilled(&mut self, point: Point) {
        if let Some(spill) = self.spill.as_mut() {
            spill.push(point);
        }
    }

    /// Blank this buffer and give it `area`, reusing its cell storage: a
    /// recycled buffer repaints without allocating.
    pub fn reset(&mut self, area: Rect) {
        let len = usize::from(area.width) * usize::from(area.height);
        self.area = area;
        self.cells.clear();
        self.cells.resize(len, Cell::BLANK);
        self.tables.clear();
    }

    /// Return the buffer area.
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.area
    }

    /// Return the buffer size.
    #[must_use]
    pub const fn size(&self) -> Size {
        self.area.size()
    }

    /// Return all cells in row-major order.
    #[must_use]
    pub fn cells(&self) -> Cells<'_> {
        Cells::new(&self.cells, self.tables.get())
    }

    /// Where the cells are stored, to tell a reused grid from a new one.
    #[cfg(test)]
    pub(crate) const fn storage(&self) -> *const () {
        self.cells.as_ptr().cast()
    }

    /// Return the cell at an absolute terminal point.
    #[must_use]
    pub fn get(&self, point: Point) -> Option<CellRef<'_>> {
        self.index(point)
            .and_then(|index| self.cells.get(index))
            .map(|cell| CellRef::new(cell, self.tables.get()))
    }

    /// The bytes of every cell's symbol, summed (saturating).
    #[must_use]
    pub fn symbol_bytes(&self) -> usize {
        let tables = self.tables.get();
        self.cells.iter().fold(0_usize, |total, cell| {
            total.saturating_add(cell.inline_len().unwrap_or_else(|| tables.text(cell).len()))
        })
    }

    /// The links cells name, once per cell naming one.
    pub(crate) fn links(&self) -> impl Iterator<Item = crate::link::LinkKey> + '_ {
        let tables = self.tables.get();
        self.cells
            .iter()
            .filter(|cell| cell.style_id().is_some())
            .filter_map(|cell| tables.style(*cell).link)
    }

    /// Whether the cell at `point` shows the same in this buffer and in `other`.
    pub(crate) fn same_cell_at(&self, other: &Self, point: Point) -> bool {
        match (self.raw(point), other.raw(point)) {
            (Some(this), Some(that)) => {
                same_cell(this, self.tables.get(), that, other.tables.get())
            }
            (None, None) => true,
            _ => false,
        }
    }

    /// The first and last offsets in `range` (cell indexes, valid in both buffers) whose cells
    /// differ between this buffer and `other`, if any do.
    pub(crate) fn changed_run(
        &self,
        other: &Self,
        range: std::ops::Range<usize>,
    ) -> Option<(usize, usize)> {
        let old = self.cells.get(range.clone())?;
        let new = other.cells.get(range)?;
        let mut matcher = CellMatcher::new(self.tables.get(), other.tables.get());
        let first = old
            .iter()
            .zip(new)
            .position(|(a, b)| !matcher.same(*a, *b))?;
        let last = old
            .iter()
            .zip(new)
            .rposition(|(a, b)| !matcher.same(*a, *b))?;
        Some((first, last))
    }

    /// The compact cells, in row-major order (crate-internal fast paths).
    pub(crate) fn raw_cells(&self) -> &[Cell] {
        &self.cells
    }

    /// The tables this buffer's cells name.
    pub(crate) fn tables(&self) -> &Tables {
        self.tables.get()
    }

    /// The style word `style` has in this buffer, if it can be told without adding to its
    /// tables (it cannot be the style of any cell otherwise).
    pub(crate) fn known_style_bits(&self, style: &Style) -> Option<u64> {
        self.tables.known_style_bits(style)
    }

    /// Compact the tables when they have grown well past what the cells name. Called at the
    /// start of each write that may add to them, never between packing a value and storing it.
    #[inline]
    fn compact_if_bloated(&mut self) {
        if self.tables.bloated() {
            self.tables.compact(&mut self.cells);
        }
    }

    /// Expand rectangles to include every old/new wide span they touch.
    #[must_use]
    pub fn expand_regions_to_cell_spans(&self, other: &Self, regions: &[Rect]) -> Vec<Rect> {
        regions
            .iter()
            .map(|region| {
                let mut expanded = region.intersection(self.area);
                if expanded.is_empty() || self.area != other.area {
                    return expanded;
                }
                loop {
                    let previous = expanded;
                    for y in expanded.y..expanded.bottom() {
                        let left = expanded.x;
                        if [self, other].iter().any(|buffer| {
                            buffer
                                .raw(Point::new(left, y))
                                .is_some_and(Cell::is_wide_continuation)
                        }) {
                            let right = expanded.right();
                            expanded.x = expanded.x.saturating_sub(1).max(self.area.x);
                            expanded.width = right.saturating_sub(expanded.x);
                        }
                        let right = expanded.right().saturating_sub(1);
                        if [self, other].iter().any(|buffer| {
                            buffer
                                .raw(Point::new(right, y))
                                .is_some_and(Cell::is_wide_leader)
                        }) {
                            expanded.width = expanded
                                .width
                                .saturating_add(1)
                                .min(self.area.right().saturating_sub(expanded.x));
                        }
                    }
                    if expanded == previous {
                        break;
                    }
                }
                expanded
            })
            .collect()
    }

    /// Assert wide-span topology in debug/test builds.
    pub fn debug_assert_valid_wide_spans(&self) {
        for y in self.area.y..self.area.bottom() {
            for x in self.area.x..self.area.right() {
                let point = Point::new(x, y);
                let Some(cell) = self.raw(point) else {
                    continue;
                };
                if cell.is_wide_leader() {
                    debug_assert!(x.saturating_add(1) < self.area.right());
                    debug_assert!(
                        self.raw(Point::new(x.saturating_add(1), y))
                            .is_some_and(Cell::is_wide_continuation)
                    );
                }
                if cell.is_wide_continuation() {
                    debug_assert!(x > self.area.x);
                    debug_assert!(
                        self.raw(Point::new(x - 1, y))
                            .is_some_and(Cell::is_wide_leader)
                    );
                }
            }
        }
    }

    /// Restore cells outside `regions` from `retained`, leaving region cells as rendered.
    pub fn restore_outside(&mut self, retained: &Self, regions: &[Rect]) {
        if self.area != retained.area {
            return;
        }
        self.compact_if_bloated();
        for y in self.area.y..self.area.bottom() {
            self.restore_span_outside_unchecked(
                retained,
                y,
                self.area.x..self.area.right(),
                regions,
            );
        }
    }

    /// Copy the cells of `regions` from `source`, which must have this buffer's area.
    pub(crate) fn copy_regions_from(&mut self, source: &Self, regions: &[Rect]) {
        debug_assert_eq!(self.area, source.area);
        self.compact_if_bloated();
        for region in regions {
            let region = region.intersection(self.area);
            for y in region.y..region.bottom() {
                self.copy_span_from_unchecked(source, y, region.x..region.right());
            }
        }
    }

    /// Copy row `y`, columns `columns`, from `source`, which must have this buffer's area.
    pub(crate) fn copy_span_from(&mut self, source: &Self, y: u16, columns: std::ops::Range<u16>) {
        self.compact_if_bloated();
        self.copy_span_from_unchecked(source, y, columns);
    }

    fn copy_span_from_unchecked(&mut self, source: &Self, y: u16, columns: std::ops::Range<u16>) {
        let (Some(start), Some(_)) = (
            self.index(Point::new(columns.start, y)),
            self.index(Point::new(columns.end.saturating_sub(1), y)),
        ) else {
            return;
        };
        let len = usize::from(columns.end - columns.start);
        self.copy_run(source, start, start, len);
    }

    /// Copy row `from` of `source` into row `to` of this buffer, columns `columns`; `source`
    /// must have this buffer's area.
    pub(crate) fn copy_row_span_from(
        &mut self,
        source: &Self,
        from: u16,
        to: u16,
        columns: std::ops::Range<u16>,
    ) {
        let (Some(start), Some(source_start)) = (
            self.index(Point::new(columns.start, to)),
            source.index(Point::new(columns.start, from)),
        ) else {
            return;
        };
        let len = usize::from(
            columns
                .end
                .min(self.area.right())
                .saturating_sub(columns.start),
        );
        self.compact_if_bloated();
        self.copy_run(source, start, source_start, len);
    }

    /// Copy the cells of `from` (a rectangle of `source`) to this buffer with its top left at
    /// `to`, exactly as they are (wide graphemes the edges cut are not repaired), clipped to
    /// both buffers.
    pub fn copy_cells_from(&mut self, source: &Self, from: Rect, to: Point) {
        let clipped = from.intersection(source.area);
        if clipped.is_empty() {
            return;
        }
        self.compact_if_bloated();
        let to = Point::new(
            to.x.saturating_add(clipped.x - from.x),
            to.y.saturating_add(clipped.y - from.y),
        );
        let target = Rect::new(to.x, to.y, clipped.width, clipped.height).intersection(self.area);
        for y in target.y..target.bottom() {
            let first = Point::new(clipped.x + (target.x - to.x), clipped.y + (y - to.y));
            let (Some(start), Some(source_start)) =
                (self.index(Point::new(target.x, y)), source.index(first))
            else {
                continue;
            };
            self.copy_run(source, start, source_start, usize::from(target.width));
        }
    }

    /// A buffer over `area` holding the cells of `from` (a rectangle of `source` of `area`'s
    /// size, inside it) exactly as they are, sharing `source`'s tables: one memory copy per row,
    /// with no blank fill first.
    pub(crate) fn region_of(source: &Self, from: Rect, area: Rect) -> Self {
        debug_assert_eq!(from.size(), area.size());
        debug_assert_eq!(from.intersection(source.area), from);
        let mut cells = Vec::with_capacity(usize::from(area.width) * usize::from(area.height));
        for y in from.y..from.bottom() {
            if let Some(start) = source.index(Point::new(from.x, y)) {
                cells.extend_from_slice(&source.cells[start..start + usize::from(from.width)]);
            }
        }
        cells.resize(
            usize::from(area.width) * usize::from(area.height),
            Cell::BLANK,
        );
        Self {
            area,
            cells,
            tables: source.tables.clone(),
            spill: None,
        }
    }

    /// Copy `len` cells of `source` from index `source_start` to this buffer at `start`: a
    /// memory copy, then (only when both buffers have their own tables) the cells naming
    /// `source`'s tables named in this buffer's.
    fn copy_run(&mut self, source: &Self, start: usize, source_start: usize, len: usize) {
        let from = &source.cells[source_start..source_start + len];
        self.cells[start..start + len].copy_from_slice(from);
        if source.tables.is_empty() || self.tables.same(&source.tables) {
            return;
        }
        if self.tables.is_empty() {
            // No cell here names an entry: share the source's tables, and the copy is done.
            self.tables.clone_from(&source.tables);
            return;
        }
        let source_tables = source.tables.get();
        let mut last = None;
        for (index, cell) in from.iter().enumerate() {
            if cell.uses_tables() {
                self.cells[start + index] =
                    self.tables.import_with(*cell, source_tables, &mut last);
            }
        }
    }

    /// Copy `len` cells of `source` from `from` (along its row) to this buffer at `to`, as narrow
    /// writes of them would land: a wide grapheme of this buffer that the run's first or last
    /// cell cuts is cleared first, as [`Self::set_cell`] clears one. The cells themselves are a
    /// memory copy (see [`Self::copy_cells_from`]). Cells outside either buffer are not copied.
    pub(crate) fn paste_run(&mut self, source: &Self, from: Point, to: Point, len: u16) {
        let (Some(start), Some(source_start)) = (self.index(to), source.index(from)) else {
            return;
        };
        let len = len
            .min(self.area.right() - to.x)
            .min(source.area.right() - from.x);
        if len == 0 {
            return;
        }
        self.compact_if_bloated();
        let last = Point::new(to.x + len - 1, to.y);
        for end in [to, last] {
            if self.raw(end).is_some_and(|cell| !cell.is_narrow()) {
                self.clear_span_at(end);
            }
        }
        self.copy_run(source, start, source_start, usize::from(len));
    }

    /// Reset row `y`, columns `columns`, to default cells.
    pub(crate) fn reset_span(&mut self, y: u16, columns: std::ops::Range<u16>) {
        let Some(start) = self.index(Point::new(columns.start, y)) else {
            return;
        };
        let len = usize::from(
            columns
                .end
                .min(self.area.right())
                .saturating_sub(columns.start),
        );
        self.cells[start..start + len].fill(Cell::BLANK);
    }

    /// Restore from `retained` the cells of row `y`, columns `columns`, that lie outside every
    /// one of `regions`.
    pub(crate) fn restore_span_outside(
        &mut self,
        retained: &Self,
        y: u16,
        columns: std::ops::Range<u16>,
        regions: &[Rect],
    ) {
        self.compact_if_bloated();
        self.restore_span_outside_unchecked(retained, y, columns, regions);
    }

    fn restore_span_outside_unchecked(
        &mut self,
        retained: &Self,
        y: u16,
        columns: std::ops::Range<u16>,
        regions: &[Rect],
    ) {
        let on_row = |region: &&Rect| region.y <= y && y < region.bottom();
        let mut x = columns.start;
        while x < columns.end {
            if let Some(end) = regions
                .iter()
                .filter(on_row)
                .filter(|region| region.x <= x && x < region.right())
                .map(|region| region.right())
                .max()
            {
                x = end;
                continue;
            }
            let stop = regions
                .iter()
                .filter(on_row)
                .filter(|region| region.x > x)
                .map(|region| region.x)
                .min()
                .unwrap_or(columns.end)
                .min(columns.end);
            self.copy_span_from_unchecked(retained, y, x..stop);
            x = stop;
        }
    }

    /// Set a standalone cell if the point is inside this buffer.
    ///
    /// Existing wide spans touching the destination are cleared first. Width-two graphemes are
    /// installed atomically with an explicit continuation cell when room remains.
    pub fn set_cell(&mut self, point: Point, symbol: impl AsRef<str>, style: Style) {
        let symbol = safe_symbol(symbol.as_ref());
        self.put_symbol(point, symbol, grapheme_width(symbol), style);
    }

    /// Install one physical cell exactly as given: `symbol` is not sanitized, its width is not
    /// measured, and neighbouring wide graphemes are not repaired. For decoders that validate
    /// the topology they install themselves; everything else uses [`Self::set_cell`].
    /// Widths above 3 are stored as 3.
    pub fn set_cell_verbatim(
        &mut self,
        point: Point,
        symbol: &str,
        style: Style,
        width: u8,
        wide_continuation: bool,
    ) {
        let Some(index) = self.index(point) else {
            return;
        };
        self.compact_if_bloated();
        let style = self.tables.style_bits(style);
        self.cells[index] = self.tables.cell(symbol, width, wide_continuation, style);
    }

    /// Layer every cell of `area` (clipped to this buffer) with `restyle` applied to its style,
    /// keeping its symbol and width: highlights and tints over cells already painted.
    pub fn restyle(&mut self, area: Rect, mut restyle: impl FnMut(Style) -> Style) {
        let clip = self.area.intersection(area);
        if clip.is_empty() {
            return;
        }
        self.compact_if_bloated();
        // Neighbouring cells mostly share a style: restyle each distinct run once.
        let mut last: Option<(u64, u64)> = None;
        for y in clip.y..clip.bottom() {
            let Some(start) = self.index(Point::new(clip.x, y)) else {
                continue;
            };
            for index in start..start + usize::from(clip.width) {
                let cell = self.cells[index];
                let bits = match last {
                    Some((from, to)) if from == cell.style_bits() => to,
                    _ => {
                        let to = self
                            .tables
                            .style_bits(restyle(self.tables.get().style(cell)));
                        last = Some((cell.style_bits(), to));
                        to
                    }
                };
                self.cells[index] = cell.with_style_bits(bits);
            }
        }
    }

    /// Set the narrow cells of row `y`, columns `x..end`, to already sanitized narrow symbols,
    /// one per cell, until `cells` ends or the columns do. Returns how many were set: it stops at
    /// the first cell that is not narrow over a narrow cell, which the caller sets with
    /// [`Self::put_symbol`], as wide-span repair needs.
    ///
    /// With `changed`, the columns whose cells it changes are noted there.
    pub(crate) fn put_narrow_run<'symbol>(
        &mut self,
        x: u16,
        end: u16,
        y: u16,
        cells: &mut std::iter::Peekable<impl Iterator<Item = (&'symbol str, u16, Style)>>,
        mut changed: Option<&mut ChangedColumns>,
    ) -> u16 {
        let Some(start) = self.index(Point::new(x, y)) else {
            return 0;
        };
        self.compact_if_bloated();
        let row_end = start + usize::from(end.min(self.area.right()).saturating_sub(x));
        let mut set = 0;
        for index in start..row_end {
            let Some(&(symbol, width, style)) = cells.peek() else {
                break;
            };
            let cell = self.cells[index];
            if width != 1 || !cell.is_narrow() {
                break;
            }
            // A style that cannot be packed is looked up once per run (see `style_bits`).
            let bits = self.tables.style_bits(style);
            let new = self.tables.cell(symbol, 1, false, bits);
            if let Some(changed) = changed.as_deref_mut()
                && cell != new
            {
                let column = x + set;
                changed.note(column, column + 1);
            }
            self.cells[index] = new;
            cells.next();
            set += 1;
        }
        set
    }

    /// Put printable ASCII `bytes`, one narrow cell each in `style`, from column `x` of row `y`
    /// up to `end`, as [`Self::put_narrow_run`] puts narrow cells, noting in `changed` the
    /// columns that change. Stops before a cell that is wide or continues one (the caller puts
    /// the rest cell by cell); returns the cells put.
    pub(crate) fn put_ascii_run(
        &mut self,
        x: u16,
        end: u16,
        y: u16,
        bytes: &[u8],
        style: Style,
        mut changed: Option<&mut ChangedColumns>,
    ) -> u16 {
        let Some(start) = self.index(Point::new(x, y)) else {
            return 0;
        };
        self.compact_if_bloated();
        let bits = self.tables.style_bits(style);
        let columns = usize::from(end.min(self.area.right()).saturating_sub(x)).min(bytes.len());
        // Changed columns are noted per contiguous span, as noting each would merge them.
        let mut span: Option<u16> = None;
        let mut set = 0_u16;
        for (cell, &byte) in self.cells[start..start + columns].iter_mut().zip(bytes) {
            if !cell.is_narrow() {
                break;
            }
            let column = x + set;
            let new = Cell::ascii(byte, bits);
            if *cell == new {
                if let (Some(first), Some(changed)) = (span.take(), changed.as_deref_mut()) {
                    changed.note(first, column);
                }
            } else {
                span.get_or_insert(column);
                *cell = new;
            }
            set += 1;
        }
        if let (Some(first), Some(changed)) = (span, changed) {
            changed.note(first, x + set);
        }
        set
    }

    /// Set columns `x..end` of row `y` to blanks in `style`, as narrow blanks put one at a time
    /// would (a wide grapheme a blank lands on is cleared), noting in `changed` the columns that
    /// change. Returns the columns set (clipped to the buffer).
    pub(crate) fn put_blank_run(
        &mut self,
        x: u16,
        end: u16,
        y: u16,
        style: Style,
        mut changed: Option<&mut ChangedColumns>,
    ) -> u16 {
        self.compact_if_bloated();
        let end = end.min(self.area.right());
        let bits = self.tables.style_bits(style);
        let blank = Cell::ascii(b' ', bits);
        let mut column = x;
        while column < end {
            let point = Point::new(column, y);
            let Some(index) = self.index(point) else {
                break;
            };
            let cell = self.cells[index];
            if cell.is_narrow() {
                if let Some(changed) = changed.as_deref_mut()
                    && cell != blank
                {
                    changed.note(column, column + 1);
                }
                self.cells[index] = blank;
            } else {
                if let Some(changed) = changed.as_deref_mut()
                    && !self.holds_symbol(point, " ", 1, style)
                {
                    changed.note(column, column + 1);
                }
                self.put_packed(point, " ", 1, bits);
            }
            column += 1;
        }
        column - x
    }

    /// Whether [`Self::put_symbol`] with these arguments would leave the cells as they are: a
    /// narrow symbol over the same narrow cell, or a wide one over the same wide grapheme.
    pub(crate) fn holds_symbol(
        &self,
        point: Point,
        symbol: &str,
        width: u16,
        style: Style,
    ) -> bool {
        let Some(cell) = self.raw(point) else {
            return true;
        };
        let wide = width == 2 && point.x.saturating_add(1) < self.area.right();
        // A style the tables do not know is no cell's style.
        let Some(bits) = self.known_style_bits(&style) else {
            return false;
        };
        if cell.is_wide_continuation()
            || cell.style_bits() != bits
            || u16::from(cell.width()) != if wide { 2 } else { 1 }
            || self.tables.get().text(&cell) != if width == 2 && !wide { " " } else { symbol }
        {
            return false;
        }
        !wide
            || self
                .raw(Point::new(point.x + 1, point.y))
                .is_some_and(|next| next.is_wide_continuation() && next.style_bits() == bits)
    }

    /// Set a cell to an already sanitized symbol of known grapheme width.
    pub(crate) fn put_symbol(&mut self, point: Point, symbol: &str, width: u16, style: Style) {
        let Some(index) = self.index(point) else {
            return;
        };
        self.compact_if_bloated();
        let style = self.tables.style_bits(style);
        self.put_packed_at(index, point, symbol, width, style);
    }

    /// [`Self::put_symbol`] with the style already packed (in this buffer's tables).
    fn put_packed(&mut self, point: Point, symbol: &str, width: u16, style: u64) {
        if let Some(index) = self.index(point) {
            self.put_packed_at(index, point, symbol, width, style);
        }
    }

    /// [`Self::put_packed`] at `point`, whose cell index is `index`.
    #[inline]
    fn put_packed_at(&mut self, index: usize, point: Point, symbol: &str, width: u16, style: u64) {
        // Common case: a narrow symbol over a narrow cell touches nothing else.
        if width < 2 && self.cells[index].is_narrow() {
            self.cells[index] = self.tables.cell(symbol, 1, false, style);
            return;
        }
        self.clear_span_at(point);
        if width == 2 && point.x.saturating_add(1) < self.area.right() {
            let next = Point::new(point.x.saturating_add(1), point.y);
            self.clear_span_at(next);
            self.cells[index] = self.tables.cell(symbol, 2, false, style);
            if let Some(next_index) = self.index(next) {
                self.cells[next_index] = Cell::continuation(style);
                self.spilled(next);
            }
        } else {
            self.cells[index] =
                self.tables
                    .cell(if width == 2 { " " } else { symbol }, 1, false, style);
        }
    }

    fn clear_span_at(&mut self, point: Point) {
        let Some(cell) = self.raw(point) else {
            return;
        };
        let (start, width) = if cell.is_wide_continuation() && point.x > self.area.x {
            (Point::new(point.x - 1, point.y), 2)
        } else if cell.is_wide_leader() {
            (point, 2)
        } else {
            (point, 1)
        };
        for offset in 0..width {
            let point = Point::new(start.x.saturating_add(offset), start.y);
            if let Some(index) = self.index(point) {
                self.cells[index] = Cell::BLANK;
                if width == 2 {
                    self.spilled(point);
                }
            }
        }
    }

    /// Fill a rectangular area, clipped to this buffer.
    pub fn fill(&mut self, area: Rect, symbol: &str, style: Style) {
        let clip = self.area.intersection(area);
        if clip.is_empty() {
            return;
        }
        self.compact_if_bloated();
        let symbol = safe_symbol(symbol);
        let symbol_width = grapheme_width(symbol);
        let style = self.tables.style_bits(style);
        if symbol_width == 1 {
            self.fill_narrow(clip, symbol, style);
            return;
        }
        let width = symbol_width.max(1);
        for y in clip.y..clip.bottom() {
            let mut x = clip.x;
            let clipped_columns = clip.x.saturating_sub(area.x) % width;
            if clipped_columns != 0 {
                self.put_packed(Point::new(x, y), " ", 1, style);
                x = x.saturating_add(width - clipped_columns);
            }
            while x < clip.right() {
                if width > clip.right().saturating_sub(x) {
                    self.put_packed(Point::new(x, y), " ", 1, style);
                } else {
                    self.put_packed(Point::new(x, y), symbol, symbol_width, style);
                }
                x = x.saturating_add(width);
            }
        }
    }

    /// Fill `clip` (inside this buffer and non-empty) with a narrow sanitized
    /// symbol. Wide graphemes cut by the clip edges are cleared, as
    /// [`Self::put_symbol`] does cell by cell; every cell inside is replaced
    /// one row slice at a time.
    fn fill_narrow(&mut self, clip: Rect, symbol: &str, style: u64) {
        let right = clip.right() - 1;
        let cell = self.tables.cell(symbol, 1, false, style);
        for y in clip.y..clip.bottom() {
            self.clear_span_at(Point::new(clip.x, y));
            self.clear_span_at(Point::new(right, y));
            let Some(start) = self.index(Point::new(clip.x, y)) else {
                continue;
            };
            let end = start + usize::from(clip.width);
            self.cells[start..end].fill(cell);
        }
    }

    /// Set a cell, layering `style` over the cell's current style: attributes
    /// `style` leaves unset (`None` colors) keep the existing cell's values,
    /// so text drawn over a filled background keeps that background. An
    /// explicit color (including [`Color::Default`](crate::style::Color))
    /// still replaces it. [`Self::set_cell`] replaces the whole style.
    pub fn overlay_cell(&mut self, point: Point, symbol: impl AsRef<str>, style: Style) {
        self.compact_if_bloated();
        let symbol = safe_symbol(symbol.as_ref());
        self.put_cell(point, symbol, grapheme_width(symbol), style, true);
    }

    /// Write styled text clipped to the supplied absolute area, replacing the
    /// style of every written cell (see [`Self::overlay_line`]).
    pub fn write_line(&mut self, area: Rect, line: &Line) {
        self.write_line_cells(area, line, false, Style::new());
    }

    /// Write styled text clipped to the supplied absolute area, layering each
    /// span's style over the cells beneath (see [`Self::overlay_cell`]).
    /// Cells outside the written text are untouched.
    pub fn overlay_line(&mut self, area: Rect, line: &Line) {
        self.write_line_cells(area, line, true, Style::new());
    }

    /// [`Self::overlay_line`] with `fallback` behind every span's style, as
    /// if written with [`Line::with_fallback_style`] but without copying it.
    pub(crate) fn overlay_line_with_fallback(&mut self, area: Rect, line: &Line, fallback: Style) {
        self.write_line_cells(area, line, true, fallback);
    }

    fn write_line_cells(&mut self, area: Rect, line: &Line, overlay: bool, fallback: Style) {
        let clip = self.area.intersection(area);
        if clip.is_empty() {
            return;
        }
        self.compact_if_bloated();

        let mut x = area.x;
        for span in &line.spans {
            let style = fallback.patch(span.style);
            let content = span.content.as_str();
            // Printable ASCII is one narrow grapheme per byte: skip segmentation.
            let ascii = content
                .bytes()
                .all(|byte| byte.is_ascii() && !byte.is_ascii_control());
            if ascii {
                let end = x.saturating_add(u16::try_from(content.len()).unwrap_or(u16::MAX));
                self.write_ascii_run(area.y, x, content, clip, style, overlay);
                if end >= area.right() {
                    return;
                }
                x = end;
                continue;
            }
            for grapheme in bmux_unicode_segmentation::graphemes(content) {
                let width = grapheme_width(grapheme);
                if width == 0 {
                    continue;
                }
                if x >= area.right() {
                    return;
                }
                if x >= clip.x && x < clip.right() {
                    let point = Point::new(x, area.y);
                    if width > clip.right().saturating_sub(x) {
                        self.put_cell(point, " ", 1, style, overlay);
                    } else {
                        // Control-containing graphemes measure 1, like their replacement.
                        self.put_cell(point, safe_symbol(grapheme), width, style, overlay);
                    }
                } else if x < clip.x && x.saturating_add(width) > clip.x {
                    self.put_cell(Point::new(clip.x, area.y), " ", 1, style, overlay);
                }
                x = x.saturating_add(width);
            }
        }
    }

    /// Write printable ASCII `content` starting at column `x` of row `y`, one
    /// narrow cell per byte, to the cells inside `clip`. Exactly what
    /// [`Self::put_cell`] does byte by byte, without per-cell segmentation and
    /// bounds work: narrow cells are replaced in place, and cells of wide
    /// graphemes go through [`Self::put_packed`], which clears their spans.
    fn write_ascii_run(
        &mut self,
        y: u16,
        x: u16,
        content: &str,
        clip: Rect,
        style: Style,
        overlay: bool,
    ) {
        let end = x.saturating_add(u16::try_from(content.len()).unwrap_or(u16::MAX));
        let first = x.max(clip.x);
        let last = end.min(clip.right());
        if first >= last {
            return;
        }
        let Some(start) = self.index(Point::new(first, y)) else {
            return;
        };
        let skip = usize::from(first - x);
        let bytes = content.as_bytes();
        let plain = (!overlay).then(|| self.tables.style_bits(style));
        // Overlaid cells mostly share their style with their neighbours: patch each run once.
        let mut patched: Option<(u64, u64)> = None;
        for offset in 0..usize::from(last - first) {
            let byte = bytes[skip + offset];
            let cell = self.cells[start + offset];
            let bits = match (plain, patched) {
                (Some(bits), _) => bits,
                (None, Some((under, bits))) if under == cell.style_bits() => bits,
                (None, _) => {
                    let bits = self
                        .tables
                        .style_bits(self.tables.get().style(cell).patch(style));
                    patched = Some((cell.style_bits(), bits));
                    bits
                }
            };
            if cell.is_narrow() {
                self.cells[start + offset] = Cell::ascii(byte, bits);
            } else {
                let column = first.saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
                let symbol = &content[skip + offset..=skip + offset];
                self.put_packed(Point::new(column, y), symbol, 1, bits);
            }
        }
    }

    fn put_cell(&mut self, point: Point, symbol: &str, width: u16, style: Style, overlay: bool) {
        let style = if overlay {
            let Some(existing) = self.raw(point) else {
                return;
            };
            self.tables.get().style(existing).patch(style)
        } else {
            style
        };
        let style = self.tables.style_bits(style);
        self.put_packed(point, symbol, width, style);
    }

    /// Fill `area` with `style`, then write `line` with that style applied as
    /// a fallback behind every span.
    pub fn write_line_with_fallback_style(&mut self, area: Rect, line: &Line, style: Style) {
        self.fill(area, " ", style);
        self.write_line_cells(area, line, false, style);
    }

    /// Return plain symbols for one absolute row in this buffer.
    #[must_use]
    pub fn row_symbols(&self, y: u16) -> Option<String> {
        if y < self.area.y || y >= self.area.bottom() {
            return None;
        }
        let mut row = String::new();
        for x in self.area.x..self.area.right() {
            if let Some(cell) = self.get(Point::new(x, y)) {
                row.push_str(cell.symbol.as_str());
            }
        }
        Some(row)
    }

    /// Move the cells of `band` by `shift` rows, as a terminal scroll inside
    /// margins does: positive moves content toward row 0. Rows the shift
    /// exposes become default cells; columns outside `band` do not move.
    pub(crate) fn shift_band(&mut self, band: Rect, shift: i64) {
        let band = self.area.intersection(band);
        if band.is_empty() || shift == 0 {
            return;
        }
        let width = usize::from(self.area.width);
        let left = usize::from(band.x - self.area.x);
        let columns = usize::from(band.width);
        let top = usize::from(band.y - self.area.y);
        let height = usize::from(band.height);
        let moved = usize::try_from(shift.unsigned_abs())
            .unwrap_or(usize::MAX)
            .min(height);
        let row = |offset: usize| (top + offset) * width + left;
        // Rows move as memory: a full-width band is one move, a narrower one a copy per row.
        if columns == width {
            let (start, end) = (row(0), row(height));
            if shift > 0 {
                self.cells.copy_within(start + moved * width..end, start);
                self.cells[end - moved * width..end].fill(Cell::BLANK);
            } else {
                self.cells
                    .copy_within(start..end - moved * width, start + moved * width);
                self.cells[start..start + moved * width].fill(Cell::BLANK);
            }
            return;
        }
        if shift > 0 {
            for offset in 0..height - moved {
                let source = row(offset + moved);
                self.cells
                    .copy_within(source..source + columns, row(offset));
            }
            for offset in height - moved..height {
                self.cells[row(offset)..row(offset) + columns].fill(Cell::BLANK);
            }
        } else {
            for offset in (moved..height).rev() {
                let source = row(offset - moved);
                self.cells
                    .copy_within(source..source + columns, row(offset));
            }
            for offset in 0..moved {
                self.cells[row(offset)..row(offset) + columns].fill(Cell::BLANK);
            }
        }
    }

    /// Move the cells of `band` by `shift` rows like [`Self::shift_band`], first blanking any
    /// wide grapheme its left or right edge cuts, so every grapheme stays whole.
    pub(crate) fn move_band(&mut self, band: Rect, shift: i64) {
        let band = self.area.intersection(band);
        if band.is_empty() {
            return;
        }
        for y in band.y..band.bottom() {
            if self
                .raw(Point::new(band.x, y))
                .is_some_and(Cell::is_wide_continuation)
            {
                self.clear_span_at(Point::new(band.x, y));
            }
            let last = Point::new(band.right() - 1, y);
            if self.raw(last).is_some_and(Cell::is_wide_leader) {
                self.clear_span_at(last);
            }
        }
        if shift.unsigned_abs() >= u64::from(band.height) {
            self.fill(band, " ", Style::new());
        } else {
            self.shift_band(band, shift);
        }
    }

    /// Whether no wide grapheme crosses the left or right edge of `band` in
    /// any of its rows, so moving the band's cells keeps every grapheme whole.
    pub(crate) fn band_has_clean_margins(&self, band: Rect) -> bool {
        (band.y..band.bottom()).all(|y| {
            let left = self.raw(Point::new(band.x, y));
            let right = self.raw(Point::new(band.right().saturating_sub(1), y));
            !left.is_some_and(Cell::is_wide_continuation)
                && !right.is_some_and(Cell::is_wide_leader)
        })
    }

    /// Cells of `band` in `current` that differ from this buffer once its
    /// band is moved by `shift` rows (see [`Self::shift_band`]); `shift == 0`
    /// counts plain differences. Both buffers must share one area.
    pub(crate) fn band_changes(&self, current: &Self, band: Rect, shift: i64) -> usize {
        let band = self.area.intersection(band);
        let mut changed = 0;
        for y in band.y..band.bottom() {
            let source = u16::try_from(i64::from(y) + shift)
                .ok()
                .filter(|source| (band.y..band.bottom()).contains(source));
            let (Some(start), Some(end)) = (
                current.index(Point::new(band.x, y)),
                current.index(Point::new(band.right() - 1, y)),
            ) else {
                continue;
            };
            let new = &current.cells[start..=end];
            match source.and_then(|source| self.index(Point::new(band.x, source))) {
                Some(old) => {
                    let old = &self.cells[old..old + new.len()];
                    let mut matcher = CellMatcher::new(current.tables.get(), self.tables.get());
                    changed += new
                        .iter()
                        .zip(old)
                        .filter(|(new, old)| !matcher.same(**new, **old))
                        .count();
                }
                None => changed += new.iter().filter(|cell| **cell != Cell::BLANK).count(),
            }
        }
        changed
    }

    /// The compact cell at `point`.
    /// Whether the `len` cells along the row from `at` are the same cells in this buffer and in
    /// `other` (as [`Self::get`] reads them). Cells stored alike are the same without resolving
    /// them when neither names a table entry or both buffers share their tables; the rest are
    /// compared resolved.
    pub(crate) fn same_run(&self, other: &Self, at: Point, len: u16) -> bool {
        let len = usize::from(len);
        let (Some(mine), Some(theirs)) = (self.index(at), other.index(at)) else {
            return self.get(at) == other.get(at);
        };
        let (Some(mine), Some(theirs)) = (
            self.cells.get(mine..mine + len),
            other.cells.get(theirs..theirs + len),
        ) else {
            return (at.x..at.x.saturating_add(u16::try_from(len).unwrap_or(u16::MAX)))
                .all(|x| self.get(Point::new(x, at.y)) == other.get(Point::new(x, at.y)));
        };
        let shared = self.tables.same(&other.tables);
        mine.iter().zip(theirs).all(|(a, b)| {
            (a == b && (shared || !a.uses_tables()))
                || CellRef::new(a, self.tables.get()) == CellRef::new(b, other.tables.get())
        })
    }

    /// Whether the `len` cells along this buffer's row from `at` are the same cells as `other`'s
    /// along its row from `other_at` (as [`Self::get`] reads them), resolving only cells that
    /// are not stored alike (see [`Self::same_run`]).
    pub(crate) fn same_run_at(&self, at: Point, other: &Self, other_at: Point, len: u16) -> bool {
        let count = usize::from(len);
        let mine = self
            .index(at)
            .and_then(|start| self.cells.get(start..start + count));
        let theirs = other
            .index(other_at)
            .and_then(|start| other.cells.get(start..start + count));
        let (Some(mine), Some(theirs)) = (mine, theirs) else {
            return (0..len).all(|offset| {
                self.get(Point::new(at.x.saturating_add(offset), at.y))
                    == other.get(Point::new(other_at.x.saturating_add(offset), other_at.y))
            });
        };
        let shared = self.tables.same(&other.tables);
        mine.iter().zip(theirs).all(|(a, b)| {
            (a == b && (shared || !a.uses_tables()))
                || CellRef::new(a, self.tables.get()) == CellRef::new(b, other.tables.get())
        })
    }

    pub(crate) fn raw(&self, point: Point) -> Option<Cell> {
        self.index(point)
            .and_then(|index| self.cells.get(index))
            .copied()
    }

    fn index(&self, point: Point) -> Option<usize> {
        if !self.area.contains(point) {
            return None;
        }
        let x = usize::from(point.x.saturating_sub(self.area.x));
        let y = usize::from(point.y.saturating_sub(self.area.y));
        Some(y * usize::from(self.area.width) + x)
    }
}

#[cfg(feature = "serde")]
mod transport {
    //! The transport form of a buffer: its area and every cell's symbol, style, width and
    //! continuation flag, as the cells were before they were compact.

    use super::{Buffer, Cell, CellRef, SharedTables};
    use crate::geometry::Rect;
    use crate::style::Style;

    #[derive(serde::Serialize)]
    #[serde(rename = "Cell")]
    struct CellOut<'a> {
        symbol: &'a str,
        style: Style,
        width: u8,
        wide_continuation: bool,
    }

    struct CellsOut<'a>(&'a Buffer);

    impl serde::Serialize for CellsOut<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_seq(self.0.cells().iter().map(|cell: CellRef<'_>| CellOut {
                symbol: cell.symbol.as_str(),
                style: cell.style,
                width: cell.width(),
                wide_continuation: cell.is_wide_continuation(),
            }))
        }
    }

    #[derive(serde::Serialize)]
    #[serde(rename = "Buffer")]
    struct BufferOut<'a> {
        area: Rect,
        cells: CellsOut<'a>,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename = "Cell")]
    struct CellIn {
        symbol: String,
        style: Style,
        width: u8,
        wide_continuation: bool,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename = "Buffer")]
    struct BufferIn {
        area: Rect,
        cells: Vec<CellIn>,
    }

    impl serde::Serialize for Buffer {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            BufferOut {
                area: self.area,
                cells: CellsOut(self),
            }
            .serialize(serializer)
        }
    }

    impl<'de> serde::Deserialize<'de> for Buffer {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let decoded = BufferIn::deserialize(deserializer)?;
            let mut tables = SharedTables::default();
            let cells = decoded
                .cells
                .iter()
                .map(|cell| {
                    if cell.width > 3 {
                        return Err(serde::de::Error::custom("cell width above 3"));
                    }
                    let style = tables.style_bits(cell.style);
                    Ok(tables.cell(&cell.symbol, cell.width, cell.wide_continuation, style))
                })
                .collect::<Result<Vec<Cell>, D::Error>>()?;
            Ok(Self {
                area: decoded.area,
                cells,
                tables,
                spill: None,
            })
        }
    }
}

// Ordinary cells are text, not terminal protocol. Replace a control-containing
// symbol with one visible cell; callers wanting ANSI styles must parse first.
const REPLACEMENT: &str = "\u{fffd}";

fn is_safe_symbol(symbol: &str) -> bool {
    match symbol.as_bytes() {
        [byte] => !byte.is_ascii_control(),
        _ => !symbol.chars().any(char::is_control),
    }
}

pub(crate) fn safe_symbol(symbol: &str) -> &str {
    if is_safe_symbol(symbol) {
        symbol
    } else {
        REPLACEMENT
    }
}

/// Cells [`Buffer::write_line`] advances for one grapheme: 0 for zero-width
/// graphemes (which paint nothing), 1 for narrow and control-containing ones
/// (painted as their replacement), 2 for wide ones.
pub(crate) fn grapheme_width(grapheme: &str) -> u16 {
    u16::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(2)
}

#[cfg(test)]
mod tests {
    use super::{Buffer, Cell};
    use crate::geometry::{Point, Rect};
    use crate::link::LinkKey;
    use crate::style::{Color, Modifier, Style};
    use crate::text::{Line, Span};

    #[test]
    fn reset_recycles_a_painted_buffer_into_a_blank_one() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 2));
        buffer.fill(buffer.area(), "界", Style::new().bg(Color::Red));
        buffer.set_cell(Point::new(5, 1), "x", Style::new());
        for area in [
            Rect::new(0, 0, 6, 2),
            Rect::new(2, 1, 3, 4),
            Rect::new(0, 0, 1, 1),
        ] {
            let mut recycled = buffer.clone();
            recycled.reset(area);
            assert_eq!(recycled, Buffer::empty(area), "{area:?}");
        }
    }

    #[test]
    fn clone_from_copies_into_existing_storage() {
        let mut source = Buffer::empty(Rect::new(0, 0, 4, 1));
        source.write_line(source.area(), &Line::raw("a界b"));
        let mut target = Buffer::empty(Rect::new(1, 1, 8, 3));
        target.fill(target.area(), "z", Style::new());
        target.clone_from(&source);
        assert_eq!(target, source);
    }

    #[test]
    fn repainting_in_place_matches_a_fresh_buffer() {
        let style = Style::new().fg(Color::Blue);
        let paint = |buffer: &mut Buffer, text: &str| {
            buffer.fill(buffer.area(), " ", Style::new());
            buffer.write_line(
                buffer.area(),
                &Line::from_spans([Span::styled(text, style)]),
            );
        };
        let mut reused = Buffer::empty(Rect::new(0, 0, 8, 1));
        for text in ["界界界界", "plain", "e\u{301}x界", "\x1b!", ""] {
            paint(&mut reused, text);
            let mut fresh = Buffer::empty(reused.area());
            paint(&mut fresh, text);
            assert_eq!(reused, fresh, "{text:?}");
            reused.debug_assert_valid_wide_spans();
        }
    }

    #[test]
    fn cell_controls_are_replaced_before_width_accounting() {
        for text in ["\x1b", "\r\n", "\t", "\x07", "\u{9b}", "\x1b[2J"] {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
            buffer.set_cell(Point::new(0, 0), text, Style::new());
            assert_eq!(buffer.row_symbols(0).unwrap(), "�       ");
        }
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 1));
        buffer.write_line(buffer.area(), &Line::raw("\x1b[31mred\x1b[0m"));
        assert_eq!(buffer.row_symbols(0).unwrap(), "�[31mred�[0m        ");
    }

    #[test]
    fn clipped_fill_matches_repeated_text_rendering() {
        let style = Style::new().bg(Color::Red);
        for symbol in ["a", "界", "e\u{301}"] {
            let line = Line::from_spans([Span::styled(symbol.repeat(12), style)]);
            for buffer_left in 0..5 {
                for buffer_width in 0..7 {
                    let viewport = Rect::new(buffer_left, 2, buffer_width, 1);
                    for left in 0..5 {
                        for width in 0..7 {
                            let requested = Rect::new(left, 2, width, 1);
                            let mut filled = Buffer::empty(viewport);
                            filled.fill(viewport, "x", Style::new());
                            let mut written = filled.clone();
                            filled.fill(requested, symbol, style);
                            written.write_line(requested, &line);
                            assert_eq!(
                                filled.cells(),
                                written.cells(),
                                "symbol={symbol:?}, viewport={viewport:?}, requested={requested:?}"
                            );
                            filled.debug_assert_valid_wide_spans();
                            written.debug_assert_valid_wide_spans();
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fill_preserves_tile_alignment_when_left_clipped() {
        let style = Style::new().bg(Color::Red);
        for left in 1..5 {
            let area = Rect::new(left, 2, 4, 1);
            let mut buffer = Buffer::empty(area);
            buffer.fill(Rect::new(0, 2, 8, 1), "界", style);
            let expected = if left % 2 == 0 { "界界" } else { " 界 " };
            assert_eq!(buffer.row_symbols(2).as_deref(), Some(expected));
            assert!(buffer.cells().iter().all(|cell| cell.style == style));
            buffer.debug_assert_valid_wide_spans();
        }
    }

    #[test]
    fn fill_tiles_wide_glyphs_without_overwriting_continuations() {
        let area = Rect::new(2, 3, 7, 2);
        let mut buffer = Buffer::empty(area);
        buffer.fill(area, "x", Style::new());
        let style = Style::new().bg(Color::Red);
        buffer.fill(Rect::new(3, 3, 5, 2), "界", style);
        for y in 3..5 {
            assert_eq!(buffer.row_symbols(y).as_deref(), Some("x界界 x"));
            for x in 3..8 {
                assert_eq!(buffer.get(Point::new(x, y)).unwrap().style, style);
            }
            assert_eq!(buffer.get(Point::new(8, y)).unwrap().style, Style::new());
        }
        buffer.debug_assert_valid_wide_spans();
    }

    #[test]
    fn set_cell_blanks_wide_glyph_without_room_for_continuation() {
        let mut buffer = Buffer::empty(Rect::new(4, 2, 2, 1));
        let style = Style::new().bg(Color::Red);
        buffer.set_cell(Point::new(4, 2), "界", Style::new());
        buffer.set_cell(Point::new(5, 2), "界", style);
        assert_eq!(buffer.row_symbols(2).as_deref(), Some("  "));
        assert_eq!(buffer.get(Point::new(5, 2)).unwrap().style, style);
        assert!(!buffer.get(Point::new(5, 2)).unwrap().is_wide_leader());
        buffer.debug_assert_valid_wide_spans();
    }

    #[test]
    fn write_line_blanks_visible_half_of_left_clipped_wide_glyph() {
        let area = Rect::new(1, 0, 3, 1);
        let mut buffer = Buffer::empty(area);
        buffer.fill(area, "x", Style::new());
        let style = Style::new().bg(Color::Red);
        buffer.write_line(
            Rect::new(0, 0, 4, 1),
            &Line::from_spans([Span::styled("界a", style)]),
        );
        assert_eq!(buffer.row_symbols(0).as_deref(), Some(" ax"));
        assert_eq!(buffer.get(Point::new(1, 0)).unwrap().style, style);
        assert_eq!(buffer.get(Point::new(2, 0)).unwrap().style, style);
        assert_eq!(buffer.get(Point::new(3, 0)).unwrap().style, Style::new());
        buffer.debug_assert_valid_wide_spans();
    }

    #[test]
    fn write_line_does_not_extend_wide_glyph_past_requested_area() {
        let area = Rect::new(0, 0, 4, 1);
        let mut buffer = Buffer::empty(area);
        buffer.fill(area, "x", Style::new());
        let style = Style::new().bg(Color::Red);
        buffer.write_line(
            Rect::new(1, 0, 1, 1),
            &Line::from_spans([Span::styled("界", style)]),
        );
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("x xx"));
        assert_eq!(buffer.get(Point::new(1, 0)).unwrap().style, style);
        assert_eq!(buffer.get(Point::new(2, 0)).unwrap().style, Style::new());
        buffer.debug_assert_valid_wide_spans();
    }

    #[test]
    fn wide_damage_expansion_closes_all_small_row_topologies() {
        let area = Rect::new(2, 3, 6, 1);
        let rows = (0_u16..32)
            .filter(|mask| mask & (mask << 1) == 0)
            .map(|mask| {
                let mut buffer = Buffer::empty(area);
                for x in 0..5 {
                    if mask & (1 << x) != 0 {
                        buffer.set_cell(Point::new(area.x + x, area.y), "界", Style::new());
                    }
                }
                buffer
            })
            .collect::<Vec<_>>();
        for current in &rows {
            for previous in &rows {
                for left in area.x..area.right() {
                    for right in left + 1..=area.right() {
                        let requested = Rect::new(left, area.y, right - left, 1);
                        let expanded = current.expand_regions_to_cell_spans(previous, &[requested]);
                        let rect = expanded[0];
                        assert!(rect.x <= left && rect.right() >= right);
                        assert_eq!(rect.intersection(area), rect);
                        for buffer in [current, previous] {
                            assert!(
                                !buffer
                                    .get(Point::new(rect.x, area.y))
                                    .unwrap()
                                    .is_wide_continuation()
                            );
                            assert!(
                                !buffer
                                    .get(Point::new(rect.right() - 1, area.y))
                                    .unwrap()
                                    .is_wide_leader()
                            );
                        }
                        assert_eq!(
                            current.expand_regions_to_cell_spans(previous, &expanded),
                            expanded
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn wide_damage_expansion_revisits_rows_and_both_buffers_until_stable() {
        let area = Rect::new(0, 0, 8, 2);
        let mut current = Buffer::empty(area);
        let mut previous = Buffer::empty(area);
        current.write_line(Rect::new(0, 0, 8, 1), &Line::raw("界界界界"));
        previous.write_line(Rect::new(0, 1, 8, 1), &Line::raw("a界界界b"));
        let expanded = current.expand_regions_to_cell_spans(&previous, &[Rect::new(3, 0, 2, 2)]);
        assert_eq!(expanded, vec![area]);
        assert_eq!(
            current.expand_regions_to_cell_spans(&previous, &expanded),
            expanded
        );
    }

    #[test]
    fn wide_damage_expansion_preserves_original_right_edge() {
        let area = Rect::new(2, 3, 8, 1);
        let mut buffer = Buffer::empty(area);
        buffer.write_line(area, &Line::raw("界ab界cd"));
        let other = Buffer::empty(area);
        for (current, previous) in [(&buffer, &other), (&other, &buffer)] {
            assert_eq!(
                current.expand_regions_to_cell_spans(previous, &[Rect::new(3, 3, 3, 1)]),
                vec![Rect::new(2, 3, 4, 1)]
            );
            assert_eq!(
                current.expand_regions_to_cell_spans(previous, &[Rect::new(3, 3, 4, 1)]),
                vec![Rect::new(2, 3, 6, 1)]
            );
        }
    }

    #[test]
    fn set_cell_ignores_points_outside_buffer() {
        let mut buffer = Buffer::empty(Rect::new(2, 3, 4, 2));

        buffer.set_cell(Point::new(1, 3), "x", Style::new());
        buffer.set_cell(Point::new(2, 3), "y", Style::new());

        assert_eq!(buffer.row_symbols(3).as_deref(), Some("y   "));
    }

    #[test]
    fn narrow_fill_clears_wide_graphemes_cut_by_its_edges() {
        let area = Rect::new(0, 0, 8, 1);
        let mut buffer = Buffer::empty(area);
        buffer.write_line(area, &Line::raw("界界界界"));
        let style = Style::new().bg(Color::Red);
        // Columns 3..5 cut the second grapheme's continuation and the third's leader.
        buffer.fill(Rect::new(3, 0, 2, 1), "x", style);
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("界 xx 界"));
        for x in 3..5 {
            assert_eq!(buffer.get(Point::new(x, 0)).unwrap().style, style);
        }
        buffer.debug_assert_valid_wide_spans();
    }

    #[test]
    fn ascii_text_over_wide_graphemes_clears_the_halves_it_cuts() {
        let area = Rect::new(0, 0, 4, 1);
        let mut buffer = Buffer::empty(area);
        buffer.write_line(area, &Line::raw("界界"));
        buffer.write_line(Rect::new(1, 0, 2, 1), &Line::raw("abc"));
        assert_eq!(buffer.row_symbols(0).as_deref(), Some(" ab "));
        buffer.debug_assert_valid_wide_spans();
    }

    #[test]
    fn fill_clips_to_area_and_buffer() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));

        buffer.fill(Rect::new(1, 0, 4, 1), "x", Style::new());

        assert_eq!(buffer.row_symbols(0).as_deref(), Some(" xxx"));
        assert_eq!(buffer.row_symbols(1).as_deref(), Some("    "));
    }

    #[test]
    fn write_line_clips_to_area_and_buffer() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
        let line = Line::raw("abcdef");

        buffer.write_line(Rect::new(2, 0, 2, 1), &line);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("  ab "));
    }

    #[test]
    fn write_line_preserves_span_styles() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        let style = Style::new().fg(Color::Red);
        let line = Line::from_spans(vec![Span::styled("a", style), Span::raw("b")]);

        buffer.write_line(Rect::new(0, 0, 2, 1), &line);

        assert_eq!(
            buffer.get(Point::new(0, 0)).map(|cell| cell.style),
            Some(style)
        );
        assert_eq!(
            buffer.get(Point::new(1, 0)).map(|cell| cell.style),
            Some(Style::new())
        );
    }

    #[test]
    fn write_line_with_fallback_style_fills_row_and_patches_spans() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        let fallback = Style::new().fg(Color::White).bg(Color::Black);
        let explicit = Style::new().fg(Color::Red);
        let line = Line::from_spans(vec![Span::styled("a", explicit)]);

        buffer.write_line_with_fallback_style(Rect::new(0, 0, 4, 1), &line, fallback);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("a   "));
        assert_eq!(
            buffer.get(Point::new(0, 0)).map(|cell| cell.style),
            Some(fallback.patch(explicit))
        );
        assert_eq!(
            buffer.get(Point::new(1, 0)).map(|cell| cell.style),
            Some(fallback)
        );
    }

    #[test]
    fn overwriting_either_half_of_wide_span_clears_complete_topology() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        buffer.write_line(Rect::new(0, 0, 4, 1), &Line::raw("A👩🏽‍💻B"));
        buffer.set_cell(Point::new(2, 0), "X", Style::new());
        buffer.debug_assert_valid_wide_spans();

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("A XB"));
        assert!(!buffer.get(Point::new(1, 0)).unwrap().is_wide_leader());
        assert!(!buffer.get(Point::new(2, 0)).unwrap().is_wide_continuation());
    }

    #[test]
    fn damage_regions_expand_over_wide_leader_and_continuation() {
        let previous = Buffer::empty(Rect::new(0, 0, 4, 1));
        let mut current = previous.clone();
        current.write_line(Rect::new(0, 0, 4, 1), &Line::raw("A👩🏽‍💻B"));

        assert_eq!(
            current.expand_regions_to_cell_spans(&previous, &[Rect::new(2, 0, 1, 1)]),
            [Rect::new(1, 0, 2, 1)]
        );
        assert_eq!(
            current.expand_regions_to_cell_spans(&previous, &[Rect::new(1, 0, 1, 1)]),
            [Rect::new(1, 0, 2, 1)]
        );
    }

    #[test]
    fn write_line_preserves_combining_graphemes() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        let line = Line::raw("e\u{301}x");

        buffer.write_line(Rect::new(0, 0, 2, 1), &line);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("e\u{301}x"));
    }

    #[test]
    fn write_line_preserves_emoji_zwj_sequence() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let line = Line::raw("👨‍👩‍👧‍👦x");

        buffer.write_line(Rect::new(0, 0, 3, 1), &line);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("👨‍👩‍👧‍👦x"));
        assert_eq!(
            buffer
                .get(Point::new(1, 0))
                .map(|cell| cell.symbol.as_str()),
            Some("")
        );
    }

    /// Graphemes too long to store inline, wide and narrow.
    const FAMILY: &str = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
    const THUMB: &str = "\u{1f44d}\u{1f3fd}";
    const STACKED: &str = "a\u{301}\u{302}\u{303}\u{304}";

    fn linked(uri: &str) -> Style {
        Style::new()
            .fg(Color::Rgb(1, 2, 3))
            .add_modifier(Modifier::UNDERLINE)
            .link(LinkKey::of(uri, None))
    }

    fn rich() -> Style {
        Style::new()
            .bg(Color::Indexed(42))
            .underline_color(Color::Green)
    }

    /// Row 0 of a 12x2 buffer: every kind of cell a table holds, written in `order`.
    fn paint_rich(buffer: &mut Buffer, order: &[usize]) {
        for &index in order {
            match index {
                0 => buffer.set_cell(Point::new(0, 0), FAMILY, linked("https://example.com/a")),
                1 => buffer.set_cell(Point::new(2, 0), THUMB, rich()),
                2 => buffer.set_cell(Point::new(4, 0), STACKED, linked("https://example.com/b")),
                3 => buffer.write_line(
                    Rect::new(5, 0, 7, 1),
                    &Line::from_spans([Span::styled("ok\u{754c}", rich())]),
                ),
                _ => buffer.fill(Rect::new(0, 1, 12, 1), STACKED, Style::new().fg(Color::Red)),
            }
        }
    }

    #[test]
    fn long_graphemes_and_rich_styles_read_back_as_written() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 2));
        paint_rich(&mut buffer, &[0, 1, 2, 3, 4]);
        buffer.debug_assert_valid_wide_spans();
        let cell = |x| buffer.get(Point::new(x, 0)).unwrap();
        assert_eq!(cell(0).symbol.as_str(), FAMILY);
        assert!(cell(0).is_wide_leader());
        assert!(cell(1).is_wide_continuation());
        assert_eq!(cell(1).style, linked("https://example.com/a"));
        assert_eq!(cell(2).symbol.as_str(), THUMB);
        assert_eq!(cell(2).style, rich());
        assert_eq!(cell(4).symbol.as_str(), STACKED);
        assert_eq!(cell(4).width(), 1);
        assert_eq!(cell(7).symbol.as_str(), "\u{754c}");
        assert_eq!(
            buffer.row_symbols(1).unwrap(),
            STACKED.repeat(12),
            "a narrow long grapheme fills every cell"
        );
        assert!(buffer.tables().len() <= 6, "each value is held once");
    }

    #[test]
    fn buffers_compare_by_content_whatever_order_their_tables_were_built_in() {
        let mut forward = Buffer::empty(Rect::new(0, 0, 12, 2));
        let mut backward = Buffer::empty(Rect::new(0, 0, 12, 2));
        // Unused entries first, so the indexes differ.
        backward.set_cell(
            Point::new(0, 0),
            "an entry no cell keeps",
            rich().fg(Color::Blue),
        );
        paint_rich(&mut forward, &[0, 1, 2, 3, 4]);
        paint_rich(&mut backward, &[4, 3, 2, 1, 0]);
        assert_ne!(forward.raw_cells(), backward.raw_cells());
        assert_eq!(forward, backward);
        backward.set_cell(Point::new(4, 0), STACKED, rich());
        assert_ne!(forward, backward);
    }

    #[test]
    fn reset_reuses_cell_storage_and_empties_the_tables() {
        let area = Rect::new(0, 0, 12, 2);
        let mut buffer = Buffer::empty(area);
        paint_rich(&mut buffer, &[0, 1, 2, 3, 4]);
        let storage = buffer.raw_cells().as_ptr();
        buffer.reset(area);
        assert_eq!(buffer.raw_cells().as_ptr(), storage);
        assert!(buffer.tables().is_empty());
        assert_eq!(buffer, Buffer::empty(area));
        paint_rich(&mut buffer, &[0, 1, 2, 3, 4]);
        let mut fresh = Buffer::empty(area);
        paint_rich(&mut fresh, &[0, 1, 2, 3, 4]);
        assert_eq!(buffer, fresh);
        // A shared clone keeps its tables; the reset buffer drops its handle.
        let clone = buffer.clone();
        buffer.reset(area);
        assert_eq!(clone, fresh);
        assert!(buffer.tables().is_empty());
    }

    #[test]
    fn tables_stay_bounded_when_a_buffer_is_painted_over_in_place() {
        let area = Rect::new(0, 0, 8, 2);
        let mut buffer = Buffer::empty(area);
        for frame in 0..5_000_u32 {
            let x = u16::try_from(frame % 8).unwrap();
            let blue = u8::try_from(frame % 251).unwrap();
            buffer.set_cell(
                Point::new(x, 0),
                marked(frame),
                Style::new().underline_color(Color::Rgb(0, 0, blue)),
            );
            buffer.set_cell(Point::new(x, 1), marked(frame + 100_000), Style::new());
            assert!(
                buffer.tables().len() <= 256 + 3,
                "frame {frame}: {}",
                buffer.tables().len()
            );
        }
        // What is left reads back as written.
        let last = 4_999_u32;
        assert_eq!(
            buffer
                .get(Point::new(u16::try_from(last % 8).unwrap(), 1))
                .unwrap()
                .symbol,
            marked(last + 100_000)
        );
    }

    /// A one-cell grapheme too long to store inline, distinct for each `n`: a base letter and
    /// five combining marks spelling `n`.
    fn marked(n: u32) -> String {
        std::iter::once('e')
            .chain((0..5).map(|digit| char::from_u32(0x300 + ((n >> (4 * digit)) & 0xf)).unwrap()))
            .collect()
    }

    #[test]
    fn wide_long_graphemes_stay_whole_at_the_edges() {
        let area = Rect::new(3, 0, 4, 1);
        for x in 3..7 {
            let mut buffer = Buffer::empty(area);
            buffer.fill(area, STACKED, rich());
            buffer.set_cell(Point::new(x, 0), FAMILY, linked("https://example.com"));
            buffer.debug_assert_valid_wide_spans();
            let cell = buffer.get(Point::new(x, 0)).unwrap();
            if x + 1 < 7 {
                assert_eq!(cell.symbol, FAMILY);
                assert!(
                    buffer
                        .get(Point::new(x + 1, 0))
                        .unwrap()
                        .is_wide_continuation()
                );
                // Overwriting the continuation clears the leader.
                buffer.set_cell(Point::new(x + 1, 0), "z", Style::new());
                assert_eq!(buffer.get(Point::new(x, 0)).unwrap().symbol, " ");
            } else {
                assert_eq!(cell.symbol, " ", "no room for the continuation");
                assert_eq!(cell.style, linked("https://example.com"));
            }
            buffer.debug_assert_valid_wide_spans();
        }
    }

    #[test]
    fn copies_between_buffers_keep_what_cells_show() {
        let area = Rect::new(0, 0, 12, 2);
        let mut source = Buffer::empty(area);
        paint_rich(&mut source, &[0, 1, 2, 3, 4]);
        // A target with tables of its own, built in another order.
        let fresh_target = || {
            let mut target = Buffer::empty(area);
            target.set_cell(
                Point::new(11, 1),
                "a long grapheme of its own",
                rich().fg(Color::Cyan),
            );
            target.set_cell(
                Point::new(10, 1),
                STACKED,
                Style::new().underline_color(Color::Red),
            );
            target
        };
        let expected = |target: &Buffer, copied: Rect| {
            for y in 0..2 {
                for x in 0..12 {
                    let point = Point::new(x, y);
                    let shown = target.get(point).unwrap();
                    if copied.contains(point) {
                        assert_eq!(shown, source.get(point).unwrap(), "{point:?}");
                    } else {
                        assert_eq!(shown, fresh_target().get(point).unwrap(), "{point:?}");
                    }
                }
            }
        };
        let regions = [Rect::new(0, 0, 6, 1), Rect::new(0, 1, 9, 1)];
        let mut target = fresh_target();
        target.copy_regions_from(&source, &regions);
        for region in regions {
            for y in region.y..region.bottom() {
                for x in region.x..region.right() {
                    assert_eq!(target.get(Point::new(x, y)), source.get(Point::new(x, y)));
                }
            }
        }
        let mut target = fresh_target();
        target.copy_span_from(&source, 0, 0..9);
        expected(&target, Rect::new(0, 0, 9, 1));
        let mut target = fresh_target();
        target.copy_row_span_from(&source, 0, 0, 0..6);
        expected(&target, Rect::new(0, 0, 6, 1));

        // Into a buffer with no tables: the source's are shared, nothing is re-interned.
        let mut blank = Buffer::empty(area);
        blank.copy_span_from(&source, 0, 0..12);
        assert!(blank.tables.same(&source.tables));
        assert_eq!(blank.row_symbols(0), source.row_symbols(0));

        // Offset copies, clipped at both buffers' edges.
        let mut shifted = Buffer::empty(Rect::new(0, 0, 6, 2));
        shifted.set_cell(Point::new(5, 1), "its own long grapheme", Style::new());
        shifted.copy_cells_from(&source, Rect::new(2, 0, 10, 2), Point::new(0, 0));
        for y in 0..2 {
            for x in 0..6 {
                assert_eq!(
                    shifted.get(Point::new(x, y)),
                    source.get(Point::new(x + 2, y)),
                    "({x}, {y})"
                );
            }
        }
        let mut clipped = Buffer::empty(Rect::new(0, 0, 6, 2));
        clipped.copy_cells_from(&source, Rect::new(0, 0, 4, 2), Point::new(4, 1));
        assert_eq!(clipped.get(Point::new(4, 1)), source.get(Point::new(0, 0)));
        assert_eq!(clipped.get(Point::new(5, 1)), source.get(Point::new(1, 0)));
        assert_eq!(clipped.get(Point::new(3, 1)).unwrap().cell(), Cell::BLANK);

        // Whole-buffer copies share the tables.
        let mut copy = fresh_target();
        copy.clone_from(&source);
        assert_eq!(copy, source);
        assert!(copy.tables.same(&source.tables));
    }

    #[test]
    fn restyling_keeps_symbols_and_patches_each_cell() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 2));
        paint_rich(&mut buffer, &[0, 1, 2, 3, 4]);
        let before = buffer.clone();
        let tint = Style::new().bg(Color::Black);
        buffer.restyle(Rect::new(1, 0, 20, 1), |style| style.patch(tint));
        for x in 0..12 {
            let point = Point::new(x, 0);
            let (old, new) = (before.get(point).unwrap(), buffer.get(point).unwrap());
            assert_eq!(new.symbol, old.symbol);
            assert_eq!(new.width(), old.width());
            let expected = if x == 0 {
                old.style
            } else {
                old.style.patch(tint)
            };
            assert_eq!(new.style, expected, "{x}");
        }
        assert_eq!(buffer.row_symbols(1), before.row_symbols(1));
    }

    #[test]
    fn verbatim_cells_are_installed_exactly() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        buffer.set_cell_verbatim(Point::new(0, 0), "\x1b[2J", rich(), 2, false);
        buffer.set_cell_verbatim(Point::new(1, 0), "", rich(), 0, true);
        buffer.set_cell_verbatim(Point::new(2, 0), FAMILY, Style::new(), 9, true);
        let cell = |x| buffer.get(Point::new(x, 0)).unwrap();
        assert_eq!((cell(0).symbol.as_str(), cell(0).width()), ("\x1b[2J", 2));
        assert!(cell(1).is_wide_continuation());
        assert_eq!(cell(1).style, rich());
        assert_eq!((cell(2).symbol.as_str(), cell(2).width()), (FAMILY, 3));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn transport_round_trips_long_graphemes_and_rich_styles() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 2));
        paint_rich(&mut buffer, &[0, 1, 2, 3, 4]);
        let json = serde_json::to_string(&buffer).unwrap();
        assert!(json.contains(r#""cells":[{"symbol":"#), "{json}");
        let decoded: Buffer = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, buffer);
        let too_wide = json.replacen(r#""width":1,"wide"#, r#""width":4,"wide"#, 1);
        assert_ne!(too_wide, json);
        let error = serde_json::from_str::<Buffer>(&too_wide).map(|buffer| format!("{buffer:?}"));
        assert!(error.is_err(), "{error:?}");
    }
}
