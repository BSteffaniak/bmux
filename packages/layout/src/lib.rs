//! An owned CSS layout engine.
//!
//! `bmux_layout` turns a styled document tree into positioned fragments in CSS px:
//!
//! * [`input`]: the [`input::LayoutSource`] trait hosts implement (elements with
//!   [`bmux_css`] computed values, text, replaced elements, generated content).
//! * [`boxtree`]: box tree generation per CSS Display 3 (anonymous boxes, `display: contents`,
//!   block-in-inline splitting, list markers, table fixup).
//! * Formatting contexts: block (margin collapsing, floats, clearance), inline (line
//!   breaking through the [`text::TextMeasurer`] boundary, `vertical-align`, `text-align`),
//!   flexbox, grid, tables, absolute / fixed / relative / sticky positioning, replaced
//!   elements and intrinsic sizing.
//! * [`fragment`] and [`tree`]: the fragment tree, stacking contexts, geometry queries
//!   (`getBoundingClientRect`, client / offset / scroll metrics) and hit testing.
//! * [`snap`]: snapping fragments to a terminal cell grid.
//!
//! [`LayoutTree`] owns the box tree and a per-box layout cache, so style or text changes
//! relayout only the affected formatting contexts.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod boxtree;
mod engine;
pub mod fragment;
pub mod fragmentation;
pub mod geom;
pub mod index;
pub mod input;
pub mod markup;
pub mod probe;
pub mod simple;
pub mod snap;
pub mod style;
pub mod text;
#[cfg(feature = "text")]
pub mod text_engine;
pub mod tree;
mod writing;

use std::sync::Arc;

use bmux_css::properties::ComputedValues;

use crate::boxtree::{BoxId, BoxKind, BoxTree};
use crate::engine::{BoxCache, Engine, Input, Mode, Sizing, positioned};
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Point, Rect, Sides, Size, clamp_opt};
use crate::input::{LayoutSource, NodeKey, PseudoKind};
use crate::style::StyleExt;
use crate::text::TextMeasurer;
use crate::tree::{FragmentTree, ScrollState};

/// Engine configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutConfig {
    /// Width reserved by `overflow: scroll` scrollbars, in px (0 for overlay scrollbars and
    /// terminals).
    pub scrollbar_width: f32,
    /// How block containers with many children group them (see [`FlowGroups`]).
    pub flow_groups: FlowGroups,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            scrollbar_width: 0.0,
            flow_groups: FlowGroups::default(),
        }
    }
}

/// Grouping of the in-flow children of wide block containers into
/// [`FragmentKind::Group`](fragment::FragmentKind::Group) fragments.
///
/// A block container with at least `min_children` children lays them out in runs of about
/// `size` children (run boundaries follow the children's box ids, so inserting or removing
/// a child changes only its run), and those runs in runs of about `size` runs, over a few
/// levels (enough that a top-level run holds about 65 536 children): each run is laid out,
/// cached and replayed as one unit and becomes one group fragment (holding its children or
/// its runs' groups), so a change inside a container of `n` children costs about
/// `levels * size` replays instead of `n`. Grouping never changes where anything is laid
/// out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowGroups {
    /// The fewest children a container groups (`usize::MAX`: never).
    pub min_children: usize,
    /// The average number of children in a group (at least 1).
    pub size: usize,
}

impl FlowGroups {
    /// No grouping.
    pub const NEVER: Self = Self {
        min_children: usize::MAX,
        size: 64,
    };
}

impl Default for FlowGroups {
    fn default() -> Self {
        Self {
            min_children: 256,
            size: 16,
        }
    }
}

/// Runs independent layout work on other threads ([`LayoutTree::set_parallel`]).
///
/// Layout itself starts no threads: a host hands it a pool (its own, a thread per job,
/// whatever it runs on), or none to stay on the calling thread (a simulator's
/// deterministic schedule, for one).
pub trait LayoutPool: Send + Sync {
    /// How many jobs the pool runs at once (layout splits its work into that many).
    fn threads(&self) -> usize;

    /// Runs every job, returning once all have finished.
    fn run<'a>(&self, jobs: Vec<Box<dyn FnOnce() + Send + 'a>>);
}

/// Parallel layout: the pool, and how much work makes using it worthwhile.
///
/// The lines of block containers whose width is known ahead are broken on the pool
/// before the sequential layout, which then finds them cached. The result is the same as
/// laying out on one thread.
#[derive(Clone)]
pub struct Parallel {
    /// The pool.
    pub pool: Arc<dyn LayoutPool>,
    /// The fewest inline formatting contexts to lay out ahead before the pool is used
    /// (fewer lay out on the calling thread).
    pub min_jobs: usize,
}

impl std::fmt::Debug for Parallel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Parallel")
            .field("threads", &self.pool.threads())
            .field("min_jobs", &self.min_jobs)
            .finish()
    }
}

/// Skipped `content-visibility: auto` contents ([`LayoutTree::set_skipped_contents`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContentSkips {
    /// The elements whose contents are skipped.
    pub skipped: std::collections::BTreeSet<NodeKey>,
    /// Remembered content-box sizes (CSS px) by element: the last sizes they took with
    /// their contents laid out.
    pub remembered: std::collections::BTreeMap<NodeKey, Size>,
}

/// Counters from the last layout passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutStats {
    /// Boxes laid out (cache misses).
    pub layouts: usize,
    /// Layout cache hits.
    pub cache_hits: usize,
    /// Planning the columns of multi-column containers nested in others, or on pages.
    pub columns: ColumnWork,
}

/// Work done planning nested multi-column containers ([`fragmentation::PlanMemo`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ColumnWork {
    /// What all the containers holding others took together.
    pub total: fragmentation::PlanWork,
    /// The most steps one of them took.
    pub most_steps: usize,
}

impl ColumnWork {
    /// No work.
    pub const NONE: Self = Self {
        total: fragmentation::PlanWork {
            plans: 0,
            steps: 0,
            fallbacks: 0,
        },
        most_steps: 0,
    };

    /// Adds one container's `work`.
    fn add(&mut self, work: fragmentation::PlanWork) {
        self.total.plans += work.plans;
        self.total.steps += work.steps;
        self.total.fallbacks += work.fallbacks;
        self.most_steps = self.most_steps.max(work.steps);
    }
}

/// The viewport (initial containing block). Axes may be intrinsic: a `MaxContent` width
/// lays the root out at its max-content width.
pub type Viewport = Size<AvailableSpace>;

/// How a style change affects layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StyleChange {
    /// Nothing layout-relevant changed (paint only).
    Paint,
    /// Box geometry may change; the box and its ancestors were invalidated.
    Layout,
    /// Box generation changed; the box tree must be rebuilt from the source.
    Rebuild,
}

/// Layouts the trash ([`LayoutTree::collect_garbage`]) is kept for at most.
const TRASH_LAYOUTS: u32 = 3;

/// The layout state of one document.
#[derive(Debug, Clone, Default)]
pub struct LayoutTree {
    boxes: BoxTree,
    cache: Vec<BoxCache>,
    config: LayoutConfig,
    stats: LayoutStats,
    /// The share of the planning steps multi-column containers were laid out with, once one
    /// needed to know it (`Engine::plan_share`).
    plan_share: Option<usize>,
    needs_rebuild: bool,
    /// Nodes whose style changed since the last layout (their fragments' style data is
    /// read again by [`LayoutTree::layout_into`] even when layout keeps them).
    restyled: Vec<NodeKey>,
    /// Where the root's block flow stops ([`Self::set_progressive_stop`]).
    stop: Option<f32>,
    /// Scroll offsets for scroll containers' own progressive flows
    /// ([`Self::set_progressive_panes`]).
    panes: Option<ScrollState>,
    /// `content-visibility: auto` boxes whose contents are skipped
    /// ([`Self::set_skipped_contents`]).
    skips: ContentSkips,
    /// Whether the latest layout stopped there.
    partial: bool,
    /// The pool parallel layout runs on ([`Self::set_parallel`]).
    parallel: Option<Parallel>,
    /// Results layouts replaced, dropped by [`Self::collect_garbage`].
    trash: engine::Trash,
    /// Layouts since the trash was last emptied.
    trash_age: u32,
}

