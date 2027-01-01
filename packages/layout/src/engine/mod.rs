//! The layout engine core: inputs / outputs, the per-box cache, dispatch to formatting
//! context algorithms, and shared sizing helpers.

pub mod block;
pub mod flex;
pub mod float;
pub mod grid;
pub mod groups;
pub mod inline;
pub mod multicol;
pub mod orthogonal;
pub mod parallel;
pub mod positioned;
pub mod replaced;
pub mod table;

use std::sync::Arc;

use bmux_css::properties::keywords::FlexDirection;
use bmux_css::properties::values::Size as CssSize;
use bmux_css::values::length::ComputedLengthPercentage;

use crate::boxtree::{BoxId, BoxKind, BoxTree, LayoutBox};
use crate::fragment::Fragment;
use crate::geom::{AvailableSpace, Axis, Point, Size, clamp_opt};
use crate::style::{StyleExt, resolve_lp};
use crate::text::TextMeasurer;
use crate::{LayoutConfig, LayoutStats};

/// Whether a layout call must produce fragments or only a size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Full layout with fragments.
    Layout,
    /// Size only.
    Size,
}

/// What a caller of a [`Mode::Size`] layout looks at: the rest of the output may be missing,
/// and is not worked out where that takes more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Needs {
    /// The width.
    Width,
    /// The size.
    Size,
    /// The size and the baselines.
    All,
}

impl Needs {
    /// What tells the size in `axis`.
    pub const fn axis(axis: Axis) -> Self {
        match axis {
            Axis::Horizontal => Self::Width,
            Axis::Vertical => Self::Size,
        }
    }
}

/// Whether the box's own sizing properties apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sizing {
    /// `width` / `height` / min / max apply.
    Inherent,
    /// Ignore the box's own preferred / min / max sizes (content-based sizing).
    Content,
}

/// An intrinsic size constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Constraint {
    /// min-content.
    Min,
    /// max-content.
    Max,
}

/// Inputs to laying out one box as an independent formatting context.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Input {
    /// Border-box sizes fixed by the parent.
    pub known: Size<Option<f32>>,
    /// The containing block size (the percentage basis).
    pub parent: Size<Option<f32>>,
    /// The space available to the margin box.
    pub available: Size<AvailableSpace>,
    /// Layout or size only.
    pub mode: Mode,
    /// What of a size-only layout is needed.
    pub needs: Needs,
    /// Whether own sizing properties apply.
    pub sizing: Sizing,
    /// Whether each `known` size is definite (a percentage basis for descendants). A
    /// flex item sized from an indefinite flex basis has a known but indefinite height.
    pub definite: Size<bool>,
}

impl Input {
    /// Whether nothing but what `needs` says has to be worked out.
    pub fn only_needs(&self, needs: Needs) -> bool {
        self.mode == Mode::Size && self.needs <= needs
    }

    /// A full layout input.
    pub const fn layout(
        known: Size<Option<f32>>,
        parent: Size<Option<f32>>,
        available: Size<AvailableSpace>,
    ) -> Self {
        Self {
            known,
            parent,
            available,
            mode: Mode::Layout,
            needs: Needs::All,
            sizing: Sizing::Inherent,
            definite: crate::geom::Size::new(true, true),
        }
    }

    /// A size-only input.
    pub const fn size(
        known: Size<Option<f32>>,
        parent: Size<Option<f32>>,
        available: Size<AvailableSpace>,
    ) -> Self {
        Self {
            known,
            parent,
            available,
            mode: Mode::Size,
            needs: Needs::All,
            sizing: Sizing::Inherent,
            definite: crate::geom::Size::new(true, true),
        }
    }
}

/// Alignment of a static position inside a flex / grid container (fractions of the free
/// space: 0 start, 0.5 center, 1 end).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticAlign {
    /// The container's content box size.
    pub area: Size,
    /// Horizontal fraction.
    pub x: f32,
    /// Vertical fraction.
    pub y: f32,
    /// Fractions used instead when the box overflows the area (`safe` alignment).
    pub fallback: Option<(f32, f32)>,
}

/// An absolutely positioned descendant waiting for its containing block, or a column
/// spanner deeper in a multi-column container's content (not absolutely positioned; see
/// `multicol::spans_columns`) on its way to the container, which lays it out.
#[derive(Debug, Clone, PartialEq)]
pub struct Hoisted {
    /// The box.
    pub id: BoxId,
    /// The static position of the margin box's top-left corner, relative to the border box
    /// of the fragment currently carrying it.
    pub static_pos: Point,
    /// Flex / grid static-position alignment.
    pub align: Option<StaticAlign>,
}

