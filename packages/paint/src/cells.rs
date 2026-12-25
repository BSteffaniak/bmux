//! The cell projection: a display list snapped onto the terminal cell grid as a
//! [`LayoutSnapshot`].
//!
//! Boxes snap to cells (borders take one cell; thin filled boxes become lines; table cell
//! borders become [`Rule`]s that join into one grid), text is split into grapheme clusters
//! with cell widths, controls and islands land in their content boxes, and links, focus
//! targets and anchors take the painted geometry.
//!
//! Items sit in their layers' coordinates; the projection places each layer where the
//! fragment tree's scroll offsets put it. A layer moved by whole cells (a scroll container's
//! offset, which the host keeps in whole cells) is projected in its own coordinates and
//! shifted by whole cells, so scrolling never changes how an item snaps.
//!
//! Painted items a clip hides entirely (no row in common with it) are left out, and only
//! the items a layer's clip may show are read (through the layer's [`RowIndex`]), so a
//! scrolled container costs what it shows. Focus targets, anchors and links are kept for the
//! whole document.
//!
//! [`RowIndex`]: crate::RowIndex

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use bmux_html_models::{
    Anchor, BorderEdge, Borders, CellPoint, CellRect, ComputedStyle, FocusRole, Focusable,
    LayoutBox, LayoutSnapshot, LineStyle, LinkRegion, NodeId, RasterIsland, Rule, RuleAxis,
    TextCluster, TextRun, TextRunKind, TextStyle,
};
use bmux_layout::geom::{Point, Rect};
use bmux_layout::snap::{CellSize, snap_rect};
use bmux_layout::tree::FragmentTree;

use crate::list::{
    BoxItem, BoxRole, ControlItem, ControlText, DisplayItem, DisplayList, IslandItem, TextItem,
};

type Snapped = bmux_layout::snap::CellRect;

/// The projected snapshot.
#[derive(Debug, Clone, Default)]
pub struct Projected {
    /// The snapshot (without viewport, title, extent or bands).
    pub snapshot: LayoutSnapshot,
    /// For each fragment [`CellPainter::paint_marking`] was asked to mark that painted, the
    /// lengths of the snapshot's boxes, rules, runs and islands right after its items:
    /// where content painted with it (a frame's, in an `<iframe>`) goes in paint order.
    pub marks: Vec<(usize, [usize; 4])>,
}

fn to_cells(rect: Snapped) -> CellRect {
    let col = rect.col.max(0);
    let row = rect.row.max(0);
    let right = rect.col_end().max(col);
    let bottom = rect.row_end().max(row);
    #[allow(clippy::cast_sign_loss)]
    // Clamped to non-negative values first.
    let cells = CellRect::new(
        col as u32,
        row as u32,
        (right - col) as u32,
        (bottom - row) as u32,
    );
    cells
}

/// Whether a clip hides an item spanning `rows` entirely: no row in common (an empty item
/// shows where its row lies inside the clip).
#[must_use]
pub fn hidden(rows: Range<u32>, clip: Option<CellRect>) -> bool {
    let Some(clip) = clip else {
        return false;
    };
    let shown = clip.rows();
    if rows.is_empty() {
        !shown.contains(&rows.start)
    } else {
        rows.end <= shown.start || rows.start >= shown.end
    }
}

/// The rows a rule covers.
const fn rule_rows(rule: &Rule) -> Range<u32> {
    match rule.axis {
        RuleAxis::Horizontal => rule.start.row..rule.start.row.saturating_add(1),
        RuleAxis::Vertical => rule.start.row..rule.start.row.saturating_add(rule.length),
    }
}

/// Where a layer is projected: shifted by whole cells after snapping its items moved by
/// `residual` px.
#[derive(Debug, Clone, Copy, Default)]
struct Placement {
    col: i32,
    row: i32,
    residual: Point,
}

/// `value` px as a whole number of `size` px cells, when it is exactly one.
#[allow(clippy::float_cmp, clippy::cast_possible_truncation)]
// Exactness is the point: only a whole-cell offset may shift snapped cells. The cast is
// bounded first.
fn whole(value: f32, size: f32) -> Option<i32> {
    let cells = (value / size).round();
    (cells * size == value && cells.abs() < 1.0e9).then_some(cells as i32)
}

fn placements(tree: &FragmentTree, cell: CellSize) -> Vec<Placement> {
    (0..tree.layers().len())
        .map(|layer| {
            let offset = tree.layer_offset(u32::try_from(layer).unwrap_or(u32::MAX));
            let total = offset.total();
            let (col, x) = whole(offset.scroll.x, cell.width)
                .map_or((0, total.x), |col| (col, offset.shift.x));
            let (row, y) = whole(offset.scroll.y, cell.height)
                .map_or((0, total.y), |row| (row, offset.shift.y));
            Placement {
                col,
                row,
                residual: Point::new(x, y),
            }
        })
        .collect()
}

/// Project `list` (built from `tree`) onto cells of `cell` CSS px, with `tree`'s layers
/// where its scroll offsets put them. [`CellPainter`] does the same, reusing what it
/// projected before.
#[must_use]
pub fn project(list: &DisplayList, tree: &FragmentTree, cell: CellSize) -> Projected {
    let _stage = bmux_layout::probe::stage(bmux_layout::probe::Stage::Projection);
    let mut projector = Projector::new(list, tree, cell);
    let mut ops = Vec::new();
    for index in shown_metadata(list, tree, &mut projector.select()) {
        for item in projector.items(index) {
            if crate::build::adds_metadata(item) {
                ops.clear();
                projector.record(item, &mut ops);
                projector.apply_phase(&ops, item.clip(), (0, 0), Phase::Metadata);
            }
        }
    }
    for index in projector.selection() {
        for item in projector.items(index) {
            ops.clear();
            projector.record(item, &mut ops);
            projector.apply_phase(&ops, item.clip(), (0, 0), Phase::Paint);
        }
    }
    projector.finish();
    Projected {
        snapshot: projector.snapshot,
        marks: Vec::new(),
    }
}

/// The fragments with metadata items that the layers' clips show (with a margin; the
/// subtrees they leave out add none), in tree order.
fn shown_metadata(list: &DisplayList, tree: &FragmentTree, filter: &mut Select<'_>) -> Vec<usize> {
    let mut out = Vec::new();
    if !list.nodes.first().is_some_and(|node| node.meta_below) || tree.get(0).is_none() {
        return out;
    }
    let mut stack = vec![0];
    while let Some(index) = stack.pop() {
        let node = &list.nodes[index];
        if node.meta {
            out.push(index);
        }
        let children = tree
            .get(index)
            .map_or(&[][..], |flat| flat.children.as_slice());
        stack.extend(
            node.meta_children(children)
                .iter()
                .rev()
                .copied()
                .filter(|&child| bmux_layout::tree::PaintFilter::keep(filter, child)),
        );
    }
    out
}

/// Project every item of `list` (built from `tree`), hidden or not.
///
/// This is the whole document at `tree`'s scroll offsets as a full repaint draws it, text a
/// scroll container hides included (cut by its clip), for whole-document queries (find in
/// page, list markers). Painting uses [`project`], which reads and keeps only what clips
/// show.
#[must_use]
pub fn project_all(list: &DisplayList, tree: &FragmentTree, cell: CellSize) -> Projected {
    let _stage = bmux_layout::probe::stage(bmux_layout::probe::Stage::Projection);
    let mut projector = Projector::new(list, tree, cell);
    projector.cull = false;
    let mut ops = Vec::new();
    for &index in list.meta_order(tree) {
        for item in projector.items(index) {
            if crate::build::adds_metadata(item) {
                ops.clear();
                projector.record(item, &mut ops);
                projector.apply_phase(&ops, item.clip(), (0, 0), Phase::Metadata);
            }
        }
    }
    for index in tree.paint_order() {
        for item in projector.items(index) {
            ops.clear();
            projector.record(item, &mut ops);
            projector.apply_phase(&ops, item.clip(), (0, 0), Phase::Paint);
        }
    }
    projector.finish();
    Projected {
        snapshot: projector.snapshot,
        marks: Vec::new(),
    }
}

/// The snapshot metadata (links, anchors, focus targets) of every item of `list`.
///
/// Every item built from `tree` counts, hidden or not, and nothing it paints is
/// projected: whole-document queries (focus traversal, fragment targets) read this.
#[must_use]
pub fn project_metadata(list: &DisplayList, tree: &FragmentTree, cell: CellSize) -> Projected {
    let _stage = bmux_layout::probe::stage(bmux_layout::probe::Stage::Metadata);
    let mut projector = Projector::new(list, tree, cell);
    projector.cull = false;
    let mut ops = Vec::new();
    for &index in list.meta_order(tree) {
        for item in projector.items(index) {
            if crate::build::adds_metadata(item) {
                ops.clear();
                projector.record(item, &mut ops);
                projector.apply_phase(&ops, item.clip(), (0, 0), Phase::Metadata);
            }
        }
    }
    projector.finish();
    Projected {
        snapshot: projector.snapshot,
        marks: Vec::new(),
    }
}

/// Project the items of `fragments` (of `tree`, in paint order, with their items built),
/// hidden or not, and with `metadata` the whole document's metadata as
/// [`project_metadata`] gives it.
///
/// Whole-document queries that need part of what the document paints (the text that may
/// hold a match, list markers, a band of rows) project only that part.
#[must_use]
pub fn project_fragments(
    list: &DisplayList,
    tree: &FragmentTree,
    cell: CellSize,
    fragments: &[usize],
    metadata: bool,
) -> Projected {
    let _stage = bmux_layout::probe::stage(bmux_layout::probe::Stage::Projection);
    let mut projector = Projector::new(list, tree, cell);
    projector.cull = false;
    let mut ops = Vec::new();
    if metadata {
        for &index in list.meta_order(tree) {
            for item in projector.items(index) {
                if crate::build::adds_metadata(item) {
                    ops.clear();
                    projector.record(item, &mut ops);
                    projector.apply_phase(&ops, item.clip(), (0, 0), Phase::Metadata);
                }
            }
        }
    }
    for &index in fragments {
        for item in projector.items(index) {
            ops.clear();
            projector.record(item, &mut ops);
            projector.apply_phase(&ops, item.clip(), (0, 0), Phase::Paint);
        }
    }
    projector.finish();
    Projected {
        snapshot: projector.snapshot,
        marks: Vec::new(),
    }
}

/// The fragments of `tree` whose subtrees reach the document rows `top` to `bottom`.
///
/// Rows are CSS px with the layers where the tree's scroll offsets put them, clips
/// ignored; the fragments come in paint order: what a band of the whole document paints.
#[must_use]
pub fn fragments_on_rows(tree: &FragmentTree, (top, bottom): (f32, f32)) -> Vec<usize> {
    let mut filter = Rows { tree, top, bottom };
    let mut out = Vec::new();
    tree.visit_paint_filtered(&mut filter, &mut |index| out.push(index));
    out
}

/// `fragments` of `tree` in paint order, walking only the subtrees that hold them.
#[must_use]
pub fn in_paint_order(tree: &FragmentTree, fragments: &[usize]) -> Vec<usize> {
    // 1: wanted; 2: holds a wanted fragment below.
    let mut marks = vec![0_u8; tree.capacity()];
    for &index in fragments {
        let Some(mark) = marks.get_mut(index) else {
            continue;
        };
        *mark |= 1;
        let mut at = tree.holder(index);
        while let Some(holder) = at {
            let Some(mark) = marks.get_mut(holder) else {
                break;
            };
            if *mark & 2 != 0 {
                break;
            }
            *mark |= 2;
            at = tree.holder(holder);
        }
    }
    let mut out = Vec::with_capacity(fragments.len());
    tree.visit_paint(
        &mut |index| marks.get(index).is_some_and(|&mark| mark != 0),
        &mut |index| {
            if marks.get(index).is_some_and(|&mark| mark & 1 != 0) {
                out.push(index);
            }
        },
    );
    out
}

/// The paint walk filter of [`fragments_on_rows`].
struct Rows<'a> {
    tree: &'a FragmentTree,
    top: f32,
    bottom: f32,
}