impl LayoutTree {
    /// Builds the box tree for a source document.
    #[must_use]
    pub fn new<S: LayoutSource + ?Sized>(source: &S) -> Self {
        Self::with_config(source, LayoutConfig::default())
    }

    /// Builds the box tree with a configuration.
    #[must_use]
    pub fn with_config<S: LayoutSource + ?Sized>(source: &S, config: LayoutConfig) -> Self {
        let boxes = BoxTree::build(source);
        let cache = vec![BoxCache::default(); boxes.len()];
        Self {
            boxes,
            cache,
            config,
            stats: LayoutStats::default(),
            plan_share: None,
            needs_rebuild: false,
            restyled: Vec::new(),
            stop: None,
            panes: None,
            skips: ContentSkips::default(),
            partial: false,
            parallel: None,
            trash: engine::Trash::default(),
            trash_age: 0,
        }
    }

    /// Progressive layout: lay the root's block flow out only until it reaches block
    /// position `stop` (CSS px from the top of the root's content), or wholly (`None`).
    /// Content up to there is exact; [`Self::partial`] says whether the layout stopped, and
    /// a later layout without a stop (or one further down) lays out the rest, replaying
    /// what it already did. Only the root's own flow stops (not inside flex, grid, table or
    /// any other formatting context), and stopped outputs are not cached.
    pub const fn set_progressive_stop(&mut self, stop: Option<f32>) {
        self.stop = stop;
    }

    /// Progressive layout inside scroll containers: a scroll container whose block size is
    /// known before its content (a flex item's, say) lays its own content out only until
    /// twice its scrollport below its offset in `scroll`, or wholly (`None`). Like
    /// [`Self::set_progressive_stop`], what shows is exact and [`Self::partial`] says
    /// whether to lay out again.
    pub fn set_progressive_panes(&mut self, scroll: Option<ScrollState>) {
        self.panes = scroll;
    }

    /// Lays out on `parallel`'s pool where that pays off, or on the calling thread alone
    /// (`None`, the default). Layouts come out the same either way.
    pub fn set_parallel(&mut self, parallel: Option<Parallel>) {
        self.parallel = parallel;
    }

    /// The `content-visibility: auto` elements whose contents are skipped (not relevant to
    /// the user: off screen and not focused), and the remembered content-box sizes of such
    /// elements (`contain-intrinsic-size: auto …` uses them). Elements whose state changed
    /// lay out again. `content-visibility: hidden` always skips.
    pub fn set_skipped_contents(&mut self, skips: ContentSkips) {
        let changed: Vec<NodeKey> = skips
            .skipped
            .symmetric_difference(&self.skips.skipped)
            .copied()
            .collect();
        self.skips = skips;
        for node in changed {
            self.mark_dirty(node);
        }
    }

    /// Drop what layouts replaced (old cached layouts and flow records): layouts keep it
    /// for the host to drop when idle, since freeing a subtree costs about what building it
    /// did. Layouts drop it themselves after a few layouts without this.
    pub fn collect_garbage(&mut self) {
        self.trash = engine::Trash::default();
        self.trash_age = 0;
    }

    /// How many replaced layout results wait for [`Self::collect_garbage`].
    #[must_use]
    pub const fn garbage(&self) -> usize {
        self.trash.len()
    }

    /// The skipped contents last set ([`Self::set_skipped_contents`]).
    #[must_use]
    pub const fn skipped_contents(&self) -> &ContentSkips {
        &self.skips
    }

    /// Whether the latest layout stopped at the progressive stop (the document goes on).
    #[must_use]
    pub const fn partial(&self) -> bool {
        self.partial
    }

    /// Rebuilds the box tree (dropping all cached layout).
    pub fn rebuild<S: LayoutSource + ?Sized>(&mut self, source: &S) {
        self.boxes = BoxTree::build(source);
        self.cache = vec![BoxCache::default(); self.boxes.len()];
        self.needs_rebuild = false;
    }

    /// Rebuilds the boxes of the subtrees that hold `changed` nodes: nodes whose own boxes,
    /// or whose children's, may no longer match the source (inserted or removed children,
    /// a changed `display`, generated content appearing). Each is rebuilt from its nearest
    /// ancestor whose box does not depend on its contents, keeping the rest of the tree
    /// and its cached layout (the rebuilt boxes and their ancestors relay out). Within a
    /// rebuilt subtree, the boxes of elements that are neither changed nor ancestors of a
    /// changed node are kept with their subtrees: a node whose own box changed (a new
    /// `display`, replaced content) must be in `changed` itself, besides its parent.
    ///
    /// Pass every node [`LayoutTree::update_style`] or [`LayoutTree::update_text`] reported
    /// as needing a rebuild (for a style change, its parent): a successful call clears
    /// [`LayoutTree::needs_rebuild`].
    ///
    /// Returns `false` without changing the layout when a subtree cannot be rebuilt alone
    /// (the change reaches the root, the source has no parent links, an orthogonal box or a
    /// `writing-mode` changed): call [`LayoutTree::rebuild`] then. Unused boxes pile up until
    /// a full rebuild, which this does itself once they outnumber the rest.
    pub fn rebuild_subtrees<S: LayoutSource + ?Sized>(
        &mut self,
        source: &S,
        changed: &[NodeKey],
    ) -> bool {
        let Some(roots) = self.boxes.subtree_roots(source, changed) else {
            return false;
        };
        // Elements outside the changed nodes' ancestry keep their boxes.
        let mut blocked = std::collections::BTreeSet::new();
        for &node in changed {
            let mut current = Some(node);
            while let Some(n) = current {
                if !blocked.insert(n) {
                    break;
                }
                current = source.parent(n);
            }
        }
        for root in roots {
            let Some(garbage) = self.boxes.rebuild_subtree(source, root, &blocked) else {
                self.rebuild(source);
                return true;
            };
            self.cache.resize_with(self.boxes.len(), BoxCache::default);
            for id in garbage {
                self.cache[id.index()] = BoxCache::default();
            }
            // Its children changed in ways its child log does not say.
            self.cache[root.index()].child_log.forget();
            self.invalidate(root);
        }
        if self.boxes.garbage() * 2 > self.boxes.len() {
            self.rebuild(source);
        }
        // The changed nodes cover what `update_style` / `update_text` flagged.
        self.needs_rebuild = false;
        true
    }