impl Hoisted {
    pub fn translated(&self, offset: Point) -> Self {
        Self {
            id: self.id,
            static_pos: self.static_pos + offset,
            align: self.align,
        }
    }
}

/// The result of laying out a box.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    /// The border-box size.
    pub size: Size,
    /// The first baseline from the border-box top.
    pub first_baseline: Option<f32>,
    /// The last baseline from the border-box top.
    pub last_baseline: Option<f32>,
    /// The fragment (layout mode only).
    pub fragment: Option<Arc<Fragment>>,
    /// Absolutely positioned descendants whose containing block is an ancestor.
    pub hoisted: Vec<Hoisted>,
}

impl Output {
    pub const fn sized(size: Size) -> Self {
        Self {
            size,
            first_baseline: None,
            last_baseline: None,
            fragment: None,
            hoisted: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CacheKey {
    known: Size<Option<u32>>,
    parent: Size<Option<u32>>,
    available: Size<(u8, u32)>,
    sizing: Sizing,
    definite: Size<bool>,
}

const fn space_key(space: AvailableSpace) -> (u8, u32) {
    match space {
        AvailableSpace::Definite(v) => (0, v.to_bits()),
        AvailableSpace::MinContent => (1, 0),
        AvailableSpace::MaxContent => (2, 0),
    }
}

impl CacheKey {
    fn new(input: &Input) -> Self {
        Self {
            known: input.known.map(|v| v.map(f32::to_bits)),
            parent: input.parent.map(|v| v.map(f32::to_bits)),
            available: input.available.map(space_key),
            sizing: input.sizing,
            definite: input.definite,
        }
    }
}

const CACHE_ENTRIES: usize = 8;

/// Layout results a layout replaced, dropped later ([`crate::LayoutTree::collect_garbage`])
/// instead of in the layout: freeing an old subtree of fragments costs about as much as
/// building it, and is better spent when the host is idle.
#[derive(Debug, Default)]
pub struct Trash {
    items: Vec<Garbage>,
}

impl Clone for Trash {
    /// A copy of a layout state starts with nothing to drop.
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// One replaced layout result.
#[derive(Debug)]
#[allow(dead_code)]
// Held only to be dropped later.
enum Garbage {
    Output(Output),
    Lines(Arc<inline::CachedLines>),
    Flows(Vec<Arc<block::ChildFlow>>),
    Runs(groups::Runs),
    Breaks(crate::fragmentation::BreakMemo),
}

impl Trash {
    pub(crate) fn output(&mut self, output: Output) {
        if output.fragment.is_some() {
            self.items.push(Garbage::Output(output));
        }
    }

    pub(crate) fn lines(&mut self, lines: Option<(inline::InlineKey, Arc<inline::CachedLines>)>) {
        if let Some((_, lines)) = lines {
            self.items.push(Garbage::Lines(lines));
        }
    }

    pub(crate) fn flows(&mut self, flows: Vec<Arc<block::ChildFlow>>) {
        if !flows.is_empty() {
            self.items.push(Garbage::Flows(flows));
        }
    }

    pub(crate) fn breaks(&mut self, memo: crate::fragmentation::BreakMemo) {
        if !memo.is_empty() {
            self.items.push(Garbage::Breaks(memo));
        }
    }

    pub(crate) fn runs(&mut self, runs: groups::Runs) {
        if !runs.is_empty() {
            self.items.push(Garbage::Runs(runs));
        }
    }

    /// How many results wait to be dropped.
    pub(crate) const fn len(&self) -> usize {
        self.items.len()
    }
}

/// Per-box layout cache.
#[derive(Debug, Clone, Default)]
pub struct BoxCache {
    entries: Vec<(CacheKey, Needs, Output)>,
    intrinsic: [Option<f32>; 2],
    /// Whether a height can change widths ([`Engine::width_follows_height`]), those of what is in it.
    width_below_follows_height: Option<bool>,
    /// The box's inline formatting context, with the percentage basis (bits) it was
    /// prepared for.
    inline: Option<(Option<u32>, Arc<inline::Prepared>)>,
    /// The box's lines, laid out without floats (relative to where they start), most
    /// recent first.
    lines: [Option<(inline::InlineKey, Arc<inline::CachedLines>)>; 2],
    /// Bumped whenever the box's cached layout is dropped: a flow record of the box made at
    /// an older epoch no longer applies.
    pub epoch: u32,
    /// What each in-flow child did the last times this box's children were flowed (kept
    /// when the box is invalidated, so an unchanged prefix and suffix are reused).
    pub flows: block::FlowRecords,
    /// The children whose cached layout was dropped (group records made before do not
    /// apply to their groups).
    pub child_log: groups::ChildLog,
    /// What each group of children did the last times they were flowed (wide containers).
    pub groups: groups::GroupRecords,
    /// The intrinsic contributions of each group of children (wide containers).
    pub intrinsic_groups: groups::IntrinsicGroups,
    /// A grid's explicit grid and placement, which no width changes.
    grid: Option<Arc<grid::GridPrep>>,
    /// A multi-column container's column content, kept inside an outer fragmentation
    /// (`Engine::fragmenting`) for it to plan the columns again.
    pub columns: Option<Arc<crate::fragmentation::ColumnFlow>>,
    /// The column content kept with each cached output that has some, with the output's
    /// size (`columns` is the one of the output last returned: a cached output brings its
    /// own back, and fragmentation finds a fragment's own by its size, see [`Kept`]).
    kept_columns: Vec<(CacheKey, Size, Arc<crate::fragmentation::ColumnFlow>)>,
    /// A multi-column container's column content's break points, per top-level box (kept
    /// when the box is invalidated, for the boxes that did not change).
    pub breaks: crate::fragmentation::BreakMemo,
}

impl BoxCache {
    /// The output stored for `key`, kept as the most recently used entry (entries used
    /// on every layout outlive a stream of one-off keys).
    fn lookup(&mut self, key: &CacheKey, input: &Input) -> Option<&Output> {
        let at = self.entries.iter().position(|(k, has, out)| {
            k == key
                && match input.mode {
                    Mode::Size => *has >= input.needs,
                    Mode::Layout => out.fragment.is_some(),
                }
        })?;
        let entry = self.entries.remove(at);
        self.entries.push(entry);
        self.entries.last().map(|(_, _, out)| out)
    }

    fn store(&mut self, key: CacheKey, has: Needs, output: Output, trash: &mut Trash) {
        if let Some(entry) = self.entries.iter_mut().find(|(k, ..)| *k == key) {
            if entry.2.fragment.is_none() || output.fragment.is_some() {
                entry.1 = has;
                trash.output(std::mem::replace(&mut entry.2, output));
            }
            return;
        }
        if self.entries.len() >= CACHE_ENTRIES {
            trash.output(self.entries.remove(0).2);
        }
        self.entries.push((key, has, output));
    }

    /// Drops everything except the flow and group records and the child log, which stay
    /// usable for the children that did not change.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.intrinsic = [None; 2];
        self.width_below_follows_height = None;
        self.inline = None;
        self.lines = [None, None];
        self.grid = None;
        self.columns = None;
        self.kept_columns.clear();
        self.epoch = self.epoch.wrapping_add(1);
    }
}

/// The layout engine for one pass.
#[allow(clippy::struct_excessive_bools)]
// Independent switches of one layout pass.
pub struct Engine<'a> {
    pub tree: &'a BoxTree,
    pub cache: &'a mut [BoxCache],
    pub measurer: &'a dyn TextMeasurer,
    pub config: &'a LayoutConfig,
    pub stats: &'a mut LayoutStats,
    /// Track sizes handed from grids to their subgrids (CSS Grid 2 §9), keyed by the subgrid.
    pub subgrids: std::collections::BTreeMap<BoxId, grid::SubgridTracks>,
    /// The viewport, physical (the initial containing block orthogonal flows fall back to).
    pub viewport: crate::Viewport,
    /// Lay the inline content holding these text nodes' source offsets out from there (the
    /// rest of paragraphs a page of another width continues; see `fragmentation`). Set
    /// only for a layout with caches of its own.
    pub resume: Option<&'a crate::fragmentation::Resumed>,
    /// Progressive layout: the root's block flow stops once it reaches this block position
    /// (its formatting context's), so the content up to there is laid out exactly and the
    /// rest later ([`crate::LayoutTree::set_progressive_stop`]).
    pub stop: Option<f32>,
    /// Whether the flow being laid out is the root's own (where it may stop).
    pub progressive: bool,
    /// Whether the current flow stopped early (it lays out no more children).
    pub partial: bool,
    /// How many flows stopped early so far: outputs and records made while it grew hold
    /// a stopped flow and are not cached.
    pub stopped: u64,
    /// Scroll containers with a definite block size stop their own content's flow past
    /// what their scrollport shows (their offsets, when set): their size does not depend
    /// on it.
    pub panes: Option<&'a crate::tree::ScrollState>,
    /// The `content-visibility: auto` boxes whose contents are skipped (not relevant to
    /// the user), and the remembered content-box sizes of such boxes
    /// ([`crate::LayoutTree::set_skipped_contents`]).
    pub skips: &'a crate::ContentSkips,
    /// The pool to break lines on ahead of wide containers' flows
    /// ([`LayoutTree::set_parallel`](crate::LayoutTree::set_parallel)).
    pub parallel: Option<&'a crate::Parallel>,
    /// Whether the flow being laid out is inside one whose lines were broken ahead, if there
    /// were enough.
    pub ahead: bool,
    /// Whether an intrinsic size is being worked out, with what is in the box.
    pub sizing: bool,
    /// What this layout replaced, to drop later.
    pub trash: Trash,
    /// Line breaking's working lists, reused from one inline formatting context to the next.
    pub line_scratch: inline::LineScratch,
    /// Whether the content being laid out will be fragmented (pagination, or a multi-column
    /// container's columns): multi-column containers inside keep their column content.
    pub fragmenting: bool,
    /// What a multi-column container may take to plan those nested in it, once one needed to
    /// know (see `multicol::plan_share`); `Some(0)` when they do not balance.
    pub plan_share: Option<usize>,
}

/// Sizes a box takes from its own style, as border-box values.
#[derive(Debug, Clone, Copy)]
pub struct OwnSizes {
    pub preferred: Size<Option<f32>>,
    pub min: Size<Option<f32>>,
    pub max: Size<Option<f32>>,
}

impl Engine<'_> {
    /// Lays out a box that establishes an independent formatting context.
    pub fn layout_box(&mut self, id: BoxId, mut input: Input) -> Output {
        if input.only_needs(Needs::Width) && !self.width_follows_height(id) {
            // The same answer for all heights is worked out once.
            input.known.height = None;
            input.parent.height = None;
            input.available.height = AvailableSpace::MaxContent;
            input.definite.height = true;
        }
        let key = CacheKey::new(&input);
        let has = match input.mode {
            Mode::Size => input.needs,
            Mode::Layout => Needs::All,
        };
        // Inside a fragmentation, a multi-column container's cached output comes with the
        // column content kept with it; one laid out without keeping it lays out again.
        let fragmenting = self.fragmenting && input.mode == Mode::Layout;
        let keep = fragmenting && is_multicol(self.tree, id) && {
            let cache = &mut self.cache[id.index()];
            let kept = cache.kept_columns.iter().find(|(k, _, _)| *k == key);
            cache.columns = kept.map(|(_, _, columns)| Arc::clone(columns));
            cache.columns.is_none()
        };
        if !keep && let Some(output) = self.cache[id.index()].lookup(&key, &input) {
            self.stats.cache_hits += 1;
            return output.clone();
        }
        self.stats.layouts += 1;
        let tree = self.tree;
        let b = tree.get(id);
        if self.skipped(id).is_some() && !matches!(b.kind, BoxKind::Block | BoxKind::Replaced(_)) {
            // Skipped contents: a size-contained box with nothing inside, whatever its
            // display.
            let output = block::layout_independent_block(self, id, input);
            self.cache[id.index()].store(key, has, output.clone(), &mut self.trash);
            return output;
        }
        // Only the root's own block flow, and that of scroll containers with a definite
        // block size, stops early: anything else lays out whole.
        let outer = (self.progressive, self.stop, self.partial);
        let stopped = self.stopped;
        let flows = input.mode == Mode::Layout
            && matches!(b.kind, BoxKind::Block)
            && b.orthogonal.is_none();
        let pane = flows.then(|| self.pane_stop(id, &input)).flatten();
        if let Some(stop) = pane {
            self.progressive = true;
            self.stop = Some(stop);
            self.partial = false;
        } else {
            self.progressive = self.stop.is_some() && tree.root() == Some(id) && flows;
        }
        // (Lines are broken ahead through blocks: what is in these was not reached.)
        let ahead = self.ahead;
        self.ahead &= !matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table)
            && !is_multicol(tree, id);
        let output = match b.kind {
            _ if b.orthogonal.is_some() => orthogonal::layout_orthogonal(self, id, input),
            BoxKind::Block | BoxKind::Cell | BoxKind::Caption => {
                block::layout_independent_block(self, id, input)
            }
            BoxKind::Flex => flex::layout_flex(self, id, input),
            BoxKind::Grid => grid::layout_grid(self, id, input),
            BoxKind::Table => table::layout_table(self, id, input),
            BoxKind::Replaced(_) => replaced::layout_replaced(self, id, input),
            BoxKind::Inline
            | BoxKind::Text(_)
            | BoxKind::LineBreak
            | BoxKind::RowGroup(_)
            | BoxKind::Row
            | BoxKind::Column
            | BoxKind::ColumnGroup => Output::sized(input.known.unwrap_or(Size::ZERO)),
        };
        self.ahead = ahead;
        // A pane that stopped keeps its size: the flow around it goes on.
        (self.progressive, self.stop) = (outer.0, outer.1);
        if pane.is_some() {
            self.partial = outer.2;
        }
        if self.stopped == stopped {
            let cache = &mut self.cache[id.index()];
            if fragmenting && let Some(columns) = &cache.columns {
                cache.kept_columns.retain(|(k, _, _)| *k != key);
                if cache.kept_columns.len() >= CACHE_ENTRIES {
                    cache.kept_columns.remove(0);
                }
                cache.kept_columns.push((
                    key,
                    output.fragment.as_ref().map_or(output.size, |f| f.size),
                    Arc::clone(columns),
                ));
            }
            cache.store(key, has, output.clone(), &mut self.trash);
        }
        output
    }