impl bmux_layout::tree::PaintFilter for Rows<'_> {
    fn keep(&mut self, index: usize) -> bool {
        let tree = self.tree;
        // Scroll containers' content overflows their subtrees' bounds (they clip it).
        tree.holds_scrollers(index)
            || (tree.scroll_state().viewport != Point::ZERO && tree.holds_fixed(index))
            || tree.get(index).is_none_or(|flat| {
                let bounds = tree
                    .bounds(index)
                    .translate(tree.layer_offset(flat.layer).total());
                bounds.y <= self.bottom && bounds.bottom() >= self.top
            })
    }

    fn region(&mut self, index: usize) -> Option<(f32, f32)> {
        if self.tree.scroll_state().viewport != Point::ZERO || self.tree.holds_scrollers(index) {
            return None;
        }
        let layer = self.tree.child_layer(index);
        let y = self.tree.layer_offset(layer).total().y;
        Some((self.top - y, self.bottom - y))
    }
}

/// The cell rectangles `node` paints, in paint order: its element boxes and its text runs
/// (what hit tests and node rectangles use).
#[must_use]
pub fn node_rects(
    list: &DisplayList,
    tree: &FragmentTree,
    cell: CellSize,
    node: NodeId,
) -> Vec<CellRect> {
    let projector = Projector::new(list, tree, cell);
    let mut rects = Vec::new();
    let mut ops = Vec::new();
    for (_, item) in list.items(tree).filter(|(_, item)| item.node() == node) {
        ops.clear();
        projector.record(item, &mut ops);
        rects.extend(ops.iter().filter_map(|op| match op {
            Op::NodeRect(rect) => Some(*rect),
            _ => None,
        }));
    }
    rects
}

/// The cell rectangles of every node's items in `list` (as [`node_rects`] gives one
/// node's), in one pass.
#[must_use]
pub fn all_node_rects(
    list: &DisplayList,
    tree: &FragmentTree,
    cell: CellSize,
) -> BTreeMap<NodeId, Vec<CellRect>> {
    let projector = Projector::new(list, tree, cell);
    let mut rects: BTreeMap<NodeId, Vec<CellRect>> = BTreeMap::new();
    let mut ops = Vec::new();
    for (_, item) in list.items(tree) {
        ops.clear();
        projector.record(item, &mut ops);
        let found = ops.iter().filter_map(|op| match op {
            Op::NodeRect(rect) => Some(*rect),
            _ => None,
        });
        let mut found = found.peekable();
        if found.peek().is_some() {
            rects.entry(item.node()).or_default().extend(found);
        }
    }
    rects
}

/// A projected item's cached ops, and the snapped positions they were recorded at.
#[derive(Debug, Clone)]
struct Entry {
    anchors: Anchors,
    /// The ops (`len` of them from `start` in [`Arena::ops`]), metadata ops first (`meta`
    /// of them), each phase in recording order.
    start: u32,
    len: u32,
    meta: u32,
    /// The paint that last used them.
    used: u32,
    /// The paint that recorded them.
    recorded: u32,
    /// Whether a paint after the one that recorded them used them: until then the paint
    /// moves text runs into the snapshot instead of copying them, leaving the entry
    /// `hollow`, when the item replaced one of a fragment painted before (most items of a
    /// new layout of the whole document show once; items scrolled into view show again).
    reused: bool,
    /// The text runs were moved out: a later use records the item again.
    hollow: bool,
    /// Where the item's anchors came from, when they all come from fragments of the
    /// item's layer: a later paint finds them by shifting instead of snapping again
    /// (see [`Recorded`]).
    local: Option<Recorded>,
}

/// An item's anchors less its layer's whole-cell shift, with the layer residual and the
/// origins (in layer coordinates) of the fragments they were taken from. While those
/// fragments are the same ones and all moved by one whole-cell offset (a scroll moves
/// none; a relayout that moved a subtree moves all of an item's fragments together), the
/// anchors moved by that many cells, so a scroll step or a relayout elsewhere shifts them
/// instead of snapping again.
#[derive(Debug, Clone, Copy)]
struct Recorded {
    residual: Point,
    /// (fragment, generation, origin) of each fragment the anchors read.
    sources: [(usize, u32, Point); 3],
    count: u8,
    local: Anchors,
}

impl Recorded {
    /// The local anchors now, if they still apply.
    fn now(&self, tree: &FragmentTree, residual: Point, cell: CellSize) -> Option<Anchors> {
        if self.residual != residual {
            return None;
        }
        let mut moved: Option<Point> = None;
        for &(fragment, generation, origin) in &self.sources[..usize::from(self.count)] {
            if tree.get(fragment)?.generation != generation {
                return None;
            }
            let now = tree.origin(fragment);
            let delta = Point::new(now.x - origin.x, now.y - origin.y);
            match moved {
                None => moved = Some(delta),
                Some(by) if by == delta => {}
                Some(_) => return None,
            }
        }
        let by = moved.unwrap_or(Point::ZERO);
        if by == Point::ZERO {
            return Some(self.local);
        }
        let (cols, rows) = whole_cells(by, cell)?;
        Some(self.local.shifted(cols, rows))
    }
}

/// Keep applied metadata ops.
fn capture(captured: &mut Captured<'_>, ops: &[Op], clip: Option<u32>, (dc, dr): (i32, i32)) {
    captured.ops.extend(
        ops.iter()
            .filter(|op| op.phase() == Phase::Metadata)
            .map(|op| MetaOp {
                op: op.clone(),
                clip,
                dc,
                dr,
            }),
    );
}

/// `by` in whole cells, when it is whole cells.
#[allow(clippy::float_cmp)]
// Exact: positions snap the same after a shift only when it is whole cells exactly.
fn whole_cells(by: Point, cell: CellSize) -> Option<(i32, i32)> {
    #[allow(clippy::cast_possible_truncation)]
    // Bounded by document size / cell size.
    let whole = |value: f32, size: f32| {
        let cells = (value / size).round();
        (cells * size == value).then_some(cells as i32)
    };
    Some((whole(by.x, cell.width)?, whole(by.y, cell.height)?))
}

/// Record `item`'s ops at the end of `ops`: where they start, how many there are and how
/// many of them (first) are metadata.
fn record_ops(projector: &Projector<'_>, item: &DisplayItem, ops: &mut Vec<Op>) -> (u32, u32, u32) {
    let start = ops.len();
    projector.record(item, ops);
    let meta = partition_phases(&mut ops[start..]);
    let index = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
    (index(start), index(ops.len() - start), index(meta))
}

impl Entry {
    /// Record an item's projection at `anchors` in paint `generation` (its ops at the end
    /// of `arena`'s) and apply its `phase` (paint moves its runs into the snapshot, leaving
    /// the entry hollow).
    fn record(
        projector: &mut Projector<'_>,
        arena: &mut Arena,
        item: &DisplayItem,
        (anchors, local): (Anchors, Option<Recorded>),
        (generation, phase, movable): (u32, Phase, bool),
    ) -> Self {
        let (start, len, meta) = record_ops(projector, item, &mut arena.ops);
        let mut entry = Self {
            anchors,
            start,
            len,
            meta,
            used: generation,
            recorded: generation,
            reused: !movable,
            hollow: false,
            local,
        };
        if phase == Phase::Paint && movable {
            projector.apply_moving(arena.paint_ops_mut(&entry), item.clip(), (0, 0));
            entry.hollow = true;
        } else {
            projector.apply_phase(arena.phase_ops(&entry, phase), item.clip(), (0, 0), phase);
        }
        entry
    }

    /// Apply the ops of `phase` again, at `anchors` (which they shift to), in paint
    /// `generation`; returns the shift they were applied with. A hollow entry records the
    /// item again; one not reused since its paint moves its runs out.
    fn replay(
        &mut self,
        projector: &mut Projector<'_>,
        arena: &mut Arena,
        item: &DisplayItem,
        anchors: Anchors,
        (generation, phase): (u32, Phase),
    ) -> (i32, i32) {
        let mut by = self.anchors.delta(&anchors).unwrap_or_default();
        if self.recorded != generation {
            self.reused = true;
        }
        if self.hollow && phase == Phase::Paint {
            // Used again: record it whole, and keep it whole from now on.
            let (start, len, meta) = record_ops(projector, item, &mut arena.ops);
            let old = (self.start, self.len);
            (self.start, self.len, self.meta) = (start, len, meta);
            arena.settle(self, Some(old));
            self.anchors = anchors;
            self.hollow = false;
            by = (0, 0);
        }
        self.used = generation;
        if phase == Phase::Paint && !self.reused {
            projector.apply_moving(arena.paint_ops_mut(self), item.clip(), by);
            self.hollow = true;
        } else {
            projector.apply_phase(arena.phase_ops(self, phase), item.clip(), by, phase);
        }
        by
    }

    const fn range(&self) -> Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

/// The painter's cached projections: every fragment's entries (a range of `entries` each)
/// and every entry's ops (a range of `ops`), so caching a fragment's projection allocates
/// nothing of its own. Ranges replaced by longer ones are left dead (their ops emptied)
/// until [`CellPainter::compact`] packs the live ones.
#[derive(Debug, Clone, Default)]
struct Arena {
    entries: Vec<Option<Entry>>,
    ops: Vec<Op>,
    /// Entries and ops in no live range.
    dead_entries: usize,
    dead_ops: usize,
}

/// What a dead op slot holds: nothing to drop.
const DEAD: Op = Op::NodeRect(CellRect {
    col: 0,
    row: 0,
    width: 0,
    height: 0,
});

impl Arena {
    /// The ops of one phase of an entry.
    fn phase_ops(&self, entry: &Entry, phase: Phase) -> &[Op] {
        let ops = &self.ops[entry.range()];
        match phase {
            Phase::Metadata => &ops[..entry.meta as usize],
            Phase::Paint => &ops[entry.meta as usize..],
        }
    }

    /// An entry's paint ops.
    fn paint_ops_mut(&mut self, entry: &Entry) -> &mut [Op] {
        let range = entry.range();
        &mut self.ops[range.start + entry.meta as usize..range.end]
    }

    /// Ops recorded last (at the end) for `entry`, which replace the ops at `old` (start,
    /// length), if any: moved into `old`'s place when they fit, else left at the end with
    /// `old` dead.
    fn settle(&mut self, entry: &mut Entry, old: Option<(u32, u32)>) {
        let Some((start, len)) = old else {
            return;
        };
        let (at, old_len) = (start as usize, len as usize);
        if entry.len <= len {
            let fresh = entry.range();
            for (offset, index) in fresh.clone().enumerate() {
                self.ops.swap(at + offset, index);
            }
            self.ops.truncate(fresh.start);
            for op in &mut self.ops[at + entry.len as usize..at + old_len] {
                *op = DEAD;
            }
            self.dead_ops += old_len - entry.len as usize;
            entry.start = start;
        } else {
            self.release(start, len);
        }
    }

    /// Empty a fragment's entries and give it room for `len` of them; returns how many
    /// entries it dropped.
    fn refit(&mut self, cache: &mut NodeCache, len: usize) -> usize {
        let mut dropped = 0;
        for at in cache.range() {
            if let Some(entry) = self.entries[at].take() {
                self.release(entry.start, entry.len);
                dropped += 1;
            }
        }
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        if len <= cache.len {
            self.dead_entries += (cache.len - len) as usize;
        } else {
            self.dead_entries += cache.len as usize;
            cache.start = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
            self.entries.resize(self.entries.len() + len as usize, None);
        }
        cache.len = len;
        dropped
    }