    /// Applies child list changes of `parent` (`inserted` nodes now among its children in
    /// `source`, `removed` ones no longer) to its boxes in place when they are simple (see
    /// the crate README, "Wide containers": elements with one block-level or out-of-flow box
    /// each, in a block container with block-level children), touching only the changed
    /// children, so inserting into a parent with many children costs what the insertion
    /// does. Returns `false` when it could not (nothing changed: rebuild `parent`'s
    /// subtree with [`LayoutTree::rebuild_subtrees`] instead).
    pub fn splice_children<S: LayoutSource + ?Sized>(
        &mut self,
        source: &S,
        parent: NodeKey,
        inserted: &[NodeKey],
        removed: &[NodeKey],
    ) -> bool {
        let &[id] = self.boxes.boxes_of(parent) else {
            return false;
        };
        let Some(spliced) = self.boxes.splice_children(source, id, inserted, removed) else {
            return false;
        };
        self.cache.resize_with(self.boxes.len(), BoxCache::default);
        // Runs of children are known by their ends: removals inside must be noted.
        for &gone in &spliced.removed {
            self.cache[id.index()].child_log.note_removed(gone);
        }
        let added = spliced.added;
        for dead in spliced.garbage {
            self.cache[dead.index()] = BoxCache::default();
        }
        let none = std::collections::BTreeSet::new();
        for &new in &added {
            // Map the new boxes into their frame (and split orthogonal flows among them).
            self.boxes.prepare_subtree(new, &none);
            self.invalidate(new);
        }
        self.cache.resize_with(self.boxes.len(), BoxCache::default);
        self.invalidate(id);
        if self.boxes.garbage() * 2 > self.boxes.len() {
            self.rebuild(source);
        }
        true
    }

    /// Whether [`Self::splice_children`] may take child list changes of `parent` (a block
    /// container whose children are block-level).
    #[must_use]
    pub fn can_splice(&self, parent: NodeKey) -> bool {
        let &[id] = self.boxes.boxes_of(parent) else {
            return false;
        };
        let b = self.boxes.get(id);
        b.kind == BoxKind::Block
            && !b.inline_content
            && b.pseudo.is_none()
            && b.parent.is_some()
            && b.depth < boxtree::MAX_DEPTH
    }

    /// Whether a structural change requires [`LayoutTree::rebuild`].
    #[must_use]
    pub const fn needs_rebuild(&self) -> bool {
        self.needs_rebuild
    }

    /// The box tree.
    #[must_use]
    pub const fn box_tree(&self) -> &BoxTree {
        &self.boxes
    }

    /// The configuration.
    #[must_use]
    pub const fn config(&self) -> &LayoutConfig {
        &self.config
    }

    /// Counters accumulated since the last [`LayoutTree::reset_stats`].
    #[must_use]
    pub const fn stats(&self) -> LayoutStats {
        self.stats
    }

    /// Resets the counters.
    pub const fn reset_stats(&mut self) {
        self.stats = LayoutStats {
            layouts: 0,
            cache_hits: 0,
            columns: ColumnWork::NONE,
        };
    }

    /// Invalidates the cached layout of a box and every ancestor.
    fn invalidate(&mut self, id: BoxId) {
        let mut current = Some(id);
        while let Some(box_id) = current {
            if let Some(cache) = self.cache.get_mut(box_id.index()) {
                cache.clear();
            }
            current = self.boxes.get(box_id).parent;
            if let Some(parent) = current
                && let Some(cache) = self.cache.get_mut(parent.index())
            {
                cache.child_log.note(box_id);
            }
        }
    }

    /// Marks a node's boxes (and their ancestors) as needing layout.
    pub fn mark_dirty(&mut self, node: NodeKey) {
        let ids = self.boxes.boxes_of(node).to_vec();
        for id in ids {
            self.invalidate(id);
        }
    }

    /// Applies a new computed style to a node. Changes that keep the box structure update
    /// the boxes in place and invalidate only them and their ancestors (and, for inherited
    /// properties, their descendants); others flag a rebuild.
    pub fn update_style(&mut self, node: NodeKey, style: &ComputedValues) -> StyleChange {
        let ids = self.boxes.boxes_of(node).to_vec();
        if ids.is_empty() {
            self.needs_rebuild = true;
            return StyleChange::Rebuild;
        }
        let viewport = self.boxes.viewport_overflow();
        if viewport.candidates.iter().any(|&(candidate, x, y)| {
            candidate == node && (x, y) != (style.reset.overflow_x, style.reset.overflow_y)
        }) {
            // The overflow propagated to the viewport may change.
            self.needs_rebuild = true;
            return StyleChange::Rebuild;
        }
        let propagated = viewport.source == Some(node);
        let mut style = std::borrow::Cow::Borrowed(style);
        if propagated {
            boxtree::set_visible(style.to_mut());
        }
        let first = self.boxes.get(ids[0]);
        if first.pseudo == Some(PseudoKind::Marker)
            && first.kind == BoxKind::Block
            && style.reset.display != first.style.reset.display
        {
            // An outside marker is laid out as a block next to the first line: compare
            // (and keep) that used display.
            Arc::make_mut(&mut style.to_mut().reset).display = first.style.reset.display;
        }
        // Styles are stored mapped to the frame each box lays out in.
        let frame = self.boxes.frame_of(ids[0]);
        if frame.is_vertical() {
            style = std::borrow::Cow::Owned(writing::logical_style(&style, frame));
        }
        let style = &*style;
        let old = self.boxes.get(ids[0]).style.clone();
        // A box that starts or stops holding positioned boxes changes the frame they lay
        // out in, where frames are mapped.
        let change = if self.boxes.maps_frames()
            && boxtree::positions_fixed(&old) != boxtree::positions_fixed(style)
        {
            StyleChange::Rebuild
        } else {
            classify_change(&old, style)
        };
        self.restyled.push(node);
        match change {
            StyleChange::Rebuild => {
                self.needs_rebuild = true;
            }
            StyleChange::Layout | StyleChange::Paint => {
                for &id in &ids {
                    let display = self.boxes.get(id).style.reset.display;
                    let mut new_style = style.clone();
                    if new_style.reset.display != display {
                        // Keep the used (blockified) display of the box.
                        Arc::make_mut(&mut new_style.reset).display = display;
                    }
                    let contents = self
                        .boxes
                        .get(id)
                        .orthogonal
                        .map(|o| (self.boxes.get(id).children[0], o.inner));
                    self.boxes.get_mut(id).style = new_style;
                    // An orthogonal box's contents take its formatting in their own frame.
                    if let Some((inner, mode)) = contents {
                        // (Its formatting properties are not mapped between frames.)
                        let mut inner_style = boxtree::contents_style(style);
                        if mode.is_vertical() {
                            inner_style = writing::logical_style(&inner_style, mode);
                        }
                        self.boxes.get_mut(inner).style = inner_style;
                        self.invalidate(inner);
                    }
                    if change == StyleChange::Layout {
                        self.invalidate(id);
                        if !Arc::ptr_eq(&old.inherited, &style.inherited) {
                            self.propagate_inherited(id, style);
                        }
                    }
                }
            }
        }
        change
    }

    /// Text boxes and anonymous boxes take inherited values from their parent.
    fn propagate_inherited(&mut self, id: BoxId, style: &ComputedValues) {
        let children = self.boxes.get(id).children.clone();
        for child in children {
            let b = self.boxes.get(child);
            if b.node.is_some() && !matches!(b.kind, BoxKind::Text(_)) {
                continue;
            }
            let mut child_style = b.style.clone();
            child_style.inherited = style.inherited.clone();
            self.boxes.get_mut(child).style = child_style;
            self.invalidate(child);
            self.propagate_inherited(child, style);
        }
    }

    /// Replaces the text of a text node.
    pub fn update_text(&mut self, node: NodeKey, text: &str) {
        let ids = self.boxes.boxes_of(node).to_vec();
        if ids.is_empty()
            || ids
                .iter()
                .any(|&id| !self.boxes.keeps_boxes_for_text(id, text))
        {
            self.needs_rebuild = true;
            return;
        }
        for id in ids {
            if let BoxKind::Text(current) = &mut self.boxes.get_mut(id).kind {
                *current = Arc::from(text);
            }
            self.invalidate(id);
        }
    }

    /// Lays out the document and returns its fragment tree.
    pub fn layout(&mut self, viewport: Viewport, measurer: &dyn TextMeasurer) -> FragmentTree {
        self.layout_with_scroll(viewport, measurer, &ScrollState::default())
    }