    /// The content-box size a box whose contents are skipped takes (CSS Contain 2 §4,
    /// `content-visibility`): `contain-intrinsic-width` / `-height` (`auto`: the remembered
    /// size first), `None` per axis for `none` (zero). `None` when its contents show.
    pub(crate) fn skipped(&self, id: BoxId) -> Option<(Option<f32>, Option<f32>)> {
        use bmux_css::properties::keywords::ContentVisibility;
        let b = self.tree.get(id);
        let reset = &b.style.css().reset;
        match reset.content_visibility {
            ContentVisibility::Visible => return None,
            ContentVisibility::Hidden => {}
            ContentVisibility::Auto => {
                if !b
                    .node
                    .is_some_and(|node| self.skips.skipped.contains(&node))
                {
                    return None;
                }
            }
        }
        let remembered = b.node.and_then(|node| self.skips.remembered.get(&node));
        let axis = |value: &bmux_css::properties::values::ContainIntrinsic<f32>,
                    remembered: Option<f32>| {
            if value.auto {
                remembered.or(value.length)
            } else {
                value.length
            }
        };
        Some((
            axis(
                &reset.contain_intrinsic_width,
                remembered.map(|size| size.width),
            ),
            axis(
                &reset.contain_intrinsic_height,
                remembered.map(|size| size.height),
            ),
        ))
    }