    /// Mark the ops at (start, length) dead.
    fn release(&mut self, start: u32, len: u32) {
        let range = start as usize..(start + len) as usize;
        for op in &mut self.ops[range] {
            *op = DEAD;
        }
        self.dead_ops += len as usize;
    }
}

/// Order `ops` metadata first (stable within each phase); returns how many are metadata.
fn partition_phases(ops: &mut [Op]) -> usize {
    // Stable, in place: an item has a handful of ops.
    ops.sort_by_key(|op| op.phase() != Phase::Metadata);
    ops.iter()
        .take_while(|op| op.phase() == Phase::Metadata)
        .count()
}

/// The cached items of one fragment, for one generation of its display items: `len`
/// entries from `start` in [`Arena::entries`].
#[derive(Debug, Clone, Copy, Default)]
struct NodeCache {
    generation: u32,
    start: u32,
    len: u32,
}

impl NodeCache {
    const fn range(self) -> Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

/// A cell projection that keeps what it projected.
///
/// Each item's projection (its cells, text runs, rules, link and focus geometry) is
/// recorded once and replayed, shifted by whole cells, wherever the item moves (a scroll,
/// or a relayout that moved it) as long as every position it was projected from snaps
/// the same relative to the others. Only items newly exposed, rebuilt, moved by a
/// fraction of a cell, or touching the canvas's top or left edge (where projection
/// clamps) are projected again, so a scroll step or a small change costs what it shows.
///
/// A painter belongs to one display list and cell size: [`Self::paint`] starts over when
/// the cell size changes; a fragment whose items were rebuilt is projected again.
#[derive(Debug, Clone, Default)]
pub struct CellPainter {
    nodes: Vec<NodeCache>,
    arena: Arena,
    cell: Option<CellSize>,
    generation: u32,
    live: usize,
    meta: MetaCache,
    /// The document rows (CSS px, top and bottom) of root content to paint, when the host
    /// shows only those ([`Self::set_window`]).
    window: Option<(f32, f32)>,
    /// The latest paint's snapshot list lengths (boxes, rules, runs, islands, links,
    /// focusables, anchors): the next paint reserves as much.
    sizes: [usize; 7],
    /// Whether the paint under way is the painter's first.
    first: bool,
}

/// The document's metadata ops by subtree, as the latest paints applied them.
///
/// The metadata pass walks the fragments with metadata below them from the root. A
/// fragment whose subtree's items did not change since its ops were recorded, whose ops
/// all come from its own layer and read positions only inside the subtree, and which moved
/// by whole cells, applies its recorded ops shifted instead of visiting its descendants: a
/// change inside a wide container visits the fragments on the path to it and their
/// children, not every link and anchor of the document. Each subtree's ops are kept as
/// shared pieces (its own items' ops and its children's pieces), so recording a fragment
/// on the path copies piece handles, not ops.
#[derive(Debug, Clone, Default)]
struct MetaCache {
    spans: BTreeMap<usize, Span>,
    /// Scratch for a fragment's own ops while a pass records them.
    own: Vec<MetaOp>,
    /// Scratch for the pieces of the fragments on the pass's path (each fragment's on top
    /// of its ancestors').
    pieces: Vec<Piece>,
}

impl MetaCache {
    /// The pieces pushed since `base` (of `count` ops), as one span's: copied into one
    /// piece when a small subtree has many.
    fn take_pieces(&mut self, base: usize, count: usize) -> Arc<[Piece]> {
        if self.pieces.len() - base > PIECES && count <= COMPACT_OPS {
            let one = compact(&self.pieces[base..]);
            self.pieces.truncate(base);
            Arc::new([one])
        } else {
            self.pieces.drain(base..).collect()
        }
    }
}

/// One metadata op as applied: with its item's clip and the shift it was applied with.
#[derive(Debug, Clone)]
struct MetaOp {
    op: Op,
    clip: Option<u32>,
    dc: i32,
    dr: i32,
}

/// Consecutive metadata ops of a subtree, applied shifted by `(dc, dr)` more.
#[derive(Debug, Clone)]
struct Piece {
    ops: Arc<[MetaOp]>,
    dc: i32,
    dr: i32,
}

/// A fragment's subtree's metadata ops and what they were recorded at.
#[derive(Debug, Clone)]
struct Span {
    pieces: Arc<[Piece]>,
    /// Whether no descendant was left out (outside what the clips showed).
    complete: bool,
    /// The number of ops.
    count: usize,
    /// [`crate::list::NodeItems::subtree`] when recorded.
    subtree: u32,
    layer: u32,
    /// The fragment's origin and its layer's placement when the ops were recorded.
    origin: Point,
    residual: Point,
    col: i32,
    row: i32,
    /// The smallest column and row the ops' items read (`i32::MAX`: none).
    min: (i32, i32),
    /// Whether every op comes from an item of `layer` whose positions all come from the
    /// item's layer.
    uniform: bool,
}

impl Span {
    /// The whole-cell shift that moves the recorded ops to where they apply now (the
    /// fragment of layer `layer` at `origin`, its layer at `placement`), when they all can
    /// be shifted and stay clear of the canvas's top and left edges.
    fn shift(
        &self,
        layer: u32,
        origin: Point,
        placement: Placement,
        cell: CellSize,
    ) -> Option<(i32, i32)> {
        if !self.uniform || self.layer != layer || self.residual != placement.residual {
            return None;
        }
        let (dc, dr) = whole_cells(origin - self.origin, cell)?;
        let (dc, dr) = (dc + placement.col - self.col, dr + placement.row - self.row);
        let clear = |min: i32, by: i32| min == i32::MAX || min.saturating_add(by) >= 1;
        (clear(self.min.0, dc) && clear(self.min.1, dr)).then_some((dc, dr))
    }
}

/// Whether the positions every item below a fragment reads come from fragments below it
/// (a box or group holds its text's containing blocks and lines, its legends).
fn contains_dependencies(flat: Option<&bmux_layout::tree::FlatFragment>) -> bool {
    flat.is_some_and(|flat| {
        matches!(
            flat.fragment.kind,
            bmux_layout::fragment::FragmentKind::Box | bmux_layout::fragment::FragmentKind::Group
        )
    })
}

/// One piece holding `pieces`' ops, shifts applied.
fn compact(pieces: &[Piece]) -> Piece {
    let ops: Vec<MetaOp> = pieces
        .iter()
        .flat_map(|piece| {
            piece.ops.iter().map(|recorded| MetaOp {
                dc: recorded.dc + piece.dc,
                dr: recorded.dr + piece.dr,
                ..recorded.clone()
            })
        })
        .collect();
    Piece {
        ops: ops.into(),
        dc: 0,
        dr: 0,
    }
}

/// Pieces above which a small subtree's ops are copied into one piece.
const PIECES: usize = 16;

/// Ops up to which a subtree's pieces are copied into one.
const COMPACT_OPS: usize = 2048;

/// What a metadata pass over one fragment's own items collected.
struct Captured<'a> {
    ops: &'a mut Vec<MetaOp>,
    /// Whether every item could be shifted with its layer.
    uniform: bool,
    min: (i32, i32),
}

impl Captured<'_> {
    /// Note an item's anchors, when it shifts with its fragment's subtree (else it keeps
    /// the subtree's ops from shifting).
    fn note(&mut self, anchors: Option<Anchors>) {
        match anchors {
            Some(anchors) => {
                let cols = &anchors.cols[..usize::from(anchors.ncols)];
                let rows = &anchors.rows[..usize::from(anchors.nrows)];
                let low = |values: &[i32]| values.iter().copied().min().unwrap_or(i32::MAX);
                self.min = (self.min.0.min(low(cols)), self.min.1.min(low(rows)));
            }
            None => self.uniform = false,
        }
    }
}

/// Marked nodes: by slot, with a set for nodes without one.
#[derive(Debug, Clone, Default)]
struct Marks {
    slots: Vec<bool>,
    others: BTreeSet<NodeId>,
}

impl Marks {
    fn new(slots: usize) -> Self {
        Self {
            slots: vec![false; slots],
            others: BTreeSet::new(),
        }
    }

    /// Mark a node; whether it was not marked yet.
    fn insert(&mut self, slot: u32, node: NodeId) -> bool {
        match self.slots.get_mut(slot as usize) {
            Some(marked) => !std::mem::replace(marked, true),
            None => self.others.insert(node),
        }
    }
}

/// Cached items kept regardless of use.
const KEEP: usize = 8192;