    /// Lays out the document with scroll offsets (for sticky positioning and client
    /// coordinates).
    pub fn layout_with_scroll(
        &mut self,
        viewport: Viewport,
        measurer: &dyn TextMeasurer,
        scroll: &ScrollState,
    ) -> FragmentTree {
        let document = {
            let _stage = probe::stage(probe::Stage::Layout);
            self.layout_document(viewport, measurer)
        };
        self.restyled.clear();
        let _stage = probe::stage(probe::Stage::FragmentTree);
        FragmentTree::new(&document, &self.boxes, viewport, scroll)
    }

    /// Lays out the document again into `tree` (a tree from an earlier layout of this
    /// document): fragments the layout kept keep their indices, so `tree` changes in
    /// proportion to what the layout changed ([`FragmentTree::take_changes`] lists it).
    pub fn layout_into(
        &mut self,
        viewport: Viewport,
        measurer: &dyn TextMeasurer,
        scroll: &ScrollState,
        tree: &mut FragmentTree,
    ) {
        let document = {
            let _stage = probe::stage(probe::Stage::Layout);
            self.layout_document(viewport, measurer)
        };
        let restyled = std::mem::take(&mut self.restyled);
        let _stage = probe::stage(probe::Stage::FragmentTree);
        tree.update(&document, &self.boxes, viewport, scroll, &restyled);
    }

    /// Lays the document out for paged media on pages of one `page` size (CSS px) without
    /// margins; see [`Self::paginate_with`]. Returns each page's fragment.
    pub fn paginate(&mut self, page: Size, measurer: &dyn TextMeasurer) -> Vec<Arc<Fragment>> {
        self.paginate_with(measurer, &mut |_| PageSpec {
            size: page,
            margins: Sides::ZERO,
        })
        .into_iter()
        .map(|page| page.fragment)
        .collect()
    }

