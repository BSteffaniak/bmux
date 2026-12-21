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
use crate::geom::{AvailableSpace, Point, Rect, Size, clamp_opt};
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
/// a child changes only its run): each run is laid out, cached and replayed as one unit and
/// becomes one group fragment, so a change inside a container of `n` children costs about
/// `size + n / size` instead of `n`. Grouping never changes where anything is laid out.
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
            size: 64,
        }
    }
}

/// Counters from the last layout passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutStats {
    /// Boxes laid out (cache misses).
    pub layouts: usize,
    /// Layout cache hits.
    pub cache_hits: usize,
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

/// The layout state of one document.
#[derive(Debug, Clone, Default)]
pub struct LayoutTree {
    boxes: BoxTree,
    cache: Vec<BoxCache>,
    config: LayoutConfig,
    stats: LayoutStats,
    needs_rebuild: bool,
    /// Nodes whose style changed since the last layout (their fragments' style data is
    /// read again by [`LayoutTree::layout_into`] even when layout keeps them).
    restyled: Vec<NodeKey>,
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
            needs_rebuild: false,
            restyled: Vec::new(),
        }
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
    /// (the change reaches the root, the source has no parent links, a vertical root writing
    /// mode, an orthogonal flow): call [`LayoutTree::rebuild`] then. Unused boxes pile up
    /// until a full rebuild, which this does itself once they outnumber the rest.
    pub fn rebuild_subtrees<S: LayoutSource + ?Sized>(
        &mut self,
        source: &S,
        changed: &[NodeKey],
    ) -> bool {
        if self.boxes.maps_frames() {
            return false;
        }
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
        let Some((added, garbage)) = self.boxes.splice_children(source, id, inserted, removed)
        else {
            return false;
        };
        self.cache.resize_with(self.boxes.len(), BoxCache::default);
        for dead in garbage {
            self.cache[dead.index()] = BoxCache::default();
        }
        for &new in &added {
            self.invalidate(new);
        }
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
        b.kind == BoxKind::Block && !b.inline_content && b.pseudo.is_none() && b.parent.is_some()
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
        if self.boxes.maps_frames() {
            // Styles are stored in the logical frame; rebuild to map the new one.
            self.needs_rebuild = true;
            return StyleChange::Rebuild;
        }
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
        let style = &*style;
        let old = self.boxes.get(ids[0]).style.clone();
        let change = classify_change(&old, style);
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
                    self.boxes.get_mut(id).style = new_style;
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
        if ids.is_empty() {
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
        let document = self.layout_document(viewport, measurer);
        self.restyled.clear();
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
        let document = self.layout_document(viewport, measurer);
        let restyled = std::mem::take(&mut self.restyled);
        tree.update(&document, &self.boxes, viewport, scroll, &restyled);
    }

    /// Lays the document out for paged media (printing, page previews): on pages of `page`
    /// size (CSS px, definite), the page being the initial containing block, the content is
    /// fragmented across pages along its block axis (`fragmentation`: breaks between lines
    /// and block-level boxes, boxes sliced across pages, monolithic content overflowing its
    /// page). Returns one fragment per page, each the page's box (at the page size, physical)
    /// with the document's piece on it.
    pub fn paginate(&mut self, page: Size, measurer: &dyn TextMeasurer) -> Vec<Arc<Fragment>> {
        let viewport = Size::new(
            AvailableSpace::Definite(page.width),
            AvailableSpace::Definite(page.height),
        );
        let document = self.layout_logical(viewport, measurer);
        let mode = self.boxes.writing_mode();
        let logical_page = if mode.is_vertical() {
            Size::new(page.height, page.width)
        } else {
            page
        };
        let items = vec![(Point::ZERO, document)];
        let points = fragmentation::break_points(&items);
        let end = fragmentation::content_end(&items);
        fragmentation::plan(&points, 0.0, end, |_| logical_page.height)
            .into_iter()
            .map(|slice| {
                let mut sheet = Fragment::new(FragmentKind::Box, logical_page);
                sheet.children = fragmentation::cut(&items, slice)
                    .into_iter()
                    .map(|(offset, fragment)| Child { offset, fragment })
                    .collect();
                sheet.compute_overflow();
                Arc::new(writing::physical_fragment(&sheet, mode))
            })
            .collect()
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
        if self.cache.len() != self.boxes.len() {
            self.cache = vec![BoxCache::default(); self.boxes.len()];
        }
        let mode = self.boxes.writing_mode();
        let logical_viewport = if mode.is_vertical() {
            Size::new(viewport.height, viewport.width)
        } else {
            viewport
        };
        {
            let mut engine = Engine {
                tree: &self.boxes,
                cache: &mut self.cache,
                measurer,
                config: &self.config,
                stats: &mut self.stats,
                subgrids: std::collections::BTreeMap::new(),
                viewport,
            };
            layout_document(&mut engine, logical_viewport)
        }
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