impl CellPainter {
    /// An empty painter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget everything projected.
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.arena = Arena::default();
        self.live = 0;
    }

    /// How many items have a cached projection.
    #[must_use]
    pub const fn cached(&self) -> usize {
        self.live
    }

    /// Paint only the root content on document rows `top..bottom` (CSS px; the host shows
    /// those, with a margin), or all of it (`None`, the default). Scroll containers paint
    /// what their scrollports show either way.
    pub const fn set_window(&mut self, window: Option<(f32, f32)>) {
        self.window = window;
    }

    /// The fragments the next paint of `tree` visits (what the layers' clips and the window
    /// show, with a margin): the stale ones among them need [`crate::realize`] first.
    #[must_use]
    pub fn painted_fragments(
        &self,
        list: &DisplayList,
        tree: &FragmentTree,
        cell: CellSize,
    ) -> Vec<usize> {
        let mut projector = Projector::new(list, tree, cell);
        projector.window = self.window;
        projector.selection()
    }

    /// Project `list` (built from `tree`) as [`project`] does.
    pub fn paint(&mut self, list: &DisplayList, tree: &FragmentTree, cell: CellSize) -> Projected {
        self.paint_marking(list, tree, cell, &[])
    }

    /// [`Self::paint`], noting where the items of the `marked` fragments end in each of the
    /// snapshot's lists ([`Projected::marks`]).
    pub fn paint_marking(
        &mut self,
        list: &DisplayList,
        tree: &FragmentTree,
        cell: CellSize,
        marked: &[usize],
    ) -> Projected {
        if self.cell != Some(cell) {
            self.clear();
            self.cell = Some(cell);
        }
        if self.nodes.len() < list.nodes.len() {
            self.nodes.resize_with(list.nodes.len(), NodeCache::default);
        }
        self.first = self.generation == 0;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let mut projector = Projector::new(list, tree, cell);
        projector.window = self.window;
        let [boxes, rules, runs, islands, links, focusables, anchors] = self.sizes;
        let snapshot = &mut projector.snapshot;
        snapshot.boxes.reserve(boxes);
        snapshot.rules.reserve(rules);
        snapshot.runs.reserve(runs);
        snapshot.islands.reserve(islands);
        snapshot.links.reserve(links);
        snapshot.focusables.reserve(focusables);
        snapshot.anchors.reserve(anchors);
        let mut visited = 0usize;
        // The document's metadata, in tree order, then what the layers show, in paint order.
        let stage = bmux_layout::probe::stage(bmux_layout::probe::Stage::Metadata);
        if list.nodes.first().is_some_and(|node| node.meta_below) && tree.get(0).is_some() {
            let mut filter = projector.select();
            let (span, _) =
                self.meta_node(&mut projector, (list, tree, &mut filter), 0, &mut visited);
            self.meta.spans.insert(0, span);
        } else {
            self.meta.spans.clear();
        }
        drop(stage);
        let _stage = bmux_layout::probe::stage(bmux_layout::probe::Stage::Projection);
        let selection = projector.selection();
        let mut marks = Vec::new();
        for &index in &selection {
            visited += self.project_node(&mut projector, list, tree, index, Phase::Paint, None);
            if marked.contains(&index) {
                let snapshot = &projector.snapshot;
                marks.push((
                    index,
                    [
                        snapshot.boxes.len(),
                        snapshot.rules.len(),
                        snapshot.runs.len(),
                        snapshot.islands.len(),
                    ],
                ));
            }
        }
        projector.finish();
        let snapshot = &projector.snapshot;
        self.sizes = [
            snapshot.boxes.len(),
            snapshot.rules.len(),
            snapshot.runs.len(),
            snapshot.islands.len(),
            snapshot.links.len(),
            snapshot.focusables.len(),
            snapshot.anchors.len(),
        ];
        if self.live > KEEP.max(4 * visited) {
            self.evict(generation);
        }
        self.compact();
        Projected {
            snapshot: projector.snapshot,
            marks,
        }
    }

    /// Apply the metadata of fragment `index`'s subtree: its recorded ops shifted when they
    /// still apply (see [`MetaCache`]), else its own items' and then each child's.
    /// Returns its span and the shift its recorded ops were applied with.
    fn meta_node(
        &mut self,
        projector: &mut Projector<'_>,
        (list, tree, filter): (&DisplayList, &FragmentTree, &mut Select<'_>),
        index: usize,
        visited: &mut usize,
    ) -> (Span, (i32, i32)) {
        let node = &list.nodes[index];
        let flat = tree.get(index);
        let layer = flat.map_or(0, |flat| flat.layer);
        let placement = projector.placement(layer);
        let origin = tree.origin(index);
        if let Some(span) = self.meta.spans.get(&index)
            && contains_dependencies(flat)
            && span.complete
            && span.subtree == node.subtree
            && filter.contains(index)
            && let Some((dc, dr)) = span.shift(layer, origin, placement, projector.cell)
        {
            let span = span.clone();
            for piece in span.pieces.iter() {
                for recorded in piece.ops.iter() {
                    projector.apply_shifted(
                        &recorded.op,
                        recorded.clip,
                        (recorded.dc + piece.dc + dc, recorded.dr + piece.dr + dr),
                    );
                }
            }
            *visited += span.count;
            return (span, (dc, dr));
        }
        let mut own = std::mem::take(&mut self.meta.own);
        own.clear();
        let mut captured = Captured {
            ops: &mut own,
            uniform: true,
            min: (i32::MAX, i32::MAX),
        };
        *visited += self.project_node(
            projector,
            list,
            tree,
            index,
            Phase::Metadata,
            Some(&mut captured),
        );
        let (mut uniform, mut min) = (captured.uniform, captured.min);
        let mut complete = true;
        let mut count = own.len();
        let base = self.meta.pieces.len();
        if !own.is_empty() {
            #[allow(clippy::iter_with_drain)]
            // Drained, not consumed: the scratch keeps its buffer for the next fragment.
            let ops: Arc<[MetaOp]> = own.drain(..).collect();
            self.meta.pieces.push(Piece { ops, dc: 0, dr: 0 });
        }
        self.meta.own = own;
        let children = flat.map_or(&[][..], |flat| flat.children.as_slice());
        for &child in node.meta_children(children) {
            // What the clips leave out (with their descendants) adds no metadata.
            if !bmux_layout::tree::PaintFilter::keep(filter, child) {
                complete = false;
                continue;
            }
            let (span, (dc, dr)) = self.meta_node(projector, (list, tree, filter), child, visited);
            complete &= span.complete;
            uniform &= span.uniform && span.layer == layer;
            let bump = |value: i32, by: i32| {
                if value == i32::MAX {
                    value
                } else {
                    value.saturating_add(by)
                }
            };
            min = (
                min.0.min(bump(span.min.0, dc)),
                min.1.min(bump(span.min.1, dr)),
            );
            count += span.count;
            self.meta
                .pieces
                .extend(span.pieces.iter().map(|piece| Piece {
                    ops: Arc::clone(&piece.ops),
                    dc: piece.dc + dc,
                    dr: piece.dr + dr,
                }));
            self.meta.spans.insert(child, span);
        }
        let pieces = self.meta.take_pieces(base, count);
        let span = Span {
            pieces,
            complete,
            count,
            subtree: node.subtree,
            layer,
            origin,
            residual: placement.residual,
            col: placement.col,
            row: placement.row,
            min,
            uniform,
        };
        (span, (0, 0))
    }

    /// Project one fragment's items for one phase, from the cache where it applies, and
    /// with `captured` the metadata ops as applied. Returns how many items it projected.
    fn project_node(
        &mut self,
        projector: &mut Projector<'_>,
        list: &DisplayList,
        tree: &FragmentTree,
        index: usize,
        phase: Phase,
        mut captured: Option<&mut Captured<'_>>,
    ) -> usize {
        let fragment_layer = tree.get(index).map(|flat| flat.layer);
        let generation = self.generation;
        let Some(node) = list.nodes.get(index) else {
            return 0;
        };
        let cache = &mut self.nodes[index];
        let arena = &mut self.arena;
        // Items that replace ones painted before (a relayout rebuilt them), and every item
        // of a painter's first paint (a new layout's), move their runs into the snapshot on
        // their first paint.
        let movable = (cache.generation != node.generation && cache.len != 0) || self.first;
        if cache.generation != node.generation || cache.len as usize != node.at.len() {
            self.live -= arena.refit(cache, node.at.len());
            cache.generation = node.generation;
        }
        let first = cache.start as usize;
        let mut visited = 0;
        for (at, item) in list.items_of(index).iter().enumerate() {
            if phase == Phase::Metadata && !crate::build::adds_metadata(item) {
                continue;
            }
            visited += 1;
            let mut slot = arena.entries[first + at].take();
            let placement = projector.placement(item.layer());
            let known = slot
                .as_ref()
                .and_then(|entry| entry.local)
                .and_then(|recorded| recorded.now(tree, placement.residual, projector.cell));
            let (anchors, local) = known.map_or_else(
                || {
                    let anchors = projector.anchors(item);
                    let local = anchors.filter(|_| projector.single_layer(item)).map(|a| {
                        let (sources, count) = projector.sources(item);
                        Recorded {
                            residual: placement.residual,
                            sources,
                            count,
                            local: a.shifted(-placement.col, -placement.row),
                        }
                    });
                    (anchors, local)
                },
                // The record stays: positions are found from it while they still apply.
                |local| {
                    (
                        Some(local.shifted(placement.col, placement.row)).filter(Anchors::clear),
                        slot.as_ref().and_then(|entry| entry.local),
                    )
                },
            );
            if let Some(captured) = captured.as_deref_mut() {
                // An item shifts with its fragment's subtree when its positions all come
                // from its layer, the fragment's.
                captured.note(
                    anchors.filter(|_| local.is_some() && Some(item.layer()) == fragment_layer),
                );
            }
            match (slot.as_mut(), anchors) {
                (Some(entry), Some(anchors)) if entry.anchors.delta(&anchors).is_some() => {
                    entry.local = local;
                    let by = entry.replay(projector, arena, item, anchors, (generation, phase));
                    if let Some(captured) = captured.as_deref_mut() {
                        capture(captured, arena.phase_ops(entry, phase), item.clip(), by);
                    }
                }
                (_, anchors) => {
                    let mut entry = Entry::record(
                        projector,
                        arena,
                        item,
                        (anchors.unwrap_or_default(), local),
                        (generation, phase, movable),
                    );
                    if let Some(captured) = captured.as_deref_mut() {
                        capture(
                            captured,
                            arena.phase_ops(&entry, phase),
                            item.clip(),
                            (0, 0),
                        );
                    }
                    let old = slot.take().map(|old| (old.start, old.len));
                    if anchors.is_some() {
                        if old.is_none() {
                            self.live += 1;
                        }
                        arena.settle(&mut entry, old);
                        slot = Some(entry);
                    } else {
                        // Not kept: its ops were the last recorded.
                        arena.ops.truncate(entry.start as usize);
                        if let Some((start, len)) = old {
                            arena.release(start, len);
                            self.live -= 1;
                        }
                    }
                }
            }
            arena.entries[first + at] = slot;
        }
        visited
    }

    /// Drop the projections the latest paints did not use.
    fn evict(&mut self, generation: u32) {
        let arena = &mut self.arena;
        for at in 0..arena.entries.len() {
            if let Some(entry) =
                arena.entries[at].take_if(|entry| generation.wrapping_sub(entry.used) > 4)
            {
                arena.release(entry.start, entry.len);
                self.live -= 1;
            }
        }
    }

    /// Pack the live entries and ops when dead ranges hold most of the arena.
    fn compact(&mut self) {
        let arena = &mut self.arena;
        let wasteful = |dead: usize, len: usize| 2 * dead > len;
        if !wasteful(arena.dead_ops, arena.ops.len())
            && !wasteful(arena.dead_entries, arena.entries.len())
        {
            return;
        }
        let mut entries = Vec::with_capacity(arena.entries.len() - arena.dead_entries);
        let mut ops = Vec::with_capacity(arena.ops.len() - arena.dead_ops);
        let index = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        for node in &mut self.nodes {
            let range = node.range();
            node.start = index(entries.len());
            for at in range {
                let mut slot = arena.entries[at].take();
                if let Some(entry) = slot.as_mut() {
                    let from = entry.range();
                    entry.start = index(ops.len());
                    ops.extend(from.map(|op| std::mem::replace(&mut arena.ops[op], DEAD)));
                }
                entries.push(slot);
            }
        }
        *arena = Arena {
            entries,
            ops,
            dead_entries: 0,
            dead_ops: 0,
        };
    }
}

/// The snapped positions an item's projection reads, split into columns and rows: a
/// recorded projection applies elsewhere, shifted by whole cells, when every column moved
/// by the same amount and every row did (and both lie clear of the canvas's top and left
/// edges, where projection clamps).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Anchors {
    cols: [i32; 6],
    rows: [i32; 6],
    ncols: u8,
    nrows: u8,
}

impl Anchors {
    fn col(&mut self, value: i32) {
        self.cols[usize::from(self.ncols)] = value;
        self.ncols += 1;
    }

    fn row(&mut self, value: i32) {
        self.rows[usize::from(self.nrows)] = value;
        self.nrows += 1;
    }

    fn rect(&mut self, rect: Snapped) {
        self.col(rect.col);
        self.col(rect.col_end());
        self.row(rect.row);
        self.row(rect.row_end());
    }

    /// The positions moved by `cols` columns and `rows` rows.
    fn shifted(mut self, cols: i32, rows: i32) -> Self {
        for col in &mut self.cols[..usize::from(self.ncols)] {
            *col = col.saturating_add(cols);
        }
        for row in &mut self.rows[..usize::from(self.nrows)] {
            *row = row.saturating_add(rows);
        }
        self
    }

    /// Whether every position lies clear of the canvas's top and left edges.
    fn clear(&self) -> bool {
        self.cols[..usize::from(self.ncols)].iter().all(|&c| c >= 1)
            && self.rows[..usize::from(self.nrows)].iter().all(|&r| r >= 1)
    }

    /// The shift from `self` to `other`, when one whole-cell shift maps every position.
    fn delta(&self, other: &Self) -> Option<(i32, i32)> {
        if self.ncols != other.ncols || self.nrows != other.nrows {
            return None;
        }
        let cols = &self.cols[..usize::from(self.ncols)];
        let rows = &self.rows[..usize::from(self.nrows)];
        let dc = other
            .cols
            .first()
            .zip(cols.first())
            .map_or(0, |(a, b)| a - b);
        let dr = other
            .rows
            .first()
            .zip(rows.first())
            .map_or(0, |(a, b)| a - b);
        let same_cols = cols.iter().zip(&other.cols).all(|(a, b)| b - a == dc);
        let same_rows = rows.iter().zip(&other.rows).all(|(a, b)| b - a == dr);
        (same_cols && same_rows).then_some((dc, dr))
    }
}

/// The filter of a paint walk: the subtrees the layers' clips may show.
struct Select<'a> {
    tree: &'a FragmentTree,
    /// The document rows each layer's clip shows (with a margin).
    shown: Vec<Option<(f32, f32)>>,
    unprunable: bool,
}

impl Select<'_> {
    /// Whether everything below `index` (in its layer) lies in the rows its layer's clip
    /// shows, so nothing below it is left out.
    fn contains(&self, index: usize) -> bool {
        let tree = self.tree;
        tree.get(index).is_none_or(|flat| {
            self.shown
                .get(flat.layer as usize)
                .copied()
                .flatten()
                .is_none_or(|(top, bottom)| {
                    let bounds = tree
                        .bounds(index)
                        .translate(tree.layer_offset(flat.layer).total());
                    bounds.y >= top && bounds.bottom() <= bottom
                })
        })
    }
}

impl bmux_layout::tree::PaintFilter for Select<'_> {
    fn keep(&mut self, index: usize) -> bool {
        let tree = self.tree;
        (self.unprunable && tree.holds_fixed(index))
            || tree.get(index).is_none_or(|flat| {
                self.shown
                    .get(flat.layer as usize)
                    .copied()
                    .flatten()
                    .is_none_or(|(top, bottom)| {
                        let bounds = tree
                            .bounds(index)
                            .translate(tree.layer_offset(flat.layer).total());
                        bounds.y <= bottom && bounds.bottom() >= top
                    })
            })
    }

    fn region(&mut self, index: usize) -> Option<(f32, f32)> {
        if self.unprunable {
            return None;
        }
        let layer = self.tree.child_layer(index);
        let (top, bottom) = self.shown.get(layer as usize).copied().flatten()?;
        let y = self.tree.layer_offset(layer).total().y;
        Some((top - y, bottom - y))
    }
}

/// Which of an item's ops a pass applies: the document's metadata (focus targets,
/// anchors, link geometry) or what is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Metadata,
    Paint,
}

impl Op {
    const fn phase(&self) -> Phase {
        match self {
            Self::Anchor { .. } | Self::Focus(..) | Self::LinkRect { .. } => Phase::Metadata,
            _ => Phase::Paint,
        }
    }
}