    /// Lays the document out for paged media (printing, page previews).
    ///
    /// `spec` gives each page's box and margins (from `@page` rules, say) for what is known
    /// about it when it starts: its index, the named page of the content starting on it, its
    /// side, and whether it is a blank page a forced `left` / `right` break inserted. The
    /// first page's area (the box less its margins) is the initial containing block and sets
    /// the inline size of every page; each page's area sets how much content it holds. The
    /// content is fragmented along its block axis (`fragmentation`); each page comes back
    /// as a fragment of its box (physical) holding the document's piece in its area.
    pub fn paginate_with(
        &mut self,
        measurer: &dyn TextMeasurer,
        spec: &mut dyn FnMut(&PageRequest<'_>) -> PageSpec,
    ) -> Vec<Page> {
        let pages = self.pages_with(measurer, spec);
        self.boxes.repeats_below = None;
        pages
    }

    /// [`Self::paginate_with`], leaving `BoxTree::repeats_below` set.
    #[allow(clippy::too_many_lines)]
    fn pages_with(
        &mut self,
        measurer: &dyn TextMeasurer,
        spec: &mut dyn FnMut(&PageRequest<'_>) -> PageSpec,
    ) -> Vec<Page> {
        // Laying out (`paged_flow`) is its own stage inside.
        let _stage = probe::stage(probe::Stage::Fragmentation);
        let mode = self.boxes.writing_mode();
        let rtl = self
            .boxes
            .root()
            .is_some_and(|root| self.boxes.get(root).style.is_rtl());
        let left_page = |index: usize| (index % 2 == 1) != rtl;
        let logical = |size: Size| {
            if mode.is_vertical() {
                Size::new(size.height, size.width)
            } else {
                size
            }
        };
        // The first page: its area is the initial containing block.
        let first = spec(&PageRequest {
            index: 0,
            name: None,
            left: left_page(0),
            blank: false,
        });
        // The headers and footers of tables repeat when they fit in a quarter of a page: of
        // the lower one of a left and a right page.
        let repeats_below = |one: &PageSpec, next: &PageSpec| {
            let height = |spec: &PageSpec| logical(spec.area()).height;
            Some(height(one).min(height(next)) / 4.0)
        };
        let second = spec(&PageRequest {
            index: 1,
            name: None,
            left: left_page(1),
            blank: false,
        });
        self.boxes.repeats_below = repeats_below(&first, &second);
        let mut flow = self.paged_flow(first.area(), measurer, None, None);
        // What planning nested multi-column containers may take, for all the pages.
        let mut budget = fragmentation::PlanBudget {
            most: engine::multicol::PAGE_STEPS,
            outermost: 1,
            ..fragmentation::PlanBudget::NONE
        };
        let mut pages = Vec::new();
        // Where the next page's part of the content starts, and where its content's top is.
        let (mut start, mut from) = (0.0, 0.0);
        // Content lagging behind the previous page's break (parallel flows).
        let mut carry = fragmentation::Carry::NONE;
        let mut forced = None;
        // Where the content was last laid out again for a page of another inline size.
        let mut relaid = None;
        // The text it goes on from there. (What was shown stays shown: laid out without it,
        // the content no longer says so.)
        let mut resumed = fragmentation::Resumed::default();
        // How many pages ended where they started, and what lagged behind the last one of
        // them that was a power of two: what lags changes on each, and coming back to it
        // means they go round in circles.
        let mut stays = 0_usize;
        let mut circle: Option<fragmentation::Carry> = None;
        // What the previous page could not break goes on over the next ones.
        let mut hang = Hang::default();
        // Between where the widest of the pages shows something in the inline direction:
        // what is off the side of a narrow one may show on the next.
        let mut paper = across(&first, mode);
        loop {
            let name = flow.name_at(from);
            let index = pages.len();
            // A forced break onto the other side leaves a blank page.
            let wants_left = forced.and_then(|forced| forced_side(forced, rtl));
            if wants_left.is_some_and(|left| left != left_page(index)) {
                let request = PageRequest {
                    index,
                    name: name.as_deref(),
                    left: left_page(index),
                    blank: true,
                };
                let spec = spec(&request);
                let sheet = Fragment::new(FragmentKind::Box, logical(spec.area()));
                pages.push(page_of(
                    &request,
                    spec,
                    &sheet,
                    mode,
                    &Cut::default(),
                    &hang.reaches,
                ));
                continue;
            }
            let request = PageRequest {
                index,
                name: name.as_deref(),
                left: left_page(index),
                blank: false,
            };
            let on = if index == 0 { first } else { spec(&request) };
            let page_area = logical(on.area());
            let after = spec(&PageRequest {
                index: index + 1,
                left: left_page(index + 1),
                ..request
            });
            for spec in [&on, &after] {
                let (start, end) = across(spec, mode);
                paper = (paper.0.min(start), paper.1.max(end));
            }
            // A page of another inline size lays the content out again at it, and goes on
            // from the same content (the box or line the previous page ended before).
            //
            // Only when content was shown since the last time: a place found again in the new
            // layout may be before the place it was in the old one, so pages of alternating
            // sizes could otherwise go back over the same content forever. Without a new
            // layout every page ends further down than it starts.
            let place = ((page_area.width - flow.inline).abs() > 0.5)
                .then(|| Place::of(&flow, &self.boxes, &carry, from))
                .filter(|place| relaid.as_ref().is_none_or(|last| place.is_past(last)))
                // What earlier pages showed is left out of the new layout, so nothing before
                // the break repeats.
                .filter(|_| {
                    let info = flow.info(&self.boxes, fragmentation::PlanBudget::NONE);
                    resumed.show(&flow.items, &info, &carry, start)
                });
            if let Some(place) = place {
                relaid = Some(place);
                // The columns of multi-column containers go on from their own places.
                // So do boxes beside each other.
                let info = flow.info(&self.boxes, fragmentation::PlanBudget::NONE);
                let columns = fragmentation::ColumnsPlace::all(&flow.items, &info, &carry);
                let beside = fragmentation::FlowPlace::all(&flow.items, &info, &carry, start);
                let anchor =
                    fragmentation::FlowPlace::next(&flow.items, &info, &carry, (start, from));
                drop(info);
                let resume = Some(&resumed).filter(|resumed| !resumed.texts.is_empty());
                // Laying out again counts too: past the budget it plans nothing either.
                let share = budget.is_spent().then_some(0);
                let before = self.stats.columns.total.steps;
                let repeated =
                    std::mem::replace(&mut self.boxes.repeats_below, repeats_below(&on, &after));
                let laid = self.paged_flow(on.area(), measurer, resume, share);
                budget.steps += self.stats.columns.total.steps - before;
                if budget.steps > budget.most
                    && budget.ran_out(
                        engine::multicol::FRAGMENT_STEPS
                            * fragmentation::fragment_count(&laid.items),
                    )
                {
                    self.stats.columns.total.fallbacks += 1;
                }
                let info = laid.info(&self.boxes, fragmentation::PlanBudget::NONE);
                let (going_on, found) =
                    fragmentation::ColumnsPlace::find(&columns, &beside, &laid.items, &info);
                let at = found
                    .or_else(|| {
                        let anchor = anchor.as_ref()?;
                        fragmentation::locate(&laid.items, anchor)
                    })
                    .unwrap_or(from)
                    .clamp(0.0, laid.end);
                let at = if going_on == fragmentation::Carry::NONE {
                    resumed.above_all(&laid.items, &info, at).max(0.0)
                } else {
                    at
                };
                // Unless the places found would skip text: the page goes on with the layout
                // there is instead.
                let whole = resumed.is_all_left(&laid.items, &info, &going_on, at);
                drop(info);
                if whole {
                    flow = laid;
                    from = at;
                    start = from;
                    carry = going_on;
                } else {
                    self.boxes.repeats_below = repeated;
                }
            }
            let info = flow.info(&self.boxes, budget);
            let lead = if index == 0 {
                0.0
            } else {
                flow.index.extra(from).1
            };
            let content = fragmentation::Content {
                items: &flow.items,
                info: &info,
                points: &flow.points,
                end: flow.end,
                index: &flow.index,
            };
            let window = fragmentation::Window {
                from,
                lead,
                height: page_area.height - hang.room,
                first: index == 0,
                spans: true,
            };
            // What follows the end of what goes on starts below it, when some of it fits
            // there; else on the next page.
            if hang.room > 0.0 {
                let (next, slice) = fragmentation::fit(&content, window, start, &carry);
                let bottom = next.as_ref().map_or(flow.end, |p| p.end.min(slice.end));
                if slice.end <= start || bottom - from > window.height - lead + 0.01 {
                    if hang.pass_unseen(&info, page_area.height, paper) {
                        budget = info.plans.budget();
                        continue;
                    }
                    let sheet = hang.sheet(&flow, page_area);
                    let cut = hang.pass(&sheet, &flow, &info, paper);
                    pages.push(page_of(&request, on, &sheet, mode, &cut, &hang.reaches));
                    budget = info.plans.budget();
                    continue;
                }
            } else if !hang.over.is_empty() {
                // Only boxes going on beside it: what follows them moves up to its end.
                let (next, slice) = fragmentation::fit(&content, window, start, &carry);
                if let Some(next) = next.filter(|next| next.forced.is_none())
                    && slice.end > start
                    && next.y > from
                    && !fragmentation::shows(&flow.items, &info, &slice)
                {
                    let room = hang.bottom();
                    let short = fragmentation::Slice {
                        end: slice.end.min(from + room),
                        ..slice.clone()
                    };
                    let beside = fragmentation::cut(&flow.items, &info, &short);
                    hang.over.extend(
                        beside
                            .into_iter()
                            .map(|(offset, fragment)| Child { offset, fragment }),
                    );
                    hang.room = room;
                    carry = fragmentation::Carry::next(&content, &slice);
                    start = slice.end;
                    from = next.y.max(start);
                    budget = info.plans.budget();
                    continue;
                }
            }
            let at = fragmentation::Resume {
                start,
                origin: from,
                carry,
                started: index > 0,
            };
            // More of the budget for a longer document.
            let most =
                |_| engine::multicol::FRAGMENT_STEPS * fragmentation::fragment_count(&flow.items);
            let (next, sheet) = info.plans.settled(most, || {
                let (next, slice) = fragmentation::fit(&content, window, start, &at.carry);
                let Some(next) = next else {
                    let sheet = sheet_of(&flow, &info, &slice, page_area, &hang);
                    return (None, sheet);
                };
                let mut going_on = fragmentation::Carry::next(&content, &slice);
                let (mut next, mut slice) = (next, slice);
                // Every page but the first moves on: down the content, or in what lags
                // behind (which may take a page alone).
                if going_on == at.carry || circle.as_ref() == Some(&going_on) {
                    let end = slice.end;
                    (next, slice) = fragmentation::move_on(&at, next, slice, window.height);
                    if slice.end > end {
                        going_on = fragmentation::Carry::next(&content, &slice);
                    }
                }
                let sheet = sheet_of(&flow, &info, &slice, page_area, &hang);
                (Some((next, slice.end, going_on)), sheet)
            });
            let below = next.as_ref().map(|(next, ..)| next);
            let below = below.filter(|next| next.forced.is_none());
            // Where the content after this page's would be on it.
            let tail = below.map_or(f32::INFINITY, |next| hang.room + lead + next.y - from);
            hang.room = tail;
            let cut = hang.pass(&sheet, &flow, &info, paper);
            pages.push(page_of(&request, on, &sheet, mode, &cut, &hang.reaches));
            self.stats.columns.add(info.plans.work());
            budget = info.plans.budget();
            // The pages it takes alone.
            while !hang.over.is_empty() {
                let index = pages.len();
                let request = PageRequest {
                    index,
                    name: name.as_deref(),
                    left: left_page(index),
                    blank: false,
                };
                let on = spec(&request);
                let area = logical(on.area());
                if hang.room < area.height - 0.01 {
                    break;
                }
                let sheet = hang.sheet(&flow, area);
                let cut = hang.pass(&sheet, &flow, &info, paper);
                pages.push(page_of(&request, on, &sheet, mode, &cut, &hang.reaches));
            }
            if hang.over.is_empty() {
                hang.room = 0.0;
            }
            let Some((next, end, going_on)) = next else {
                return pages;
            };
            if end > start || next.y > from {
                stays = 0;
                circle = None;
            } else {
                stays += 1;
                if stays.is_power_of_two() {
                    circle = Some(going_on.clone());
                }
            }
            forced = next.forced;
            carry = going_on;
            start = end;
            from = next.y.max(start);
        }
    }

    /// The document laid out (logical frame) for pages whose area is `area` (physical): its
    /// fragments, break points and end. `share` is the layout's `Engine::plan_share`.
    fn paged_flow(
        &mut self,
        area: Size,
        measurer: &dyn TextMeasurer,
        resume: Option<&fragmentation::Resumed>,
        share: Option<usize>,
    ) -> PagedFlow {
        let viewport = Size::new(
            AvailableSpace::Definite(area.width),
            AvailableSpace::Definite(area.height),
        );
        let layout = probe::stage(probe::Stage::Layout);
        // Multi-column containers keep their column content for the pages, in caches of the
        // pagination's own (as resumed content does: it is not the document's).
        let multicol = (0..self.boxes.len()).any(|index| {
            engine::is_multicol(&self.boxes, BoxId(index.try_into().unwrap_or(u32::MAX)))
        });
        let (document, cache) = if resume.is_some() || multicol {
            let kept = std::mem::take(&mut self.cache);
            let document = self.layout_logical_with(viewport, measurer, resume, multicol, share);
            let paged = std::mem::replace(&mut self.cache, kept);
            (document, multicol.then_some(paged))
        } else {
            (self.layout_logical(viewport, measurer), None)
        };
        drop(layout);
        let info = engine::Kept {
            tree: &self.boxes,
            cache: cache.as_deref().unwrap_or_default(),
            plans: fragmentation::PlanMemo::default(),
            lists: None,
        };
        let inline = if self.boxes.writing_mode().is_vertical() {
            area.height
        } else {
            area.width
        };
        // Boxes fixed to the viewport repeat on every page (CSS 2.1 §9.6.1): they are not
        // content to fragment.
        let is_fixed = |child: &Child| {
            child.fragment.flags.out_of_flow
                && child.fragment.box_id.is_some_and(|id| {
                    self.boxes.get(id).style.reset.position
                        == bmux_css::properties::keywords::Position::Fixed
                })
        };
        let (document, fixed) = if document.children.iter().any(is_fixed) {
            let mut flow = Fragment::clone(&document);
            let (fixed, children) = flow.children.into_iter().partition(is_fixed);
            flow.children = children;
            flow.compute_overflow();
            (Arc::new(flow), fixed)
        } else {
            (document, Vec::new())
        };
        let items = vec![(Point::ZERO, document)];
        let points = fragmentation::break_points(&items, &info, fragmentation::Fragmentainer::Page);
        let end = fragmentation::content_end(&items);
        let index = fragmentation::FlowIndex::new(&items, &info, &points);
        PagedFlow {
            inline,
            items,
            points,
            end,
            index,
            lists: fragmentation::LongLists::default(),
            cache,
            fixed,
        }
    }

    fn layout_document(
        &mut self,
        viewport: Viewport,
        measurer: &dyn TextMeasurer,
    ) -> Arc<Fragment> {
        let document = self.layout_logical(viewport, measurer);
        let mode = self.boxes.writing_mode();
        if mode.is_vertical() {
            Arc::new(writing::physical_fragment(&document, mode))
        } else {
            document
        }
    }

    /// Lays the document out in its root's logical frame.
    fn layout_logical(&mut self, viewport: Viewport, measurer: &dyn TextMeasurer) -> Arc<Fragment> {
        self.layout_logical_with(viewport, measurer, None, false, None)
    }

    /// [`Self::layout_logical`], with inline content resuming at `resume` (see
    /// `Engine::resume`).
    fn layout_logical_with(
        &mut self,
        viewport: Viewport,
        measurer: &dyn TextMeasurer,
        resume: Option<&fragmentation::Resumed>,
        fragmenting: bool,
        paged_share: Option<usize>,
    ) -> Arc<Fragment> {
        if self.cache.len() != self.boxes.len() {
            self.cache = vec![BoxCache::default(); self.boxes.len()];
        }
        // The caches hold containers laid out with a share of the planning steps: with another
        // one now, they lay out again.
        let own = resume.is_none() && !fragmenting;
        if own && self.plan_share.is_some() {
            let holding = engine::multicol::holding_columns(&self.boxes);
            let share = Some(engine::multicol::plan_share(&holding));
            if self.plan_share != share {
                for id in holding {
                    self.invalidate(id);
                }
                self.plan_share = share;
            }
        }
        let plan_share = if own { self.plan_share } else { paged_share };
        let mode = self.boxes.writing_mode();
        let logical_viewport = if mode.is_vertical() {
            Size::new(viewport.height, viewport.width)
        } else {
            viewport
        };
        // A host that never collects the trash: drop it every few layouts.
        self.trash_age += 1;
        if self.trash_age > TRASH_LAYOUTS {
            self.collect_garbage();
        }
        {
            let mut engine = Engine {
                tree: &self.boxes,
                cache: &mut self.cache,
                measurer,
                config: &self.config,
                stats: &mut self.stats,
                subgrids: std::collections::BTreeMap::new(),
                viewport,
                resume,
                // A host's window of rows bounds the block axis of horizontal documents
                // only: vertical ones lay out whole.
                stop: self.stop.filter(|_| !mode.is_vertical()),
                progressive: false,
                partial: false,
                stopped: 0,
                panes: self.panes.as_ref().filter(|_| !mode.is_vertical()),
                skips: &self.skips,
                // Vertical writing modes and resumed content lay out on this thread.
                parallel: self
                    .parallel
                    .as_ref()
                    .filter(|_| resume.is_none() && !fragmenting && !mode.is_vertical()),
                ahead: false,
                trash: std::mem::take(&mut self.trash),
                line_scratch: engine::inline::LineScratch::default(),
                fragmenting,
                plan_share,
            };
            let document = layout_document(&mut engine, logical_viewport);
            self.partial = engine.stopped > 0;
            self.trash = std::mem::take(&mut engine.trash);
            let plan_share = engine.plan_share;
            if own {
                self.plan_share = plan_share;
            }
            document
        }
    }
}

/// The document laid out at one page inline size, ready to fragment.
struct PagedFlow {
    /// The inline size it was laid out at.
    inline: f32,
    items: Vec<(Point, Arc<Fragment>)>,
    points: Vec<fragmentation::BreakPoint>,
    end: f32,
    index: fragmentation::FlowIndex,
    lists: fragmentation::LongLists,
    /// The pagination's own caches, holding multi-column containers' column content.
    cache: Option<Vec<BoxCache>>,
    /// The boxes fixed to the viewport (in the page area), repeated on every page.
    fixed: Vec<Child>,
}

impl PagedFlow {
    /// What says how its content breaks.
    fn info<'a>(
        &'a self,
        tree: &'a BoxTree,
        budget: fragmentation::PlanBudget,
    ) -> engine::Kept<'a> {
        engine::Kept {
            tree,
            cache: self.cache.as_deref().unwrap_or_default(),
            plans: fragmentation::PlanMemo::new(budget),
            lists: Some(&self.lists),
        }
    }