    /// Where a scroll container's own flow stops (progressive layout): past twice its
    /// scrollport below its scroll offset, when it is a scroll container whose block size
    /// is known before its content.
    fn pane_stop(&self, id: BoxId, input: &Input) -> Option<f32> {
        let panes = self.panes?;
        let b = self.tree.get(id);
        // Offsets are physical: a pane laid out in a vertical frame (an orthogonal flow's)
        // has its block axis across them.
        if !b.style.is_scroll_container()
            || self.tree.root() == Some(id)
            || self.tree.frame_of(id).is_vertical()
        {
            return None;
        }
        let height = input.known.height?;
        let offset = b
            .node
            .and_then(|node| panes.containers.get(&node))
            .map_or(0.0, |offset| offset.y);
        Some(2.0f32.mul_add(height, offset))
    }

    /// Whether the root's flow stops before the next child at `pos` (progressive layout):
    /// it is past the stop position. Marks the layout partial when it does.
    pub(crate) fn stops_at(&mut self, pos: f32) -> bool {
        if !self.partial && self.progressive && self.stop.is_some_and(|stop| pos > stop) {
            self.partial = true;
            self.stopped += 1;
        }
        self.partial
    }

    /// Whether the width of the box can depend on a height given to it: something that takes
    /// its height from there has a ratio, lays out in the other direction or puts what does
    /// not fit in another column.
    pub fn width_follows_height(&mut self, id: BoxId) -> bool {
        let b = self.tree.get(id);
        ties_width_to_height(b) || self.any_width_below_follows_height(id)
    }