/// One step of an item's projection, in document cells. Clips are applied when the op is
/// (so a cached op stays valid while its clip moves); text runs, islands and rules carry
/// no clip and list (not snapshot) links until then.
#[derive(Debug, Clone)]
enum Op {
    /// A node rectangle (hit tests, node rectangles).
    NodeRect(CellRect),
    /// A fragment target (the first one per node counts).
    Anchor {
        node: NodeId,
        slot: u32,
        name: std::sync::Arc<str>,
        rect: CellRect,
    },
    /// An element's focus target, with its node's slot.
    Focus(Focusable, u32),
    /// A table whose frame joins its cell grid.
    Table {
        node: NodeId,
        fragment: usize,
        rect: CellRect,
        borders: Borders,
    },
    /// A table one of whose cells drew grid lines.
    Gridded(NodeId),
    /// A painted box.
    Box {
        node: NodeId,
        rect: CellRect,
        style: ComputedStyle,
    },
    /// A rule.
    Rule(Rule),
    /// Painted link geometry, and for text a focus target for the link.
    LinkRect {
        link: u32,
        /// The link node's slot.
        slot: u32,
        rect: CellRect,
        focus: bool,
    },
    /// A text run, and the block that ellipsizes it with that block's padding box.
    Run {
        run: TextRun,
        link: Option<u32>,
        ellipsis: Option<(NodeId, CellRect)>,
    },
    /// A raster island.
    Island {
        island: RasterIsland,
        link: Option<u32>,
    },
}

fn shift(value: u32, by: i32) -> u32 {
    u32::try_from((i64::from(value) + i64::from(by)).max(0)).unwrap_or(u32::MAX)
}

fn shift_rect(rect: CellRect, dc: i32, dr: i32) -> CellRect {
    CellRect::new(
        shift(rect.col, dc),
        shift(rect.row, dr),
        rect.width,
        rect.height,
    )
}

fn shift_point(point: CellPoint, dc: i32, dr: i32) -> CellPoint {
    CellPoint::new(shift(point.col, dc), shift(point.row, dr))
}

/// A cell's border edges as rules (clipless), and whether it has any: the cell grid joins
/// where rules touch, and cells drop the border they share with a previous neighbour.
fn rules_of(rect: CellRect, borders: &Borders, widths: [f32; 4], out: &mut Vec<Rule>) -> bool {
    if rect.is_empty() {
        return false;
    }
    let [top, right, bottom, left] = widths;
    let mut drew = false;
    for (axis, col, row, length, edge, width) in [
        (
            RuleAxis::Horizontal,
            rect.col,
            rect.row,
            rect.width,
            borders.top,
            top,
        ),
        (
            RuleAxis::Horizontal,
            rect.col,
            rect.bottom() - 1,
            rect.width,
            borders.bottom,
            bottom,
        ),
        (
            RuleAxis::Vertical,
            rect.col,
            rect.row,
            rect.height,
            borders.left,
            left,
        ),
        (
            RuleAxis::Vertical,
            rect.right() - 1,
            rect.row,
            rect.height,
            borders.right,
            right,
        ),
    ] {
        if edge.is_visible() && width > 0.0 {
            drew = true;
            out.push(Rule {
                axis,
                start: CellPoint::new(col, row),
                length,
                edge,
                clip: None,
            });
        }
    }
    drew
}

struct Projector<'a> {
    list: &'a DisplayList,
    tree: &'a FragmentTree,
    placements: Vec<Placement>,
    /// Snapped clips by clip node.
    clips: Vec<Option<CellRect>>,
    /// Snapshot link indices of the list's links, created as painted geometry uses them.
    link_map: Vec<Option<u32>>,
    cell: CellSize,
    snapshot: LayoutSnapshot,
    /// Whether painted items their clips hide entirely are left out.
    cull: bool,
    /// The root content rows to paint (CSS px), when not all of them.
    window: Option<(f32, f32)>,
    /// Nodes with an anchor, by slot (see [`DisplayList::slots`]).
    anchored: Marks,
    /// Nodes with a focus target, by slot.
    focus_nodes: Marks,
    /// Tables whose cells drew grid lines.
    gridded: BTreeSet<NodeId>,
    /// Tables in paint order with their fragment, border rect, clip and borders.
    tables: Vec<(NodeId, usize, CellRect, Option<CellRect>, Borders)>,
    /// Clipping blocks that end clipped lines in an ellipsis: their clip and runs.
    ellipsized: BTreeMap<NodeId, (CellRect, Vec<usize>)>,
    /// The latest [`Self::context_cells`] answer, by fragment.
    last_context: std::cell::Cell<Option<(usize, (Snapped, Snapped))>>,
}

impl<'a> Projector<'a> {
    fn new(list: &'a DisplayList, tree: &'a FragmentTree, cell: CellSize) -> Self {
        Self {
            list,
            tree,
            placements: placements(tree, cell),
            clips: (0..tree.clips().len())
                .map(|clip| {
                    tree.clip_node_rect(u32::try_from(clip).unwrap_or(u32::MAX))
                        .map(|rect| to_cells(snap_rect(rect, cell)))
                })
                .collect(),
            link_map: vec![None; list.links.len()],
            cell,
            snapshot: LayoutSnapshot::default(),
            cull: true,
            window: None,
            anchored: Marks::new(list.slots.len()),
            focus_nodes: Marks::new(list.slots.len()),
            gridded: BTreeSet::new(),
            tables: Vec::new(),
            ellipsized: BTreeMap::new(),
            last_context: std::cell::Cell::new(None),
        }
    }

    /// The fragments whose items to project, in paint order: those in subtrees the layers'
    /// clips may show, and those with items that add metadata (only those items then:
    /// whether the fragment's subtree may show comes with it).
    fn selection(&self) -> Vec<usize> {
        let mut filter = self.select();
        let mut out = Vec::new();
        self.tree
            .visit_paint_filtered(&mut filter, &mut |index| out.push(index));
        out
    }