    /// The named page of the content starting at `y`.
    fn name_at(&self, y: f32) -> Option<Arc<str>> {
        let first = self.points.partition_point(|p| p.y <= y - 0.01);
        self.points
            .get(first)
            .filter(|p| p.y < y + 0.01)
            .and_then(|p| p.page.clone())
    }
}

/// Where a page starts, comparable between layouts at different inline sizes.
struct Place {
    /// The earliest content still to come.
    anchor: Option<fragmentation::Anchor>,
    /// How much content is ([`fragmentation::remaining`]).
    remaining: usize,
}

impl Place {
    /// The place of a page starting at `from` in `flow`, with `carry` lagging into it.
    fn of(flow: &PagedFlow, tree: &BoxTree, carry: &fragmentation::Carry, from: f32) -> Self {
        // From the earliest content still to come (a lagging flow's, if any).
        let y = carry.earliest().map_or(from, |earliest| earliest.min(from));
        Self {
            anchor: fragmentation::anchor_at(&flow.items, y),
            remaining: fragmentation::remaining(
                &flow.items,
                &flow.info(tree, fragmentation::PlanBudget::NONE),
                carry,
                y,
            ),
        }
    }

    /// Whether content comes between `last` and this place: less of it is still to come, or
    /// it is further into the same box.
    fn is_past(&self, last: &Self) -> bool {
        use fragmentation::Anchor;
        match (&self.anchor, &last.anchor) {
            _ if self.remaining != last.remaining => self.remaining < last.remaining,
            (
                Some(Anchor::Box { node, offset_bits }),
                Some(Anchor::Box {
                    node: last,
                    offset_bits: last_offset,
                }),
            ) => node == last && f32::from_bits(*offset_bits) > f32::from_bits(*last_offset) + 0.01,
            _ => false,
        }
    }
}