    fn any_width_below_follows_height(&mut self, id: BoxId) -> bool {
        if let Some(known) = self.cache[id.index()].width_below_follows_height {
            return known;
        }
        let tree = self.tree;
        let b = tree.get(id);
        let is_flow = matches!(
            b.kind,
            BoxKind::Block | BoxKind::Inline | BoxKind::Cell | BoxKind::Caption
        );
        let is_so = b.children.iter().any(|&child| {
            let c = tree.get(child);
            (ties_width_to_height(c) && (c.orthogonal.is_some() || takes_height(c, is_flow)))
                || self.any_width_below_follows_height(child)
        });
        self.cache[id.index()].width_below_follows_height = Some(is_so);
        is_so
    }

    /// The content-based intrinsic inline size of a box's border box (ignoring its own
    /// `width` / `min-width` / `max-width`).
    pub fn intrinsic(&mut self, id: BoxId, constraint: Constraint) -> f32 {
        let slot = match constraint {
            Constraint::Min => 0,
            Constraint::Max => 1,
        };
        if let Some(value) = self.cache[id.index()].intrinsic[slot] {
            return value;
        }
        let sizing = std::mem::replace(&mut self.sizing, true);
        if let Some(parallel) = self.parallel.filter(|_| !sizing && !self.ahead) {
            parallel::measure_texts(self, parallel, id);
        }
        let value = self.content_width(id, constraint);
        self.sizing = sizing;
        self.cache[id.index()].intrinsic[slot] = Some(value);
        value
    }