    /// The filter of what the layers' clips show (with a margin): what painting and the
    /// snapshot's metadata keep.
    fn select(&self) -> Select<'a> {
        let margin = 2.0 * self.cell.height;
        let tree = self.tree;
        let unprunable = tree.scroll_state().viewport != Point::ZERO;
        // The rows each layer's clip shows, in document px.
        let window = self.window;
        let shown: Vec<Option<(f32, f32)>> = tree
            .layers()
            .iter()
            .enumerate()
            .map(|(index, layer)| {
                layer
                    .clip
                    .and_then(|clip| tree.clip_node_rect(clip))
                    .map(|rect| (rect.y - margin, rect.bottom() + margin))
                    // The root layer: what the host shows of it, when it says.
                    .or_else(|| window.filter(|_| index == 0))
            })
            .collect();
        Select {
            tree,
            shown,
            unprunable,
        }
    }

    /// A fragment's items.
    fn items(&self, index: usize) -> &'a [DisplayItem] {
        let list: &'a DisplayList = self.list;
        list.items_of(index)
    }

    /// Whether a painted item spanning `rows` is left out under `clip`.
    fn hides(&self, rows: Range<u32>, clip: Option<CellRect>) -> bool {
        self.cull && hidden(rows, clip)
    }

    /// The snapped positions an item's projection reads here, when its projection may be
    /// cached (they lie clear of the canvas's top and left edges).
    fn anchors(&self, item: &DisplayItem) -> Option<Anchors> {
        let mut anchors = Anchors::default();
        match item {
            DisplayItem::Box(item) => {
                let px = self.abs(item.fragment, item.rect);
                anchors.rect(self.snapped(item.layer, px));
                let (col, row) = self.thin_cells(item.layer, px);
                anchors.col(col);
                anchors.row(row);
                if let Some(legend) = item.legend {
                    anchors.row(self.fragment_cells(legend)?.row);
                }
            }
            DisplayItem::Text(item) => {
                let px = self.abs(item.fragment, item.rect);
                if item.vertical.is_some() {
                    // Its rows run down the whole fragment.
                    anchors.rect(self.snapped(item.layer, px));
                }
                anchors.col(self.snapped(item.layer, px).col);
                anchors.row(self.text_row(item));
                let context = self.context_cells(item.context_fragment)?;
                anchors.col(context.0.col);
                anchors.col(context.0.col_end());
                if item.ellipsis {
                    anchors.rect(context.1);
                }
            }
            DisplayItem::Control(ControlItem {
                fragment,
                layer,
                rect,
                ..
            })
            | DisplayItem::Island(IslandItem {
                fragment,
                layer,
                rect,
                ..
            }) => {
                anchors.rect(self.snapped(*layer, self.abs(*fragment, *rect)));
            }
            DisplayItem::Outline(_) => {}
        }
        anchors.clear().then_some(anchors)
    }

    /// The fragments an item's anchors read positions from (with their generations and
    /// origins now), and how many there are.
    fn sources(&self, item: &DisplayItem) -> ([(usize, u32, Point); 3], u8) {
        let mut out = [(0, 0, Point::ZERO); 3];
        let mut count = 0u8;
        let mut add = |fragment: usize| {
            if usize::from(count) < out.len()
                && let Some(flat) = self.tree.get(fragment)
            {
                out[usize::from(count)] = (fragment, flat.generation, self.tree.origin(fragment));
                count += 1;
            }
        };
        match item {
            DisplayItem::Box(item) => {
                add(item.fragment);
                if let Some(legend) = item.legend {
                    add(legend);
                }
            }
            DisplayItem::Text(item) => {
                add(item.fragment);
                add(item.context_fragment);
                if let Some(parent) = self.tree.get(item.fragment).and_then(|flat| flat.parent) {
                    add(parent);
                }
            }
            DisplayItem::Control(ControlItem { fragment, .. })
            | DisplayItem::Island(IslandItem { fragment, .. }) => add(*fragment),
            DisplayItem::Outline(_) => {}
        }
        (out, count)
    }

    /// Whether every position an item's anchors read comes from fragments of its own layer
    /// (so the anchors move with that layer alone).
    fn single_layer(&self, item: &DisplayItem) -> bool {
        let layer_of = |fragment: usize| self.tree.get(fragment).map(|flat| flat.layer);
        match item {
            DisplayItem::Box(item) => item
                .legend
                .is_none_or(|legend| layer_of(legend) == Some(item.layer)),
            DisplayItem::Text(item) => {
                let parent = self.tree.get(item.fragment).and_then(|flat| flat.parent);
                layer_of(item.context_fragment) == Some(item.layer)
                    && parent.is_none_or(|parent| layer_of(parent) == Some(item.layer))
            }
            DisplayItem::Control(_) | DisplayItem::Island(_) | DisplayItem::Outline(_) => true,
        }
    }

    /// A rectangle relative to a fragment's border box, in its layer's coordinates.
    fn abs(&self, fragment: usize, rect: Rect) -> Rect {
        rect.translate(self.tree.origin(fragment))
    }

    /// A text context's content box and padding box, snapped to document cells.
    fn context_cells(&self, fragment: usize) -> Option<(Snapped, Snapped)> {
        // The lines of a block's text ask in turn: keep the last answer.
        if let Some((last, cells)) = self.last_context.get()
            && last == fragment
        {
            return Some(cells);
        }
        let flat = self.tree.get(fragment)?;
        let padding = self.tree.local(fragment).deflate(&flat.fragment.border);
        let content = padding.deflate(&flat.fragment.padding);
        let cells = (
            self.snapped(flat.layer, content),
            self.snapped(flat.layer, padding),
        );
        self.last_context.set(Some((fragment, cells)));
        Some(cells)
    }

    /// The column and row a thin box's line would take (see [`Self::thin_bar`]).
    fn thin_cells(&self, layer: u32, px: Rect) -> (i32, i32) {
        let placement = self.placement(layer);
        let px = px.translate(placement.residual);
        #[allow(clippy::cast_possible_truncation)]
        // Bounded by document size / cell size.
        let floor = |value: f32, shift: i32| (value.floor() as i32).saturating_add(shift);
        (
            floor((px.x + px.width / 2.0) / self.cell.width, placement.col),
            floor((px.y + px.height / 2.0) / self.cell.height, placement.row),
        )
    }

    /// Record an item's projection at the current placements.
    fn record(&self, item: &DisplayItem, ops: &mut Vec<Op>) {
        match item {
            DisplayItem::Box(item) => self.element(item, ops),
            DisplayItem::Text(item) => self.text(item, ops),
            DisplayItem::Control(item) => self.control(item, ops),
            DisplayItem::Island(item) => self.island(item, ops),
            // The host draws focus itself; authored outlines take no cells.
            DisplayItem::Outline(_) => {}
        }
    }

    /// Apply an item's projection with the item's clip.
    /// Apply one op moved by `(columns, rows)`, with its item's clip.
    fn apply_shifted(&mut self, op: &Op, clip: Option<u32>, (dc, dr): (i32, i32)) {
        let clip = self.clip(clip);
        self.apply(op, clip, dc, dr);
    }

    /// Apply paint ops moved by `(columns, rows)`, with the item's clip, moving their text
    /// runs into the snapshot (the ops keep hollow runs).
    fn apply_moving(&mut self, ops: &mut [Op], clip: Option<u32>, (dc, dr): (i32, i32)) {
        let clip = self.clip(clip);
        for op in ops {
            if let Op::Run {
                run,
                link,
                ellipsis,
            } = op
            {
                // Take the text and clusters; the op keeps an empty run of the same place.
                let moved = Op::Run {
                    run: TextRun {
                        text: std::mem::take(&mut run.text),
                        clusters: std::mem::take(&mut run.clusters),
                        ..run.clone()
                    },
                    link: *link,
                    ellipsis: *ellipsis,
                };
                self.apply_owned(moved, clip, dc, dr);
            } else {
                self.apply(op, clip, dc, dr);
            }
        }
    }

    /// [`Self::apply`] for an op the projection may keep (a text run moves in whole).
    fn apply_owned(&mut self, op: Op, clip: Option<CellRect>, dc: i32, dr: i32) {
        let Op::Run {
            mut run,
            link,
            ellipsis,
        } = op
        else {
            self.apply(&op, clip, dc, dr);
            return;
        };
        let origin = shift_point(run.origin, dc, dr);
        if self.hides(origin.row..origin.row + 1, clip) {
            return;
        }
        run.origin = origin;
        run.link = self.link(link);
        run.clip = clip;
        let index = self.snapshot.runs.len();
        self.snapshot.runs.push(run);
        if let Some((context, padding)) = ellipsis {
            let padding = shift_rect(padding, dc, dr);
            let clip = clip.map_or(padding, |clip| clip.intersection(&padding));
            self.ellipsized
                .entry(context)
                .or_insert_with(|| (clip, Vec::new()))
                .1
                .push(index);
        }
    }

    /// Apply the ops of one phase of an item's projection, moved by `(columns, rows)`, with
    /// the item's clip.
    fn apply_phase(&mut self, ops: &[Op], clip: Option<u32>, (dc, dr): (i32, i32), phase: Phase) {
        let clip = self.clip(clip);
        for op in ops.iter().filter(|op| op.phase() == phase) {
            self.apply(op, clip, dc, dr);
        }
    }

    #[allow(clippy::too_many_lines)]
    // One match over the op kinds, each moved and clipped the same way.
    fn apply(&mut self, op: &Op, clip: Option<CellRect>, dc: i32, dr: i32) {
        let moved = |rect: CellRect| shift_rect(rect, dc, dr);
        match op {
            Op::NodeRect(_) => {}
            Op::Anchor {
                node,
                slot,
                name,
                rect,
            } => {
                if self.anchored.insert(*slot, *node) {
                    self.snapshot.anchors.push(Anchor {
                        name: name.clone(),
                        node: *node,
                        rect: moved(*rect),
                    });
                }
            }
            Op::Focus(focus, slot) => {
                self.focus_nodes.insert(*slot, focus.node);
                let mut focus = focus.clone();
                focus.rect = moved(focus.rect);
                self.snapshot.focusables.push(focus);
            }
            Op::Table {
                node,
                fragment,
                rect,
                borders,
            } => self
                .tables
                .push((*node, *fragment, moved(*rect), clip, *borders)),
            Op::Gridded(table) => {
                self.gridded.insert(*table);
            }
            Op::Box { node, rect, style } => {
                let rect = moved(*rect);
                if !self.hides(rect.rows(), clip) {
                    self.snapshot.boxes.push(LayoutBox {
                        node: *node,
                        rect,
                        style: *style,
                        clip,
                    });
                }
            }
            Op::Rule(rule) => {
                let rule = Rule {
                    start: shift_point(rule.start, dc, dr),
                    ..*rule
                };
                self.push_rule(&rule, clip);
            }
            Op::LinkRect {
                link,
                slot,
                rect,
                focus,
            } => {
                let rect = moved(*rect);
                if let Some(link) = self.link(Some(*link))
                    && let Some(region) = self.snapshot.links.get_mut(link as usize)
                {
                    push_clipped(&mut region.rects, rect, clip);
                    let node = region.node;
                    if *focus && self.focus_nodes.insert(*slot, node) {
                        self.snapshot.focusables.push(Focusable {
                            node,
                            rect,
                            role: FocusRole::Link,
                            tab_index: 0,
                        });
                    }
                }
            }
            Op::Run {
                run,
                link,
                ellipsis,
            } => {
                let origin = shift_point(run.origin, dc, dr);
                if self.hides(origin.row..origin.row + 1, clip) {
                    return;
                }
                let mut run = run.clone();
                run.origin = origin;
                run.link = self.link(*link);
                run.clip = clip;
                let index = self.snapshot.runs.len();
                self.snapshot.runs.push(run);
                if let Some((context, padding)) = ellipsis {
                    let padding = moved(*padding);
                    let clip = clip.map_or(padding, |clip| clip.intersection(&padding));
                    self.ellipsized
                        .entry(*context)
                        .or_insert_with(|| (clip, Vec::new()))
                        .1
                        .push(index);
                }
            }
            Op::Island { island, link } => {
                let link = self.link(*link);
                let rect = moved(island.rect);
                if !self.hides(rect.rows(), clip) {
                    let mut island = island.clone();
                    island.rect = rect;
                    island.link = link;
                    island.clip = clip;
                    self.snapshot.islands.push(island);
                }
            }
        }
    }

    fn push_rule(&mut self, rule: &Rule, clip: Option<CellRect>) {
        let rule = Rule { clip, ..*rule };
        if !self.hides(rule_rows(&rule), clip) {
            self.snapshot.rules.push(rule);
        }
    }

    /// A node's slot ([`DisplayList::slots`]).
    fn slot(&self, node: NodeId) -> u32 {
        self.list.slots.get(&node).copied().unwrap_or(u32::MAX)
    }

    /// A list link's node's slot.
    fn link_slot(&self, link: u32) -> u32 {
        self.list
            .links
            .get(link as usize)
            .map_or(u32::MAX, |link| self.slot(link.node))
    }

    fn placement(&self, layer: u32) -> Placement {
        self.placements
            .get(layer as usize)
            .copied()
            .unwrap_or_default()
    }

    /// A rectangle of layer `layer` snapped to document cells.
    fn snapped(&self, layer: u32, rect: Rect) -> Snapped {
        let placement = self.placement(layer);
        let mut snapped = snap_rect(rect.translate(placement.residual), self.cell);
        snapped.col = snapped.col.saturating_add(placement.col);
        snapped.row = snapped.row.saturating_add(placement.row);
        snapped
    }

    fn cells(&self, layer: u32, rect: Rect) -> CellRect {
        to_cells(self.snapped(layer, rect))
    }

    fn clip(&self, clip: Option<u32>) -> Option<CellRect> {
        self.clips.get(clip? as usize).copied().flatten()
    }

    /// A fragment's border box snapped to document cells.
    fn fragment_cells(&self, fragment: usize) -> Option<Snapped> {
        let flat = self.tree.get(fragment)?;
        Some(self.snapped(flat.layer, self.tree.local(fragment)))
    }

    /// The row a text fragment's glyphs go on: its vertical centre, kept inside its
    /// parent's rows.
    fn text_row(&self, item: &TextItem) -> i32 {
        let placement = self.placement(item.layer);
        let rect = self
            .abs(item.fragment, item.rect)
            .translate(placement.residual);
        #[allow(clippy::cast_possible_truncation)]
        // Bounded by document size / cell size.
        let center = ((rect.y + rect.height / 2.0) / self.cell.height).floor() as i32;
        let center = center.saturating_add(placement.row);
        let parent = self
            .tree
            .get(item.fragment)
            .and_then(|flat| flat.parent)
            .and_then(|parent| self.fragment_cells(parent));
        match parent {
            Some(p) if p.rows > 0 => center.clamp(p.row, p.row_end() - 1),
            _ => center,
        }
    }

    /// The snapshot link of a list link, created on first use.
    fn link(&mut self, link: Option<u32>) -> Option<u32> {
        let index = link? as usize;
        if let Some(mapped) = self.link_map.get(index).copied().flatten() {
            return Some(mapped);
        }
        let source = self.list.links.get(index)?;
        self.snapshot.links.push(LinkRegion {
            node: source.node,
            href: source.href.clone(),
            rects: Vec::new(),
        });
        let mapped = u32::try_from(self.snapshot.links.len() - 1).ok()?;
        self.link_map[index] = Some(mapped);
        Some(mapped)
    }

    /// Whether a snapped rectangle lies entirely left of or above the canvas.
    const fn off_canvas(rect: Snapped) -> bool {
        rect.col_end() <= 0 || rect.row_end() <= 0
    }

    fn element(&self, item: &BoxItem, ops: &mut Vec<Op>) {
        // Boxes entirely off the canvas (left of or above it) are not painted.
        let px = self.abs(item.fragment, item.rect);
        let snapped = self.snapped(item.layer, px);
        if Self::off_canvas(snapped) {
            return;
        }
        let rect = to_cells(snapped);
        let node = item.node;
        let real = !item.generated;
        let hidden = !item.visible;
        if real {
            ops.push(Op::NodeRect(rect));
            if let Some(name) = &item.anchor {
                ops.push(Op::Anchor {
                    node,
                    slot: self.slot(node),
                    name: name.clone(),
                    rect,
                });
            }
            if let Some((role, tab_index)) = item.focus {
                ops.push(Op::Focus(
                    Focusable {
                        node,
                        rect,
                        role,
                        tab_index,
                    },
                    self.slot(node),
                ));
            }
        }
        let computed = item.style;
        match item.role {
            BoxRole::Table { borders } if real && !hidden => {
                ops.push(Op::Table {
                    node,
                    fragment: item.fragment,
                    rect,
                    borders,
                });
            }
            BoxRole::TableCell { table } => {
                let mut rules = Vec::new();
                let drew = rules_of(rect, &computed.borders, item.border_widths, &mut rules);
                ops.extend(rules.into_iter().map(Op::Rule));
                if drew && let Some(table) = table {
                    ops.push(Op::Gridded(table));
                }
                if computed.background.is_some() && !hidden {
                    ops.push(Op::Box {
                        node,
                        rect,
                        style: ComputedStyle {
                            borders: Borders::default(),
                            ..computed
                        },
                    });
                }
                return;
            }
            _ => {}
        }
        if hidden || (computed.background.is_none() && !computed.borders.any_visible()) {
            return;
        }
        let computed = drawn_edges(computed, item.border_widths);
        let bar = item
            .bar
            .and_then(|heavy| bar_line(rect, &computed, heavy))
            .or_else(|| self.thin_bar(item.layer, px, &computed, rect));
        if let Some((line_rect, borders)) = bar {
            ops.push(Op::Box {
                node,
                rect: line_rect,
                style: ComputedStyle {
                    background: None,
                    borders,
                    ..computed
                },
            });
        } else if computed.background.is_some() || computed.borders.any_visible() {
            let rect = self.legend_row(item, rect).map_or(rect, |row| {
                CellRect::new(rect.col, row, rect.width, rect.bottom() - row)
            });
            ops.push(Op::Box {
                node,
                rect,
                style: computed,
            });
        }
    }

    /// A borderless filled box thinner than half a cell (a divider, a progress bar) as a
    /// line in its colour: heavy from 3px, along its longer side.
    fn thin_bar(
        &self,
        layer: u32,
        px: Rect,
        style: &ComputedStyle,
        rect: CellRect,
    ) -> Option<(CellRect, Borders)> {
        let color = style.background?;
        if style.borders.any_visible() {
            return None;
        }
        let edge = |thickness: f32| BorderEdge {
            line: if thickness >= 3.0 {
                LineStyle::Heavy
            } else {
                LineStyle::Solid
            },
            color: Some(color),
        };
        let placement = self.placement(layer);
        let px = px.translate(placement.residual);
        let (cw, ch) = (self.cell.width, self.cell.height);
        // Non-negative document positions in cells.
        let floor = |value: f32, shift: i32| {
            #[allow(clippy::cast_possible_truncation)]
            // Bounded by document size / cell size.
            let cells = i64::from(value.floor() as i32) + i64::from(shift);
            u32::try_from(cells.max(0)).unwrap_or(u32::MAX)
        };
        if px.height > 0.0 && px.height < ch / 2.0 && rect.width > 0 {
            let row = floor((px.y + px.height / 2.0) / ch, placement.row);
            return Some((
                CellRect::new(rect.col, row, rect.width, 1),
                Borders {
                    top: edge(px.height),
                    ..Borders::default()
                },
            ));
        }
        if px.width > 0.0 && px.width < cw / 2.0 && rect.height > 0 {
            let col = floor((px.x + px.width / 2.0) / cw, placement.col);
            return Some((
                CellRect::new(col, rect.row, 1, rect.height),
                Borders {
                    left: edge(px.width),
                    ..Borders::default()
                },
            ));
        }
        None
    }

    /// The row a fieldset's top edge moves down to so it runs through its legend.
    fn legend_row(&self, item: &BoxItem, rect: CellRect) -> Option<u32> {
        let legend = item.legend?;
        let row = to_cells(self.fragment_cells(legend)?).row;
        (row > rect.row && row + 1 < rect.bottom()).then_some(row)
    }

    #[allow(clippy::too_many_lines)]
    // Cluster iteration, skipping and run splitting share their state.
    fn text(&self, item: &TextItem, ops: &mut Vec<Op>) {
        if item.vertical.is_some() {
            self.vertical_text(item, ops);
            return;
        }
        let row = self.text_row(item);
        // Text above the canvas is not painted (off-screen positioned content).
        let Ok(row) = u32::try_from(row) else {
            return;
        };
        let Some((context, padding)) = self.context_cells(item.context_fragment) else {
            return;
        };
        let context = to_cells(context);
        let (content_right, context_left) = (context.right(), context.col);
        let cw = self.cell.width;
        let placement = self.placement(item.layer);
        let px = self.abs(item.fragment, item.rect);
        #[allow(clippy::cast_possible_truncation)]
        // A document position in columns (negative left of the canvas).
        let start_col =
            ((px.x + placement.residual.x) / cw).round() as i64 + i64::from(placement.col);
        let slice = item.as_str();
        // Clusters in visual order: logical order, reversed for right-to-left text.
        let mut reversed: Vec<(usize, &str)> = Vec::new();
        if item.rtl {
            let mut offset = 0;
            for grapheme in bmux_cell_geometry::graphemes(slice) {
                reversed.push((offset, grapheme));
                offset += grapheme.len();
            }
            reversed.reverse();
        }
        let mut logical = 0;
        // Printable ASCII: every byte is a cluster one cell wide.
        let printable = !item.rtl && slice.bytes().all(|b| (0x20..0x7f).contains(&b));
        if printable {
            self.ascii_text(item, row, start_col, (context, padding), ops);
            return;
        }
        let mut forward = bmux_cell_geometry::graphemes(if printable { "" } else { slice });
        let mut reversed = reversed.into_iter();
        let mut next = move || {
            if item.rtl {
                return reversed.next();
            }
            let at = logical;
            let grapheme = if printable {
                slice.get(at..=at)?
            } else {
                forward.next()?
            };
            logical += grapheme.len();
            Some((at, grapheme))
        };
        let capacity = slice.len();
        let mut col = start_col;
        let mut pending: Option<Pending> = None;
        let link = if item.marker { None } else { item.link };
        let ellipsis = item.ellipsis.then(|| (item.context, to_cells(padding)));
        // Each run's ops as it ends (most text makes one run).
        let emit =
            |run: Pending, ops: &mut Vec<Op>| self.text_run(item, run, row, (link, ellipsis), ops);
        while let Some((byte, grapheme)) = next() {
            let source = item.range.start + byte..item.range.start + byte + grapheme.len();
            if grapheme == "\t" {
                let tab = 8 - (col - i64::from(context_left)).rem_euclid(8);
                if let Some(run) = pending.take() {
                    emit(run, ops);
                }
                col += tab;
                continue;
            }
            let space = grapheme == " " || grapheme == "\u{a0}";
            let skip = grapheme.is_empty()
                || grapheme == "\n"
                || grapheme == "\r\n"
                || grapheme == "\u{FFFC}"
                || grapheme == "\u{AD}"
                || (space && col >= i64::from(content_right))
                // Clusters left of the canvas are not painted.
                || col < 0;
            let width = if printable {
                1
            } else {
                u8::try_from(bmux_cell_geometry::display_width(grapheme)).unwrap_or(2)
            };
            if skip {
                if let Some(run) = pending.take() {
                    emit(run, ops);
                }
                if !(grapheme == "\u{AD}" || grapheme == "\n") {
                    col += i64::from(width);
                }
                continue;
            }
            let start = u32::try_from(col).unwrap_or(u32::MAX);
            let run = pending.get_or_insert_with(|| Pending::new(start, capacity));
            run.push(grapheme, width, source);
            col += i64::from(width);
        }
        if let Some(run) = pending.take() {
            emit(run, ops);
        }
    }

    /// [`Self::text`] for a vertical line's text: cells cannot turn glyphs, so every
    /// grapheme stands upright in a row of its own (as the cell measurers lay them out),
    /// down the fragment from its top row and centred across it; wide graphemes take two
    /// columns. Right-to-left runs paint their clusters bottom up.
    fn vertical_text(&self, item: &TextItem, ops: &mut Vec<Op>) {
        let placement = self.placement(item.layer);
        let px = self
            .abs(item.fragment, item.rect)
            .translate(placement.residual);
        let (cw, ch) = (self.cell.width, self.cell.height);
        let centre = (px.x + px.width / 2.0) / cw;
        #[allow(clippy::cast_possible_truncation)]
        // Document positions in rows (negative above the canvas).
        let top = (px.y / ch).round() as i64 + i64::from(placement.row);
        let link = if item.marker { None } else { item.link };
        let slice = item.as_str();
        let mut clusters: Vec<(usize, &str)> = Vec::new();
        let mut offset = 0;
        for grapheme in bmux_cell_geometry::graphemes(slice) {
            clusters.push((offset, grapheme));
            offset += grapheme.len();
        }
        if item.rtl {
            clusters.reverse();
        }
        let mut row = top;
        for (byte, grapheme) in clusters {
            let width = u8::try_from(bmux_cell_geometry::display_width(grapheme)).unwrap_or(2);
            if width == 0 {
                continue;
            }
            let at = row;
            row += 1;
            let blank =
                grapheme.trim().is_empty() || grapheme == "\u{FFFC}" || grapheme == "\u{AD}";
            #[allow(clippy::cast_possible_truncation)]
            // A document position in columns.
            let col = (centre - f32::from(width) / 2.0).round() as i64 + i64::from(placement.col);
            let (Ok(row), Ok(col)) = (u32::try_from(at), u32::try_from(col)) else {
                // Above or left of the canvas.
                continue;
            };
            if blank {
                continue;
            }
            let source = item.range.start + byte..item.range.start + byte + grapheme.len();
            let mut run = Pending::new(col, grapheme.len());
            run.push(grapheme, width, source);
            self.text_run(item, run, row, (link, None), ops);
        }
    }

    /// [`Self::text`] for printable ASCII (one cell per byte), starting at column `start_col`
    /// in `context` (its content box; `padding` its padding box): runs are the stretches
    /// between the clusters left out (left of the canvas, and spaces hanging past the
    /// content box), copied whole.
    fn ascii_text(
        &self,
        item: &TextItem,
        row: u32,
        start_col: i64,
        (context, padding): (CellRect, Snapped),
        ops: &mut Vec<Op>,
    ) {
        let link = if item.marker { None } else { item.link };
        let ellipsis = item.ellipsis.then(|| (item.context, to_cells(padding)));
        let right = i64::from(context.right());
        let bytes = item.as_str().as_bytes();
        #[allow(clippy::cast_possible_wrap)]
        // Text lengths are far below i64::MAX.
        let left_out = |at: usize| {
            let col = start_col + at as i64;
            col < 0 || (bytes[at] == b' ' && col >= right)
        };
        let mut start = 0;
        while start < bytes.len() {
            if left_out(start) {
                start += 1;
                continue;
            }
            let mut end = start + 1;
            while end < bytes.len() && !left_out(end) {
                end += 1;
            }
            #[allow(clippy::cast_possible_wrap)]
            // As above.
            let col = u32::try_from(start_col + start as i64).unwrap_or(u32::MAX);
            let run = Pending::ascii(col, &item.as_str()[start..end], item.range.start + start);
            self.text_run(item, run, row, (link, ellipsis), ops);
            start = end;
        }
    }

    /// The ops of one run of a text item on `row`, with the item's link (none for markers)
    /// and ellipsizing block.
    fn text_run(
        &self,
        item: &TextItem,
        run: Pending,
        row: u32,
        (link, ellipsis): (Option<u32>, Option<(NodeId, CellRect)>),
        ops: &mut Vec<Op>,
    ) {
        let text_run = TextRun {
            node: item.node,
            context: item.context,
            origin: CellPoint::new(run.col, row),
            text: run.text,
            clusters: run.clusters,
            source: if item.marker {
                0..0
            } else {
                run.source_start..run.source_end
            },
            style: item.style,
            background: item.background,
            link: None,
            kind: if item.marker {
                TextRunKind::Marker
            } else {
                TextRunKind::Content
            },
            clip: None,
        };
        if item.marker {
            ops.push(Op::Run {
                run: text_run,
                link: item.link,
                ellipsis: None,
            });
            return;
        }
        let rect = text_run.rect();
        if let Some(link) = link {
            ops.push(Op::LinkRect {
                link,
                slot: self.link_slot(link),
                rect,
                focus: true,
            });
        }
        for (node, name) in &item.anchors {
            ops.push(Op::Anchor {
                node: *node,
                slot: self.slot(*node),
                name: name.clone(),
                rect,
            });
        }
        ops.push(Op::NodeRect(rect));
        ops.push(Op::Run {
            run: text_run,
            link,
            ellipsis,
        });
    }

    /// A form control's (or placeholder's) generated text, cut to its content box.
    fn control(&self, item: &ControlItem, ops: &mut Vec<Op>) {
        let px = self.abs(item.fragment, item.rect);
        if Self::off_canvas(self.snapped(item.layer, px)) {
            return;
        }
        let rect = self.cells(item.layer, px);
        let (text, content) = match &item.text {
            ControlText::Blank => (
                " ".repeat(rect.width as usize),
                CellRect::new(rect.col, rect.row, rect.width, 1),
            ),
            ControlText::Range(fraction) => (slider(*fraction, rect.width), rect),
            ControlText::Text(text) => (text.clone(), rect),
        };
        let style = if matches!(item.text, ControlText::Blank) {
            TextStyle::default()
        } else {
            item.style
        };
        let mut run = Pending::new(content.col, text.len());
        let mut offset = 0usize;
        for grapheme in bmux_cell_geometry::graphemes(&text) {
            let width = u8::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(2);
            if run.width + u32::from(width) > content.width.max(1) {
                break;
            }
            run.push(grapheme, width, offset..offset + grapheme.len());
            offset += grapheme.len();
        }
        if run.clusters.is_empty() {
            return;
        }
        ops.push(Op::Run {
            run: TextRun {
                node: item.node,
                context: item.node,
                origin: CellPoint::new(run.col, content.row),
                text: run.text,
                clusters: run.clusters,
                source: 0..0,
                style,
                background: None,
                link: None,
                kind: TextRunKind::Control,
                clip: None,
            },
            link: None,
            ellipsis: None,
        });
    }

    fn island(&self, item: &IslandItem, ops: &mut Vec<Op>) {
        let px = self.abs(item.fragment, item.rect);
        if Self::off_canvas(self.snapped(item.layer, px)) {
            return;
        }
        let rect = self.cells(item.layer, px);
        if let Some(link) = item.link {
            ops.push(Op::LinkRect {
                link,
                slot: self.link_slot(link),
                rect,
                focus: false,
            });
        }
        ops.push(Op::Island {
            island: RasterIsland {
                id: item.island,
                node: item.node,
                rect,
                kind: item.kind,
                alt: item.alt.clone(),
                caption: item.caption.clone(),
                intrinsic: item.intrinsic,
                source: item.source.clone(),
                link: None,
                clip: None,
            },
            link: item.link,
        });
    }

    /// Whether any grid cell of the table at `fragment` draws a line where the projection
    /// would put it (on the canvas, with cells). `known` holds the answers for the fragments
    /// looked at so far, so that tables inside each other do not walk the same cells again.
    fn grid_drawn(&self, fragment: usize, known: &mut BTreeMap<usize, bool>) -> bool {
        let mut stack = vec![fragment];
        while let Some(index) = stack.pop() {
            match known.get(&index) {
                Some(true) => {
                    self.holds_grid(index, fragment, known);
                    return true;
                }
                Some(false) => continue,
                None => {}
            }
            #[cfg(test)]
            tests::VISITED.set(tests::VISITED.get() + 1);
            // (Stays when a grid cell turns up later, unless it is inside: everything else
            // the walk got to by then, it finished.)
            known.insert(index, false);
            let Some(flat) = self.tree.get(index) else {
                continue;
            };
            for item in self.items(index) {
                if let DisplayItem::Box(cell) = item
                    && matches!(cell.role, BoxRole::TableCell { .. })
                    && crate::build::draws_grid(cell)
                {
                    let snapped = self.snapped(cell.layer, self.abs(cell.fragment, cell.rect));
                    if !Self::off_canvas(snapped) && !to_cells(snapped).is_empty() {
                        self.holds_grid(index, fragment, known);
                        return true;
                    }
                }
            }
            stack.extend(flat.children.iter().copied());
        }
        false
    }

    /// Notes that `index`, and what holds it up to `top`, have a grid cell that draws a line.
    fn holds_grid(&self, index: usize, top: usize, known: &mut BTreeMap<usize, bool>) {
        let mut at = Some(index);
        while let Some(index) = at {
            known.insert(index, true);
            at = self
                .tree
                .get(index)
                .and_then(|flat| flat.parent)
                .filter(|_| index != top);
        }
    }

    fn finish(&mut self) {
        // A table's own border takes no space: it is drawn on the cell grid's outer edges,
        // where it joins the cells' lines, and only with a grid.
        let mut rules = Vec::new();
        let mut known = BTreeMap::new();
        for (table, fragment, rect, clip, borders) in std::mem::take(&mut self.tables) {
            if self.gridded.contains(&table) || self.grid_drawn(fragment, &mut known) {
                rules.clear();
                rules_of(rect, &borders, [1.0; 4], &mut rules);
                for rule in &rules {
                    self.push_rule(rule, clip);
                }
            }
        }
        for (_, (clip, runs)) in std::mem::take(&mut self.ellipsized) {
            ellipsize(&mut self.snapshot.runs, &runs, clip);
        }
    }
}