/// What is known about a page when it starts (see [`LayoutTree::paginate_with`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRequest<'a> {
    /// Its index (0 is the first page).
    pub index: usize,
    /// The named page (`page`) of the content starting on it.
    pub name: Option<&'a str>,
    /// Whether it is a left page (the first page is a right page in left-to-right
    /// progression).
    pub left: bool,
    /// Whether it is a blank page inserted by a forced `left` / `right` break.
    pub blank: bool,
}

/// A page box and its margins (physical CSS px).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageSpec {
    /// The page box size.
    pub size: Size,
    /// The margins around its page area.
    pub margins: Sides,
}

impl PageSpec {
    /// The page area: the box less its margins.
    #[must_use]
    pub fn area(&self) -> Size {
        Size::new(
            (self.size.width - self.margins.horizontal()).max(0.0),
            (self.size.height - self.margins.vertical()).max(0.0),
        )
    }
}

/// One laid-out page.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// Its index.
    pub index: usize,
    /// The named page of its content.
    pub name: Option<Arc<str>>,
    /// Whether it is a left page.
    pub left: bool,
    /// Whether it is blank (a forced `left` / `right` break inserted it).
    pub blank: bool,
    /// Its box and margins.
    pub spec: PageSpec,
    /// The page box, holding the document's piece in its area.
    pub fragment: Arc<Fragment>,
}

/// Whether a forced break onto `forced`'s side wants a left page (`None`: either side).
const fn forced_side(forced: fragmentation::Forced, rtl: bool) -> Option<bool> {
    match forced {
        fragmentation::Forced::Left => Some(true),
        fragmentation::Forced::Right => Some(false),
        fragmentation::Forced::Recto => Some(rtl),
        fragmentation::Forced::Verso => Some(!rtl),
        fragmentation::Forced::Next => None,
    }
}

/// A page area of `size` (logical) holding the content of `slice`, and the fixed boxes.
fn sheet_of(
    flow: &PagedFlow,
    info: &dyn fragmentation::BreakInfo,
    slice: &fragmentation::Slice,
    size: Size,
    hang: &Hang,
) -> Fragment {
    let mut sheet = Fragment::new(FragmentKind::Box, size);
    let pieces = fragmentation::cut(&flow.items, info, slice)
        .into_iter()
        .map(|(offset, fragment)| Child {
            offset: Point::new(offset.x, offset.y + hang.room),
            fragment,
        });
    sheet.children = hang
        .over
        .iter()
        .cloned()
        .chain(pieces)
        .chain(flow.fixed.iter().cloned())
        .collect();
    sheet.compute_overflow();
    sheet
}

/// Between where the paper shows something in the inline direction, from the start of the
/// page area: its margins included.
const fn across(spec: &PageSpec, mode: bmux_css::properties::keywords::WritingMode) -> (f32, f32) {
    let margins = &spec.margins;
    if mode.is_vertical() {
        (-margins.top, spec.size.height - margins.top)
    } else {
        (-margins.left, spec.size.width - margins.left)
    }
}

/// Where a page's sheet is cut for what goes on over several pages ([`Hang`]).
#[derive(Default)]
struct Cut {
    /// How many of its first fragments go on from the page before: cut at its start.
    before: usize,
    /// How many of its last fragments are fixed to the page: not cut.
    fixed: usize,
    /// Where the rest is cut, when some of it goes on to the next page.
    end: Option<f32>,
}

/// What goes on over the pages after the one it starts on because it is taller than a page
/// and may not break ([`fragmentation::overhang`]).
#[derive(Default)]
struct Hang {
    /// Its fragments, where the next page shows them.
    over: Vec<Child>,
    /// Where the content after it starts on that page (0: at the top, beside it).
    room: f32,
    /// Whether the page before had less room than [`Self::LEAST`].
    tight: bool,
    /// Where its long parts are.
    reaches: fragmentation::Reaches,
}

impl Hang {
    /// Pages with less room than this (four lines) take no slices: a tall box would
    /// take a pile of nearly empty paper. What does not fit on one reaches out of it.
    ///
    /// Only one such page between larger ones (left pages smaller than right ones, say) takes
    /// its slice, when a line fits on it.
    const LEAST: f32 = 64.0;

    /// Moves on past the page showing `sheet`, `room` being where the content after the
    /// sheet's would start on it. Where the page cuts what goes on: at its end, or above the
    /// lines of text there.
    fn pass(
        &mut self,
        sheet: &Fragment,
        flow: &PagedFlow,
        info: &dyn fragmentation::BreakInfo,
        across: (f32, f32),
    ) -> Cut {
        let of = Cut {
            before: self.over.len(),
            fixed: flow.fixed.len(),
            end: None,
        };
        let children = &sheet.children[..sheet.children.len() - flow.fixed.len()];
        let height = sheet.size.height;
        let room = std::mem::take(&mut self.room);
        let tight = std::mem::replace(&mut self.tight, height < Self::LEAST);
        self.over.clear();
        if self.tight && (tight || of.before == 0 || height < Self::LEAST / 4.0) {
            return of;
        }
        let cut = fragmentation::above_lines(children, height, &self.reaches);
        self.over = fragmentation::overhang(children, info, cut);
        self.room = (room - cut).max(0.0);
        let reach = self.bottom();
        self.move_up(cut);
        // Every page leaves less of it, whatever its size and the page's: this is what makes
        // the pages it takes come to their end. (A number so large that taking a page off
        // changes nothing ends here too.)
        let left = self.bottom() < reach;
        let mark = fragmentation::next_mark(&self.over, info, 0.0, height, across, &self.reaches);
        let Some(mark) = mark.filter(|_| left) else {
            // Only empty room goes on: it takes no pages, and what follows starts the next.
            self.over.clear();
            self.reaches.clear();
            self.room = 0.0;
            return of;
        };
        // Pages that would show nothing of it, nor anything after it, are left out.
        let empty = (mark.min(self.room) / height).floor();
        if empty >= 1.0 {
            self.move_up(empty * height);
            self.room = empty.mul_add(-height, self.room).max(0.0);
        }
        Cut {
            end: Some(cut),
            ..of
        }
    }

    fn move_up(&mut self, by: f32) {
        for child in &mut self.over {
            child.offset.y -= by;
        }
    }

    /// Instead of a page of `height` that it would take alone without showing anything there:
    /// moves on past it, and what follows it takes the page. Whether it did.
    fn pass_unseen(
        &mut self,
        info: &dyn fragmentation::BreakInfo,
        height: f32,
        across: (f32, f32),
    ) -> bool {
        match fragmentation::next_mark(&self.over, info, 0.0, height, across, &self.reaches) {
            Some(mark) if mark < height => return false,
            Some(_) => self.move_up(height),
            None => self.over.clear(),
        }
        self.room = 0.0;
        true
    }

    /// Where it ends on the page.
    fn bottom(&self) -> f32 {
        let bottom = |child: &Child| fragmentation::reach(&child.fragment, child.offset.y).1;
        self.over.iter().map(bottom).fold(0.0, f32::max)
    }

    /// A page it takes alone.
    fn sheet(&self, flow: &PagedFlow, size: Size) -> Fragment {
        let mut sheet = Fragment::new(FragmentKind::Box, size);
        sheet.children = self.over.iter().chain(&flow.fixed).cloned().collect();
        sheet.compute_overflow();
        sheet
    }
}