    fn content_width(&mut self, id: BoxId, constraint: Constraint) -> f32 {
        let tree = self.tree;
        let b = tree.get(id);
        match b.kind {
            // Skipped contents (size containment): the contain-intrinsic width.
            _ if self.skipped(id).is_some() => {
                let pb = b.style.padding_border(None).horizontal();
                self.skipped(id).and_then(|(width, _)| width).unwrap_or(0.0) + pb
            }
            _ if b.orthogonal.is_some() => orthogonal::intrinsic_orthogonal(self, id, constraint),
            BoxKind::Block | BoxKind::Cell | BoxKind::Caption => {
                block::intrinsic_block(self, id, constraint)
            }
            BoxKind::Replaced(_) => replaced::intrinsic_replaced(self, id, constraint),
            BoxKind::Flex | BoxKind::Grid | BoxKind::Table => {
                let space = match constraint {
                    Constraint::Min => AvailableSpace::MinContent,
                    Constraint::Max => AvailableSpace::MaxContent,
                };
                let input = Input {
                    known: Size::NONE,
                    parent: Size::NONE,
                    available: Size::new(space, AvailableSpace::MaxContent),
                    mode: Mode::Size,
                    needs: Needs::Width,
                    sizing: Sizing::Content,
                    definite: crate::geom::Size::new(true, true),
                };
                self.layout_box(id, input).size.width
            }
            _ => 0.0,
        }
    }

    /// Resolves an intrinsic size keyword (`min-content`, `max-content`, `fit-content`) for
    /// the inline axis to a border-box size.
    pub fn width_keyword(
        &mut self,
        id: BoxId,
        value: &CssSize<bmux_css::values::length::ComputedLengthPercentage>,
        available: Option<f32>,
        cb_width: Option<f32>,
    ) -> Option<f32> {
        match value {
            CssSize::MinContent => Some(self.intrinsic(id, Constraint::Min)),
            CssSize::MaxContent => Some(self.intrinsic(id, Constraint::Max)),
            CssSize::FitContent(limit) => {
                let min = self.intrinsic(id, Constraint::Min);
                let max = self.intrinsic(id, Constraint::Max);
                let limit = limit
                    .as_ref()
                    .and_then(|lp| crate::style::resolve_lp(lp, cb_width))
                    .map(|v| {
                        let style = &self.tree.get(id).style;
                        if style.is_border_box() {
                            v
                        } else {
                            v + style.padding_border(cb_width).horizontal()
                        }
                    })
                    .or(available);
                Some(limit.map_or(max, |limit| max.min(min.max(limit))))
            }
            _ => None,
        }
    }