/// Add a link's hit rectangle: only its part inside the clip, so a link a scroll container
/// clips does not catch clicks outside it.
fn push_clipped(rects: &mut Vec<CellRect>, rect: CellRect, clip: Option<CellRect>) {
    let rect = clip.map_or(rect, |clip| rect.intersection(&clip));
    if !rect.is_empty() {
        rects.push(rect);
    }
}

/// A range slider `width` cells wide with its thumb at `fraction` of the track.
#[must_use]
pub fn slider(fraction: f64, width: u32) -> String {
    if width == 0 {
        return String::new();
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    // The fraction is within 0..=1, so the column is within the track.
    let thumb = (fraction.clamp(0.0, 1.0) * f64::from(width - 1)).round() as u32;
    (0..width)
        .map(|col| match col.cmp(&thumb) {
            std::cmp::Ordering::Less => '━',
            std::cmp::Ordering::Equal => '●',
            std::cmp::Ordering::Greater => '─',
        })
        .collect()
}

/// `style` with only the border edges that occupy layout space.
fn drawn_edges(mut style: ComputedStyle, widths: [f32; 4]) -> ComputedStyle {
    let [top, right, bottom, left] = widths;
    for (edge, width) in [
        (&mut style.borders.top, top),
        (&mut style.borders.right, right),
        (&mut style.borders.bottom, bottom),
        (&mut style.borders.left, left),
    ] {
        if width <= 0.0 {
            *edge = BorderEdge::default();
        }
    }
    style
}

/// A bar (a thin filled box given one row) as a line across its row.
fn bar_line(rect: CellRect, style: &ComputedStyle, heavy: bool) -> Option<(CellRect, Borders)> {
    if rect.is_empty() {
        return None;
    }
    let edge = BorderEdge {
        line: if heavy {
            LineStyle::Heavy
        } else {
            LineStyle::Solid
        },
        color: style.background,
    };
    Some((
        CellRect::new(rect.col, rect.row, rect.width, 1),
        Borders {
            top: edge,
            ..Borders::default()
        },
    ))
}

/// End each row of `runs` that crosses the right edge of `clip` with an ellipsis in its last
/// visible cell.
fn ellipsize(all: &mut [TextRun], runs: &[usize], clip: CellRect) {
    let right = clip.right();
    let rows: BTreeSet<u32> = runs
        .iter()
        .map(|&index| &all[index])
        .filter(|run| run.origin.col + run.width() > right)
        .map(|run| run.origin.row)
        .collect();
    for row in rows {
        let cut = right.saturating_sub(1);
        for &index in runs {
            let run = &mut all[index];
            if run.origin.row != row || run.origin.col + run.width() <= cut {
                continue;
            }
            let keep = run
                .clusters
                .iter()
                .take_while(|cluster| {
                    run.origin.col + cluster.offset + u32::from(cluster.width) <= cut
                })
                .count();
            run.clusters.truncate(keep);
            let end = run.clusters.last().map_or(0, |cluster| cluster.text.end);
            run.text.truncate(end as usize);
            if run.origin.col <= cut {
                let start = u32::try_from(run.text.len()).unwrap_or(u32::MAX);
                run.text.push('…');
                run.clusters.push(TextCluster {
                    offset: cut - run.origin.col,
                    width: 1,
                    text: start..start + 3,
                });
                break;
            }
        }
    }
}

/// A run being collected, one cluster at a time.
struct Pending {
    col: u32,
    width: u32,
    text: String,
    clusters: Vec<TextCluster>,
    source_start: u32,
    source_end: u32,
}

impl Pending {
    fn new(col: u32, capacity: usize) -> Self {
        Self {
            col,
            width: 0,
            text: String::with_capacity(capacity),
            clusters: Vec::with_capacity(capacity),
            source_start: u32::MAX,
            source_end: 0,
        }
    }

    /// A run of printable ASCII `text` (one cluster per byte) at column `col`, from source
    /// offset `source`.
    fn ascii(col: u32, text: &str, source: usize) -> Self {
        let index = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        let len = index(text.len());
        Self {
            col,
            width: len,
            text: text.to_owned(),
            clusters: (0..len)
                .map(|at| TextCluster {
                    offset: at,
                    width: 1,
                    text: at..at + 1,
                })
                .collect(),
            source_start: index(source),
            source_end: index(source + text.len()),
        }
    }

    fn push(&mut self, text: &str, width: u8, source: std::ops::Range<usize>) {
        let start = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
        self.text.push_str(text);
        let end = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
        self.clusters.push(TextCluster {
            offset: self.width,
            width,
            text: start..end,
        });
        self.width += u32::from(width);
        self.source_start = self
            .source_start
            .min(u32::try_from(source.start).unwrap_or(u32::MAX));
        self.source_end = self
            .source_end
            .max(u32::try_from(source.end).unwrap_or(u32::MAX));
    }
}

#[cfg(test)]
mod tests {
    use bmux_css::properties::ComputedValues;
    use bmux_layout::geom::{AvailableSpace, Size};
    use bmux_layout::input::NodeKey;
    use bmux_layout::simple::SimpleTree;

    use super::*;
    use crate::source::{ControlContent, IslandContent, PaintSource, Resolved, Semantics};

    thread_local! {
        /// Fragments looked at for grid lines.
        pub static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// A document that is only boxes.
    struct Boxes(SimpleTree, BTreeMap<NodeKey, NodeKey>);

    impl PaintSource for Boxes {
        fn resolve(&self, key: NodeKey) -> Option<Resolved<'_>> {
            Some(Resolved {
                element: key,
                node: NodeId(key.0),
                pseudo: None,
                style: self.0.style(key)?,
                heavy: [false; 4],
                bar: None,
            })
        }

        fn parent(&self, node: NodeKey) -> Option<NodeKey> {
            self.1.get(&node).copied()
        }

        fn style(&self, element: NodeKey) -> Option<&ComputedValues> {
            self.0.style(element)
        }

        fn node_id(&self, element: NodeKey) -> NodeId {
            NodeId(element.0)
        }

        fn semantics(&self, _: NodeKey) -> Semantics {
            Semantics::default()
        }

        fn code_like(&self, _: NodeKey) -> bool {
            false
        }

        fn link_href(&self, _: NodeKey) -> Option<String> {
            None
        }

        fn id_attribute(&self, _: NodeKey) -> Option<String> {
            None
        }

        fn island(&self, _: NodeKey) -> Option<IslandContent> {
            None
        }

        fn controls(&self, _: NodeKey) -> Vec<ControlContent> {
            Vec::new()
        }
    }

    /// Projects `markup`: the rules drawn, how many fragments it has and how many were
    /// looked at for grid lines.
    fn grid(markup: &str) -> (Vec<Rule>, usize, usize) {
        let (tree, elements) = bmux_layout::markup::parse(markup);
        let parents = elements
            .iter()
            .flat_map(|&element| {
                tree.child_keys(element)
                    .iter()
                    .map(move |&child| (child, element))
            })
            .collect();
        let mut layout = bmux_layout::LayoutTree::new(&tree);
        let fragments = layout.layout(
            Size::new(
                AvailableSpace::Definite(400.0),
                AvailableSpace::Definite(400.0),
            ),
            &bmux_layout::text::MonospaceMeasurer::ahem(),
        );
        let list = crate::build(&fragments, &Boxes(tree, parents));
        VISITED.set(0);
        let cell = CellSize {
            width: 8.0,
            height: 16.0,
        };
        let rules = project(&list, &fragments, cell).snapshot.rules;
        let mut count = 0;
        while fragments.get(count).is_some() {
            count += 1;
        }
        (rules, count, VISITED.get())
    }

    #[test]
    fn nested_tables_look_for_grid_lines_once() {
        const DEPTH: usize = 60;
        let table = "<table style=\"border:1px solid\"><tr>";
        let nested = |cell: &str, last: &str| {
            format!(
                "<div>{}{last}{}</div>",
                format!("{table}{cell}").repeat(DEPTH),
                "</td></tr></table>".repeat(DEPTH)
            )
        };
        // No cell draws a line: every table asks, and none draws its border.
        let (rules, fragments, visited) = grid(&nested("<td>", "x"));
        assert!(rules.is_empty(), "{rules:?}");
        assert!(visited >= DEPTH, "{visited}");
        assert!(visited <= fragments, "{visited} of {fragments}");
        // Only the innermost table's does: all draw theirs.
        let inner = "<td>x</td><td><table><tr><td style=\"border:1px solid\">y</td></tr></table>";
        let (rules, fragments, visited) = grid(&nested("<td>", inner));
        assert!(rules.len() >= DEPTH, "{} rules", rules.len());
        assert!(visited <= fragments, "{visited} of {fragments}");
    }

    #[test]
    fn slider_places_the_thumb() {
        assert_eq!(slider(0.0, 5), "●────");
        assert_eq!(slider(1.0, 5), "━━━━●");
        assert_eq!(slider(0.5, 5), "━━●──");
        assert_eq!(slider(0.5, 0), "");
    }
}