/// A page's fragment: `sheet` (the page area's content, logical) mapped to physical and
/// placed inside the page box, cut as `cut` says.
fn page_of(
    request: &PageRequest<'_>,
    spec: PageSpec,
    sheet: &Fragment,
    mode: bmux_css::properties::keywords::WritingMode,
    cut: &Cut,
    reaches: &fragmentation::Reaches,
) -> Page {
    let mut page = Fragment::new(FragmentKind::Box, spec.size);
    let area = Point::new(spec.margins.left, spec.margins.top);
    if cut.before == 0 && cut.end.is_none() {
        page.children.push(Child {
            offset: area,
            fragment: Arc::new(writing::physical_fragment(sheet, mode)),
        });
    } else {
        // Its parts, each with where it is cut (only in the block direction: up to the
        // page box in the inline one).
        let (rest, fixed) = sheet.children.split_at(sheet.children.len() - cut.fixed);
        let (before, own) = rest.split_at(cut.before);
        let far = spec.size.width + spec.size.height;
        let end = cut.end.unwrap_or(far);
        let height = sheet.size.height;
        for (part, from, to) in [(before, 0.0, end), (own, -far, end), (fixed, -far, far)] {
            if part.is_empty() {
                continue;
            }
            let mut sheet = sheet.childless();
            let shown = fragmentation::Shown {
                from,
                end: to,
                page: height,
            };
            sheet.children = fragmentation::within(part, shown, reaches);
            sheet.compute_overflow();
            let shown = Rect::new(-far, from, far.mul_add(2.0, sheet.size.width), to - from);
            let page_box = Rect::from_origin_size(Point::ZERO, spec.size);
            let shown = writing::map_rect(
                shown,
                sheet.size,
                mode,
                bmux_css::properties::keywords::WritingMode::HorizontalTb,
            )
            .translate(area)
            .intersect(&page_box);
            let mut clip = Fragment::new(FragmentKind::Box, Size::new(shown.width, shown.height));
            clip.flags.scroll_container = true;
            clip.children.push(Child {
                offset: area - Point::new(shown.x, shown.y),
                fragment: Arc::new(writing::physical_fragment(&sheet, mode)),
            });
            page.children.push(Child {
                offset: Point::new(shown.x, shown.y),
                fragment: Arc::new(clip),
            });
        }
    }
    page.compute_overflow();
    Page {
        index: request.index,
        name: request.name.map(Arc::from),
        left: request.left,
        blank: request.blank,
        spec,
        fragment: Arc::new(page),
    }
}

/// Classifies a style change by the properties that differ.
fn classify_change(old: &ComputedValues, new: &ComputedValues) -> StyleChange {
    let (o, n) = (&old.reset, &new.reset);
    if o.display != n.display
        || o.position != n.position
        || o.float != n.float
        || o.content != n.content
        || old.inherited.list_style_type != new.inherited.list_style_type
        || old.inherited.list_style_position != new.inherited.list_style_position
        || old.inherited.white_space_collapse != new.inherited.white_space_collapse
        // An orthogonal flow is split into two boxes, and styles map to its frame.
        || old.inherited.writing_mode != new.inherited.writing_mode
    {
        return StyleChange::Rebuild;
    }
    let mut paint_old = (**o).clone();
    let paint_new = &**n;
    // Paint-only properties.
    paint_old.background_color = paint_new.background_color;
    paint_old.background_image = paint_new.background_image.clone();
    paint_old.border_top_color = paint_new.border_top_color;
    paint_old.border_right_color = paint_new.border_right_color;
    paint_old.border_bottom_color = paint_new.border_bottom_color;
    paint_old.border_left_color = paint_new.border_left_color;
    paint_old.outline_color = paint_new.outline_color;
    paint_old.outline_style = paint_new.outline_style;
    paint_old.outline_width = paint_new.outline_width;
    paint_old.opacity = paint_new.opacity;
    paint_old.box_shadow = paint_new.box_shadow.clone();
    paint_old.text_decoration_line = paint_new.text_decoration_line;
    paint_old.text_decoration_color = paint_new.text_decoration_color;
    paint_old.text_decoration_style = paint_new.text_decoration_style;
    paint_old.z_index = paint_new.z_index;
    let mut inherited_old = (*old.inherited).clone();
    inherited_old.color = new.inherited.color;
    inherited_old.visibility = new.inherited.visibility;
    inherited_old.cursor = new.inherited.cursor.clone();
    if paint_old == *paint_new && inherited_old == *new.inherited {
        StyleChange::Paint
    } else {
        StyleChange::Layout
    }
}

/// Lays out the root box in the initial containing block and positions everything whose
/// containing block is the viewport.
fn layout_document(e: &mut Engine<'_>, viewport: Viewport) -> Arc<Fragment> {
    let tree = e.tree;
    let icb = Size::new(viewport.width.definite(), viewport.height.definite());
    let Some(root) = tree.root() else {
        return Arc::new(Fragment::new(FragmentKind::Box, icb.unwrap_or(Size::ZERO)));
    };
    let style = &tree.get(root).style;
    let margin = style.margin_or_zero(icb.width);
    let mut children: Vec<Child> = Vec::new();
    let mut hoisted = Vec::new();
    let mut root_outer = Size::ZERO;
    let root_is_abs = style.is_absolutely_positioned();
    if root_is_abs && icb.width.is_some() {
        hoisted.push(engine::Hoisted {
            id: root,
            static_pos: Point::ZERO,
            align: None,
        });
    } else {
        let mut margin = margin;
        let known_width = match icb.width {
            Some(width) if !root_is_abs => {
                let stretch = !matches!(tree.get(root).kind, BoxKind::Table);
                let (w, ml, mr) =
                    engine::block::resolve_flow_width(e, root, width, icb.height, width, stretch);
                margin.left = ml;
                margin.right = mr;
                Some(w)
            }
            _ => {
                let own = e.own_sizes(root, &Input::layout(Size::NONE, icb, viewport));
                own.preferred
                    .width
                    .map(|w| clamp_opt(w, own.min.width, own.max.width))
            }
        };
        let input = Input {
            known: Size::new(known_width, None),
            parent: icb,
            available: Size::new(
                viewport.width.shrink(margin.horizontal()),
                viewport.height.shrink(margin.vertical()),
            ),
            mode: Mode::Layout,
            sizing: Sizing::Inherent,
            definite: crate::geom::Size::new(true, true),
        };
        let output = e.layout_box(root, input);
        let mut offset = Point::new(margin.left, margin.top);
        if root_is_abs {
            let inset = style.inset(icb);
            offset.x += inset.left.unwrap_or(0.0);
            offset.y += inset.top.unwrap_or(0.0);
        } else {
            offset = offset + style.relative_offset(icb);
        }
        root_outer = Size::new(
            output.size.width + margin.horizontal(),
            output.size.height + margin.vertical(),
        );
        if let Some(fragment) = output.fragment {
            let mut fragment = (*fragment).clone();
            fragment.margin = margin;
            children.push(Child {
                offset,
                fragment: Arc::new(fragment),
            });
        }
        hoisted.extend(output.hoisted.into_iter().map(|h| h.translated(offset)));
    }
    let size = Size::new(
        icb.width.unwrap_or(root_outer.width),
        icb.height.unwrap_or(root_outer.height),
    );
    let cb = Rect::from_origin_size(Point::ZERO, size);
    let mut queue = hoisted;
    queue.reverse();
    while let Some(h) = queue.pop() {
        let (offset, fragment, nested) = positioned::layout_absolute(e, &h, cb);
        children.push(Child { offset, fragment });
        for n in nested.into_iter().rev() {
            queue.push(n.translated(offset));
        }
    }
    let mut document = Fragment::new(FragmentKind::Box, size);
    document.children = children;
    document.compute_overflow();
    Arc::new(document)
}