    /// The box's own sizes (border box), with `known` sizes applied, intrinsic keywords
    /// resolved for widths, and the aspect ratio transferring a definite size.
    pub fn own_sizes(&mut self, id: BoxId, input: &Input) -> OwnSizes {
        let tree = self.tree;
        let style = &tree.get(id).style;
        if input.sizing == Sizing::Content {
            return OwnSizes {
                preferred: input.known,
                min: Size::NONE,
                max: Size::NONE,
            };
        }
        let cb = input.parent;
        let mut preferred = style.preferred_size(cb);
        let mut min = style.min_size(cb);
        let mut max = style.max_size(cb);
        let available = input.available.width.definite();
        let reset = &style.reset;
        if preferred.width.is_none() {
            preferred.width = self.width_keyword(id, &reset.width, available, cb.width);
        }
        if min.width.is_none() {
            min.width = self.width_keyword(id, &reset.min_width, available, cb.width);
        }
        if max.width.is_none() {
            max.width = self.width_keyword(id, &reset.max_width, available, cb.width);
        }
        // `stretch` fills the containing block (less margins).
        let margins = style.margin_or_zero(cb.width);
        if matches!(reset.width, CssSize::Stretch) && preferred.width.is_none() {
            let space = available.or(cb.width);
            preferred.width = space.map(|w| {
                let w = (w - margins.horizontal()).max(0.0);
                if style.is_border_box() {
                    w
                } else {
                    w.max(style.padding_border(cb.width).horizontal())
                }
            });
        }
        if matches!(reset.height, CssSize::Stretch) && preferred.height.is_none() {
            preferred.height = cb
                .height
                .map(|h| (h - margins.vertical()).max(style.padding_border(cb.width).vertical()));
        }
        // Heights in a size keyword behave as auto (block sizes are content based).
        if let Some(ratio) = style.ratio() {
            let pb = style.padding_border(cb.width).sums();
            let to_content = |v: f32, axis_pb: f32| {
                if style.is_border_box() {
                    v
                } else {
                    v - axis_pb
                }
            };
            let from_content = |v: f32, axis_pb: f32| {
                if style.is_border_box() {
                    v
                } else {
                    v + axis_pb
                }
            };
            match (
                preferred.width.or(input.known.width),
                preferred.height.or(input.known.height),
            ) {
                (Some(w), None) => {
                    let h = from_content(to_content(w, pb.width) / ratio, pb.height);
                    preferred.height = Some(clamp_opt(h, min.height, max.height));
                }
                (None, Some(h)) => {
                    let w = from_content(to_content(h, pb.height) * ratio, pb.width);
                    preferred.width = Some(clamp_opt(w, min.width, max.width));
                }
                _ => {}
            }
        }
        let preferred = input.known.or(preferred);
        OwnSizes {
            preferred,
            min,
            max,
        }
    }

    /// The border-box width of an independent box whose parent did not fix it: its own
    /// width, else fit-content against the available space.
    pub fn resolve_inline_size(&mut self, id: BoxId, input: &Input, own: &OwnSizes) -> f32 {
        if let Some(width) = input.known.width {
            return width;
        }
        let tree = self.tree;
        let style = &tree.get(id).style;
        let pb = style.padding_border(input.parent.width).horizontal();
        if let Some(width) = own.preferred.width {
            return clamp_opt(width, own.min.width, own.max.width).max(pb);
        }
        let margins = style.margin_or_zero(input.parent.width).horizontal();
        let width = match input.available.width {
            AvailableSpace::MinContent => self.intrinsic(id, Constraint::Min),
            AvailableSpace::MaxContent => self.intrinsic(id, Constraint::Max),
            AvailableSpace::Definite(available) => {
                let min = self.intrinsic(id, Constraint::Min);
                let max = self.intrinsic(id, Constraint::Max);
                max.min(min.max(available - margins))
            }
        };
        clamp_opt(width, own.min.width, own.max.width).max(pb)
    }

    /// The outer (margin-box) inline-size contribution of a box to its parent's intrinsic
    /// size (CSS Sizing 3 §5.2).
    pub fn contribution(&mut self, id: BoxId, constraint: Constraint) -> f32 {
        let tree = self.tree;
        let b = tree.get(id);
        let style = &b.style;
        let pb = style.padding_border(None).horizontal();
        let margins = style.margin_or_zero(None).horizontal();
        let input = Input::size(
            Size::NONE,
            Size::NONE,
            Size::new(
                match constraint {
                    Constraint::Min => AvailableSpace::MinContent,
                    Constraint::Max => AvailableSpace::MaxContent,
                },
                AvailableSpace::MaxContent,
            ),
        );
        let own = self.own_sizes(id, &input);
        let size = own
            .preferred
            .width
            .unwrap_or_else(|| self.intrinsic(id, constraint));
        clamp_opt(size, own.min.width, own.max.width).max(pb) + margins
    }
}

/// Whether the width of the box depends on its height or on the height there is for it.
fn ties_width_to_height(b: &LayoutBox) -> bool {
    let reset = &b.style.reset;
    let is_column = matches!(
        reset.flex_direction,
        FlexDirection::Column | FlexDirection::ColumnReverse
    );
    b.orthogonal.is_some()
        || matches!(b.kind, BoxKind::Replaced(_))
        || b.style.ratio().is_some()
        || (matches!(b.kind, BoxKind::Flex) && is_column && reset.flex_wrap.is_multi_line())
}

/// Whether the box's height comes from the box around it, which is one with a block or an
/// inline flow or another (that can stretch it).
fn takes_height(b: &LayoutBox, is_in_flow: bool) -> bool {
    let reset = &b.style.reset;
    let is_relative = |size: &CssSize<ComputedLengthPercentage>| match size {
        CssSize::LengthPercentage(lp) => resolve_lp(lp, None).is_none(),
        CssSize::Stretch => true,
        _ => false,
    };
    let is_auto = b.style.preferred_size(Size::NONE).height.is_none();
    (is_auto && !is_in_flow)
        || [&reset.height, &reset.min_height, &reset.max_height]
            .into_iter()
            .any(is_relative)
}

/// Applies an aspect ratio to a border-box size pair.
pub fn apply_ratio(
    size: Size<Option<f32>>,
    ratio: Option<f32>,
    pb: Size,
    border_box: bool,
) -> Size<Option<f32>> {
    let Some(ratio) = ratio else {
        return size;
    };
    let (pw, ph) = if border_box {
        (0.0, 0.0)
    } else {
        (pb.width, pb.height)
    };
    match (size.width, size.height) {
        (Some(w), None) => Size::new(Some(w), Some((w - pw) / ratio + ph)),
        (None, Some(h)) => Size::new(Some((h - ph).mul_add(ratio, pw)), Some(h)),
        _ => size,
    }
}

/// A child's first baseline for alignment: scroll containers synthesize one within the box.
pub fn child_first_baseline(baseline: Option<f32>, height: f32, scroll_y: bool) -> Option<f32> {
    if scroll_y {
        Some(baseline.unwrap_or(height).min(height).max(0.0))
    } else {
        baseline
    }
}

/// Whether box `id` is a multi-column container.
pub fn is_multicol(tree: &BoxTree, id: BoxId) -> bool {
    let b = tree.get(id);
    matches!(b.kind, BoxKind::Block)
        && (b.style.reset.column_count.is_some() || b.style.reset.column_width.is_some())
}

/// The box tree with the column content its layout kept ([`BoxCache::columns`]), as
/// fragmentation reads it.
pub struct Kept<'a> {
    /// The boxes.
    pub tree: &'a BoxTree,
    /// Their caches.
    pub cache: &'a [BoxCache],
    /// The plans made of them.
    pub plans: crate::fragmentation::PlanMemo,
    /// The long child lists of the content, when it is kept as long.
    pub lists: Option<&'a crate::fragmentation::LongLists>,
}

impl crate::fragmentation::BreakInfo for Kept<'_> {
    fn plans(&self) -> Option<&crate::fragmentation::PlanMemo> {
        Some(&self.plans)
    }

    fn long_lists(&self) -> Option<&crate::fragmentation::LongLists> {
        self.lists
    }

    fn breaks(&self, id: BoxId) -> crate::fragmentation::BoxBreaks {
        crate::fragmentation::BreakInfo::breaks(self.tree, id)
    }

    fn marks(&self, id: BoxId) -> crate::fragmentation::Marks {
        crate::fragmentation::BreakInfo::marks(self.tree, id)
    }

    fn repeats_below(&self) -> f32 {
        crate::fragmentation::BreakInfo::repeats_below(self.tree)
    }

    /// The column content kept with the output of `fragment`'s size (the layout of a
    /// fragment replayed from a flow record may not be the box's latest).
    fn column_flow(&self, fragment: &Fragment) -> Option<&crate::fragmentation::ColumnFlow> {
        let cache = self.cache.get(fragment.box_id?.index())?;
        if cache.kept_columns.is_empty() {
            return cache.columns.as_deref();
        }
        cache
            .kept_columns
            .iter()
            .rev()
            .find(|(_, size, _)| *size == fragment.size)
            .map(|(_, _, columns)| &**columns)
    }
}
