//! Box tree generation (CSS Display 3, CSS 2.1 §9.2 and §17.2.1).
//!
//! The builder walks a [`LayoutSource`] and produces boxes: `display: none` subtrees are
//! skipped, `display: contents` children are hoisted into the parent, inline-level runs next
//! to block-level boxes are wrapped in anonymous block containers, inline boxes containing
//! block-level boxes are split around them, flex / grid children are blockified and text runs
//! wrapped into anonymous items, table structures get their missing anonymous boxes, and list
//! items get a marker.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{
    ListStylePosition, Overflow, Position, TextWrapMode, WhiteSpaceCollapse, WritingMode,
};
use bmux_css::properties::values::{
    Content, ContentItem, Display, DisplayInside, DisplayInternal, DisplayOutside, ListStyleType,
};

use crate::input::{
    ElementData, ElementKind, LayoutSource, NodeData, NodeKey, PseudoKind, ReplacedContent,
    TableSpans,
};
use crate::style::StyleExt;

/// A box index in a [`BoxTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoxId(pub u32);

impl BoxId {
    /// The index into the box arena.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// The kind of a table row group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RowGroupKind {
    /// `table-header-group`.
    Header,
    /// `table-row-group`.
    Body,
    /// `table-footer-group`.
    Footer,
}

/// What a box is.
#[derive(Debug, Clone, PartialEq)]
pub enum BoxKind {
    /// A block container (flow or flow-root inside). Its children are all block-level, or
    /// all inline-level when `inline_content` is set on the box.
    Block,
    /// A flex container.
    Flex,
    /// A grid container.
    Grid,
    /// A table (wrapper and grid box combined). Children: captions, column groups, columns
    /// and row groups.
    Table,
    /// A table row group.
    RowGroup(RowGroupKind),
    /// A table row.
    Row,
    /// A table cell (a block container).
    Cell,
    /// A table column group.
    ColumnGroup,
    /// A table column.
    Column,
    /// A table caption (a block container).
    Caption,
    /// A non-atomic inline box.
    Inline,
    /// A text run (styled by `style`, the parent's style).
    Text(Arc<str>),
    /// A replaced element.
    Replaced(ReplacedContent),
    /// A forced line break.
    LineBreak,
}

/// Which parts of a split inline box this box is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineSplit {
    /// The first part (draws the start border / padding / margin).
    pub first: bool,
    /// The last part (draws the end border / padding / margin).
    pub last: bool,
}

impl Default for InlineSplit {
    fn default() -> Self {
        Self {
            first: true,
            last: true,
        }
    }
}

/// The deepest element nesting that gets boxes.
///
/// A box this deep holds the text, images and
/// line breaks of everything below it itself, as if the elements between were
/// `display: contents`: box construction, layout and painting recurse, and scripts can nest
/// elements deeper than any stack.
pub const MAX_DEPTH: u16 = 600;

/// One box.
#[derive(Debug, Clone)]
pub struct LayoutBox {
    /// What the box is.
    pub kind: BoxKind,
    /// The generating node (`None` for anonymous boxes).
    pub node: Option<NodeKey>,
    /// The pseudo-element, if generated content.
    pub pseudo: Option<PseudoKind>,
    /// The style (anonymous boxes inherit from their parent).
    pub style: ComputedValues,
    /// The parent box.
    pub parent: Option<BoxId>,
    /// Child boxes in order.
    pub children: Vec<BoxId>,
    /// For block containers: whether the children form an inline formatting context.
    pub inline_content: bool,
    /// Whether the box is inline-level in its parent's formatting context.
    pub inline_level: bool,
    /// Split flags for inline boxes broken around block-level boxes.
    pub split: InlineSplit,
    /// Table spans for cells and columns.
    pub spans: TableSpans,
    /// An outside list marker (laid out next to the first line, not in `children`).
    pub outside_marker: Option<BoxId>,
    /// Set on a box whose writing mode is orthogonal to its parent's: its style is in the
    /// parent's frame, and its single child, an anonymous box holding its contents, lays
    /// out in a frame of its own (`engine::orthogonal`).
    pub orthogonal: Option<Orthogonal>,
    /// Changes whenever `children` does (unique per box build or child list change):
    /// records of a container's children made at the same stamp hold the same children.
    stamp: u64,
    /// How many elements' boxes hold this one, its own included (see [`MAX_DEPTH`]).
    pub(crate) depth: u16,
}

/// The two frames of a box whose writing mode is orthogonal to its parent's (CSS Writing
/// Modes 4 §7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Orthogonal {
    /// The parent's writing mode (the frame the box's own style is mapped to).
    pub outer: WritingMode,
    /// The box's writing mode (the frame its contents are mapped to and laid out in).
    pub inner: WritingMode,
}

/// The next [`LayoutBox`] stamp.
fn next_stamp() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl LayoutBox {
    /// The stamp of the box's child list (see the field).
    pub(crate) const fn stamp(&self) -> u64 {
        self.stamp
    }

    /// Whether this box is a block container (its content is flow layout).
    #[must_use]
    pub const fn is_block_container(&self) -> bool {
        matches!(self.kind, BoxKind::Block | BoxKind::Cell | BoxKind::Caption)
    }

    /// Whether the box is floated or absolutely positioned.
    #[must_use]
    pub fn is_out_of_flow(&self) -> bool {
        self.style.is_floated() || self.style.is_absolutely_positioned()
    }

    /// Whether this is an atomic inline-level box (inline-block, inline-flex, replaced...).
    #[must_use]
    pub fn is_atomic_inline(&self) -> bool {
        self.inline_level
            && !self.is_out_of_flow()
            && !matches!(
                self.kind,
                BoxKind::Inline | BoxKind::Text(_) | BoxKind::LineBreak
            )
    }

    /// Whether the box is in-flow block-level.
    #[must_use]
    pub fn is_block_level_in_flow(&self) -> bool {
        !self.inline_level && !self.is_out_of_flow()
    }

    /// Whether the box establishes an independent formatting context for its contents.
    #[must_use]
    pub fn establishes_independent_context(&self) -> bool {
        match self.kind {
            BoxKind::Block => {
                self.inline_level
                    || self.orthogonal.is_some()
                    || self.is_out_of_flow()
                    || self.style.is_scroll_container()
                    || matches!(
                        self.style.display_value(),
                        Display::Normal {
                            inside: DisplayInside::FlowRoot,
                            ..
                        }
                    )
                    || self.style.css().reset.contain.0 != 0
                    || self.style.css().reset.content_visibility
                        != bmux_css::properties::keywords::ContentVisibility::Visible
                    || self.style.css().reset.column_count.is_some()
                    || self.style.css().reset.column_width.is_some()
                    || self.style.css().reset.align_content.keyword
                        != bmux_css::properties::values::AlignKeyword::Normal
            }
            BoxKind::Inline | BoxKind::Text(_) | BoxKind::LineBreak => false,
            _ => true,
        }
    }
}

/// The box tree.
#[derive(Debug, Clone, Default)]
pub struct BoxTree {
    pub(crate) boxes: Vec<LayoutBox>,
    root: Option<BoxId>,
    node_boxes: BTreeMap<NodeKey, Vec<BoxId>>,
    writing_mode: WritingMode,
    /// Whether some box is orthogonal to its parent (styles are then mapped per frame).
    orthogonal: bool,
    viewport: ViewportOverflow,
    /// Boxes left unused by subtree rebuilds (still in `boxes`, reachable from nothing).
    garbage: usize,
    /// While it is laid out in pages: how tall a table's header or footer may be to repeat
    /// (`BreakInfo::repeats_below`).
    pub(crate) repeats_below: Option<f32>,
}

/// The `overflow` the viewport takes from the root element or the HTML `body` (CSS Overflow 3
/// §3.3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewportOverflow {
    /// The propagated `overflow-x` (`visible` when nothing propagated).
    pub x: Overflow,
    /// The propagated `overflow-y` (`visible` when nothing propagated).
    pub y: Overflow,
    /// The element the values came from: its boxes use `visible` instead.
    pub source: Option<NodeKey>,
    /// The root element and the body with their computed `overflow-x` / `overflow-y`, which
    /// decide the propagation (a change to them rebuilds the tree).
    pub candidates: Vec<(NodeKey, Overflow, Overflow)>,
}

impl ViewportOverflow {
    /// Whether the viewport clips (does not scroll) along x / y: `hidden` or `clip`.
    #[must_use]
    pub const fn clips(&self) -> (bool, bool) {
        (
            matches!(self.x, Overflow::Hidden | Overflow::Clip),
            matches!(self.y, Overflow::Hidden | Overflow::Clip),
        )
    }
}

fn overflows(style: &ComputedValues) -> (Overflow, Overflow) {
    (style.reset.overflow_x, style.reset.overflow_y)
}

/// Propagates `overflow` from the root element, or from the body when the root's is
/// `visible`, to the viewport: the source's boxes then use `visible` (CSS Overflow 3 §3.3).
fn propagate_viewport_overflow<S: LayoutSource + ?Sized>(
    source: &S,
    boxes: &mut [LayoutBox],
    node_boxes: &BTreeMap<NodeKey, Vec<BoxId>>,
) -> ViewportOverflow {
    let mut out = ViewportOverflow::default();
    if !source.propagates_overflow() {
        return out;
    }
    let first = |node: NodeKey| {
        node_boxes
            .get(&node)
            .and_then(|ids| ids.first())
            .map(|id| overflows(&boxes[id.index()].style))
    };
    let root = source.root().and_then(|node| Some((node, first(node)?)));
    let body = source.body().and_then(|node| Some((node, first(node)?)));
    for (node, (x, y)) in root.iter().chain(body.iter()) {
        out.candidates.push((*node, *x, *y));
    }
    let visible = |(x, y): (Overflow, Overflow)| x == Overflow::Visible && y == Overflow::Visible;
    let chosen = match (root, body) {
        (Some((node, values)), _) if !visible(values) => Some((node, values)),
        (Some(_), Some((node, values))) if !visible(values) => Some((node, values)),
        _ => None,
    };
    if let Some((node, (x, y))) = chosen {
        out.x = x;
        out.y = y;
        out.source = Some(node);
        for id in node_boxes.get(&node).into_iter().flatten() {
            set_visible(&mut boxes[id.index()].style);
        }
    }
    out
}

/// An unused box (left behind by a subtree rebuild).
fn dead_box(style: &ComputedValues) -> LayoutBox {
    LayoutBox {
        kind: BoxKind::LineBreak,
        node: None,
        pseudo: None,
        style: style.clone(),
        parent: None,
        children: Vec::new(),
        inline_content: false,
        inline_level: false,
        split: InlineSplit::default(),
        spans: TableSpans::default(),
        outside_marker: None,
        orthogonal: None,
        stamp: 0,
        depth: 0,
    }
}

/// Gives a style `overflow: visible`.
pub(crate) fn set_visible(style: &mut ComputedValues) {
    if overflows(style) != (Overflow::Visible, Overflow::Visible) {
        let reset = Arc::make_mut(&mut style.reset);
        reset.overflow_x = Overflow::Visible;
        reset.overflow_y = Overflow::Visible;
    }
}

impl BoxTree {
    /// Builds the box tree of a source document.
    #[must_use]
    pub fn build<S: LayoutSource + ?Sized>(source: &S) -> Self {
        let mut builder = Builder {
            source,
            boxes: Vec::new(),
            node_boxes: BTreeMap::new(),
            blocked: None,
            reused: std::collections::BTreeSet::new(),
            parent_mode: None,
            depth: 0,
        };
        let root = source.root().and_then(|node| builder.build_root(node));
        if let Some(root) = root {
            builder.set_parents(root, None);
        }
        let viewport = propagate_viewport_overflow(source, &mut builder.boxes, &builder.node_boxes);
        // The document lays out in its root's logical frame; a box orthogonal to its parent
        // lays its contents out in their own.
        let writing_mode = root.map_or(WritingMode::HorizontalTb, |r| {
            builder.boxes[r.index()].style.inherited.writing_mode
        });
        let none = std::collections::BTreeSet::new();
        let frames = Frames::uniform(writing_mode);
        let orthogonal =
            root.is_some_and(|r| split_orthogonal(&mut builder.boxes, r, frames, &none));
        if let Some(root) = root
            && (orthogonal || writing_mode.is_vertical())
        {
            map_frames(&mut builder.boxes, root, frames, &none);
        }
        Self {
            boxes: builder.boxes,
            root,
            node_boxes: builder.node_boxes,
            writing_mode,
            orthogonal,
            viewport,
            garbage: 0,
            repeats_below: None,
        }
    }

    /// Boxes left unused by subtree rebuilds.
    #[must_use]
    pub const fn garbage(&self) -> usize {
        self.garbage
    }

    /// Whether `id` can be rebuilt with its subtree alone: the single box of an element, not
    /// the root, whose own box does not depend on its contents or siblings (a block
    /// container, flex, grid or table box, a table cell or caption; not an inline box, which
    /// block-level contents split, nor a table row or group, which table fixup regroups).
    fn is_rebuild_root(&self, id: BoxId) -> bool {
        let b = self.get(id);
        let Some(node) = b.node else {
            return false;
        };
        b.parent.is_some()
            && b.pseudo.is_none()
            && self.boxes_of(node).len() == 1
            && matches!(
                b.kind,
                BoxKind::Block
                    | BoxKind::Flex
                    | BoxKind::Grid
                    | BoxKind::Table
                    | BoxKind::Cell
                    | BoxKind::Caption
            )
    }

    /// The elements whose subtrees to rebuild so that every node of `changed` (whose box
    /// structure, or whose children's, may differ from the boxes) gets new boxes: for each,
    /// the nearest inclusive ancestor that is a rebuild root, without roots inside others.
    /// `None` when one has no such ancestor (rebuild the whole tree).
    pub(crate) fn subtree_roots<S: LayoutSource + ?Sized>(
        &self,
        source: &S,
        changed: &[NodeKey],
    ) -> Option<Vec<BoxId>> {
        let mut roots = std::collections::BTreeSet::new();
        // What was climbed through already leads to a root that is known (remembered past
        // the few levels a climb usually takes).
        let mut seen = std::collections::BTreeSet::new();
        for &start in changed {
            let mut node = start;
            let mut steps = 0_usize;
            while steps <= 16 || seen.insert(node) {
                steps += 1;
                if let [id] = self.boxes_of(node)
                    && self.is_rebuild_root(*id)
                {
                    roots.insert(*id);
                    break;
                }
                node = source.parent(node)?;
            }
        }
        Some(
            roots
                .iter()
                .copied()
                .filter(|&id| {
                    let mut ancestor = self.get(id).parent;
                    while let Some(a) = ancestor {
                        if roots.contains(&a) {
                            return false;
                        }
                        ancestor = self.get(a).parent;
                    }
                    true
                })
                .collect(),
        )
    }

    /// Rebuilds the boxes under the rebuild root `id` from `source`, keeping `id` itself (so
    /// its parent and the rest of the tree stay as they are). Returns the boxes it left
    /// unused, or `None` when the element no longer generates the same kind of box there (the
    /// tree must be rebuilt; it may hold extra boxes until then).
    pub(crate) fn rebuild_subtree<S: LayoutSource + ?Sized>(
        &mut self,
        source: &S,
        id: BoxId,
        blocked: &std::collections::BTreeSet<NodeKey>,
    ) -> Option<Vec<BoxId>> {
        let old = self.get(id);
        let node = old.node?;
        let parent = old.parent?;
        let context = match self.get(parent).kind {
            BoxKind::Flex | BoxKind::Grid => ParentContext::FlexOrGrid,
            BoxKind::Table | BoxKind::RowGroup(_) | BoxKind::Row | BoxKind::ColumnGroup => {
                ParentContext::Table
            }
            _ => ParentContext::Flow,
        };
        let NodeData::Element(data) = source.node(node) else {
            return None;
        };
        let data = own(data);
        let parent_mode = Some(self.get(parent).style.inherited.writing_mode);
        let depth = old.depth;
        let mut builder = Builder {
            source,
            boxes: std::mem::take(&mut self.boxes),
            node_boxes: std::mem::take(&mut self.node_boxes),
            blocked: Some(blocked),
            reused: std::collections::BTreeSet::new(),
            parent_mode,
            depth: depth.saturating_sub(1),
        };
        let built = builder.build_element(node, data, context);
        let reused = std::mem::take(&mut builder.reused);
        self.boxes = builder.boxes;
        self.node_boxes = builder.node_boxes;
        let new = built?;
        let (old, fresh) = (self.get(id), self.get(new));
        // An orthogonal box was split (its kind and children moved to its contents), and a
        // writing-mode change remaps every descendant: rebuild those from scratch.
        if old.orthogonal.is_some()
            || old.style.inherited.writing_mode != fresh.style.inherited.writing_mode
            || std::mem::discriminant(&old.kind) != std::mem::discriminant(&fresh.kind)
            || old.inline_level != fresh.inline_level
            || old.is_out_of_flow() != fresh.is_out_of_flow()
            || old.style.reset.display != fresh.style.reset.display
        {
            return None;
        }
        // The old contents become garbage, except the boxes kept with their subtrees.
        let mut garbage = Vec::new();
        let mut stack: Vec<BoxId> = old.children.clone();
        stack.extend(old.outside_marker);
        while let Some(g) = stack.pop() {
            if reused.contains(&g) {
                continue;
            }
            let b = self.get(g);
            stack.extend(b.children.iter().copied());
            stack.extend(b.outside_marker);
            garbage.push(g);
        }
        for &g in &garbage {
            if let Some(key) = self.boxes[g.index()].node
                && let Some(ids) = self.node_boxes.get_mut(&key)
            {
                ids.retain(|&b| b != g);
                if ids.is_empty() {
                    self.node_boxes.remove(&key);
                }
            }
        }
        // The element keeps its box id: move the new box's contents there.
        if let Some(ids) = self.node_boxes.get_mut(&node) {
            ids.retain(|&b| b != new);
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let placeholder = dead_box(&self.boxes[id.index()].style);
        let mut fresh = std::mem::replace(&mut self.boxes[new.index()], placeholder);
        fresh.parent = Some(parent);
        if self.viewport.source == Some(node) {
            // Its `overflow` went to the viewport (the body's, for an HTML document).
            set_visible(&mut fresh.style);
        }
        self.boxes[id.index()] = fresh;
        garbage.push(new);
        let kept = reused.clone();
        let mut builder = Builder {
            source,
            boxes: std::mem::take(&mut self.boxes),
            node_boxes: BTreeMap::new(),
            blocked: None,
            reused,
            parent_mode: None,
            depth: 0,
        };
        builder.set_parents(id, Some(parent));
        self.boxes = builder.boxes;
        self.prepare_subtree(id, &kept);
        for &g in &garbage {
            let style = self.boxes[g.index()].style.clone();
            self.boxes[g.index()] = dead_box(&style);
        }
        self.garbage += garbage.len();
        Some(garbage)
    }

    /// Applies child list changes of the block container box `parent` in place, when they
    /// are simple: `removed` nodes were direct children with one block-level or
    /// out-of-flow box each (or none, white space and `display: none`), and `inserted`
    /// nodes (now children of `parent`'s element in `source`) are elements that generate one
    /// such box, or collapsible white space. List items (whose markers count their
    /// siblings), inline-level and table-internal boxes, `display: contents` and parents
    /// with inline content are not, nor changes that would merge or feed anonymous blocks.
    /// Returns the boxes added (roots of new subtrees), the children removed and the boxes
    /// left unused, or `None` (nothing changed) when the changes are not simple.
    pub(crate) fn splice_children<S: LayoutSource + ?Sized>(
        &mut self,
        source: &S,
        parent: BoxId,
        inserted: &[NodeKey],
        removed: &[NodeKey],
    ) -> Option<Spliced> {
        let p = self.get(parent);
        let parent_node = p.node?;
        if p.kind != BoxKind::Block
            || p.inline_content
            || p.pseudo.is_some()
            || p.parent.is_none()
            || p.depth >= MAX_DEPTH
        {
            return None;
        }
        let parent_style = p.style.clone();
        let gone = self.removed_boxes(source, parent, removed)?;
        let inserting = self.insertions(source, parent_node, &parent_style, inserted)?;
        let (inserting, anchors) = self.place(source, parent, inserting)?;
        self.check_splice(source, parent, &gone, &inserting, &anchors)?;
        // Remove (in place: the edits are undone if an insertion turns out not simple).
        let mut children = std::mem::take(&mut self.boxes[parent.index()].children);
        let mut edits: Vec<(usize, Option<BoxId>)> = Vec::new();
        let mut garbage = Vec::new();
        for &id in &gone {
            if let Some(at) = children.iter().rposition(|&c| c == id) {
                children.remove(at);
                edits.push((at, Some(id)));
            }
            garbage.extend(self.subtree(id));
        }
        // Insert.
        let mode = parent_style.inherited.writing_mode;
        let depth = self.get(parent).depth;
        let mut builder = Builder {
            source,
            boxes: std::mem::take(&mut self.boxes),
            node_boxes: std::mem::take(&mut self.node_boxes),
            blocked: None,
            reused: std::collections::BTreeSet::new(),
            parent_mode: Some(mode),
            depth,
        };
        let mut added = Vec::new();
        let mut failed = false;
        for (&(node, kind), anchor) in inserting.iter().zip(anchors) {
            if kind == Insert::Space {
                continue;
            }
            let NodeData::Element(data) = source.node(node) else {
                continue;
            };
            let Some(id) = builder.build_element(node, own(data), ParentContext::Flow) else {
                continue;
            };
            builder.set_parents(id, Some(parent));
            // (Orthogonal flows inside are split and mapped by `prepare_subtree` afterwards.)
            let at = insertion_point(&builder.boxes, &children, anchor)
                .filter(|_| simple_child(builder.b(id)));
            match at {
                Some(at) => {
                    children.insert(at, id);
                    edits.push((at, None));
                }
                None => failed = true,
            }
            added.push(id);
        }
        self.boxes = builder.boxes;
        self.node_boxes = builder.node_boxes;
        if failed {
            // Not what was checked (it should not happen): the new boxes go, the removed
            // ones stay as they were, and the caller rebuilds the subtree.
            for &id in &added {
                for g in self.subtree(id) {
                    self.forget(g);
                }
            }
            for (at, removed) in edits.into_iter().rev() {
                match removed {
                    Some(id) => children.insert(at, id),
                    None => {
                        children.remove(at);
                    }
                }
            }
            self.boxes[parent.index()].children = children;
            return None;
        }
        for &g in &garbage {
            self.forget(g);
        }
        self.boxes[parent.index()].children = children;
        self.boxes[parent.index()].stamp = next_stamp();
        self.garbage += garbage.len();
        Some(Spliced {
            added,
            removed: gone,
            garbage,
        })
    }

    /// The boxes of `removed` nodes, each a simple child of `parent` (nodes without boxes
    /// are text or `display: none`), or `None` when one is not.
    fn removed_boxes<S: LayoutSource + ?Sized>(
        &self,
        source: &S,
        parent: BoxId,
        removed: &[NodeKey],
    ) -> Option<Vec<BoxId>> {
        let mut gone = Vec::new();
        for &node in removed {
            match self.boxes_of(node) {
                [] => match source.node(node) {
                    NodeData::Text(_) => {}
                    NodeData::Element(data)
                        if data.style.reset.display.is_none() && data.pseudo.is_none() => {}
                    NodeData::Element(_) => return None,
                },
                &[id] => {
                    let b = self.get(id);
                    if b.parent != Some(parent) || !simple_child(b) {
                        return None;
                    }
                    gone.push(id);
                }
                _ => return None,
            }
        }
        Some(gone)
    }

    /// What each inserted node adds (elements generating one simple box, collapsible white
    /// space; `display: none` adds nothing), or `None` when one is not simple.
    fn insertions<S: LayoutSource + ?Sized>(
        &self,
        source: &S,
        parent_node: NodeKey,
        parent_style: &ComputedValues,
        inserted: &[NodeKey],
    ) -> Option<Vec<(NodeKey, Insert)>> {
        let mut inserting = Vec::new();
        for &node in inserted {
            if source.parent(node) != Some(parent_node) || !self.boxes_of(node).is_empty() {
                return None;
            }
            match source.node(node) {
                NodeData::Text(text) => {
                    if !is_collapsible_whitespace(text, parent_style) {
                        return None;
                    }
                    inserting.push((node, Insert::Space));
                }
                NodeData::Element(data) => {
                    let style = &data.style;
                    let display = style.reset.display;
                    if display.is_none() {
                        continue;
                    }
                    let out_of_flow = style.is_floated() || style.is_absolutely_positioned();
                    let inline = matches!(
                        display,
                        Display::Normal {
                            outside: DisplayOutside::Inline | DisplayOutside::RunIn,
                            ..
                        }
                    );
                    if data.pseudo.is_some()
                        || display == Display::Contents
                        || display.is_list_item()
                        || is_table_internal(display)
                        || matches!(data.kind, ElementKind::LineBreak)
                        || (inline && !out_of_flow)
                    {
                        return None;
                    }
                    let kind = if out_of_flow {
                        Insert::OutOfFlow
                    } else {
                        Insert::Block
                    };
                    inserting.push((node, kind));
                }
            }
        }
        Some(inserting)
    }

    /// `inserting` in the order to insert it, and the child of `parent` each goes right after
    /// (`None`: first). `None` when one of them has no known place.
    fn place<S: LayoutSource + ?Sized>(
        &self,
        source: &S,
        parent: BoxId,
        inserting: Vec<(NodeKey, Insert)>,
    ) -> Option<Placed> {
        let mut placed = inserting
            .into_iter()
            .map(|inserted| {
                let (anchor, distance) = self.anchor(source, parent, inserted.0)?;
                let anchor = match anchor {
                    Anchor::First => None,
                    Anchor::After(id) => Some(id),
                };
                Some((distance, (inserted, anchor)))
            })
            .collect::<Option<Vec<_>>>()?;
        // Each goes right after its anchor: of those with the same one, the last comes first.
        placed.sort_by_key(|&(distance, _)| std::cmp::Reverse(distance));
        Some(placed.into_iter().map(|(_, placed)| placed).unzip())
    }

    /// Where a new child `node` of `parent` goes: after the last box of its nearest
    /// earlier sibling that has any, or first; `None` when that is not known or not a child
    /// of `parent`. With how many siblings that sibling (or the start) is before `node`.
    fn anchor<S: LayoutSource + ?Sized>(
        &self,
        source: &S,
        parent: BoxId,
        node: NodeKey,
    ) -> Option<(Anchor, usize)> {
        let mut at = source.previous_sibling(node)?;
        let mut distance = 0;
        while let Some(before) = at {
            distance += 1;
            match self.boxes_of(before) {
                [] => {
                    if let NodeData::Element(data) = source.node(before)
                        && data.style.reset.display == Display::Contents
                    {
                        return None;
                    }
                    at = source.previous_sibling(before)?;
                }
                ids => {
                    let last = *ids.last()?;
                    return (self.get(last).parent == Some(parent))
                        .then_some((Anchor::After(last), distance));
                }
            }
        }
        Some((Anchor::First, distance))
    }

    /// Whether the splice makes what building the children afresh makes: anonymous
    /// blocks (runs of inline content) neither merge nor take in what changed, and the
    /// children keep a block-level box of their own (without one, a build makes `parent`
    /// hold its inline-level and out-of-flow children itself, with no anonymous blocks).
    ///
    /// A run of inline content takes in the white space right before it in the source,
    /// and the out-of-flow boxes after that white space (CSS 2.1 §9.2.1.1), which a box
    /// list does not show: a change right before a run (out-of-flow boxes looked past) is
    /// simple only when no text lies between the change and the box before it.
    fn check_splice<S: LayoutSource + ?Sized>(
        &self,
        source: &S,
        parent: BoxId,
        gone: &[BoxId],
        inserting: &[(NodeKey, Insert)],
        anchors: &[Option<BoxId>],
    ) -> Option<()> {
        let original = &self.get(parent).children;
        // One child added or removed (the usual change): checked on the list as it is.
        match (gone, inserting, anchors) {
            (&[id], [], []) => {
                let at = original.iter().rposition(|&c| c == id)?;
                if at > 0 && self.anonymous(original[at - 1]) {
                    return None;
                }
                if let Some(run) = self.run_at(&original[at + 1..]) {
                    // The source from the in-flow box before the removed one to the run
                    // holds no text: what lay between them stays out of the run.
                    let first = self.first_node(run)?;
                    if source.parent(first) != self.get(parent).node
                        || self.text_since_flow_box(source, first, &original[..at])?
                    {
                        return None;
                    }
                }
                let fits = original
                    .iter()
                    .any(|&c| c != id && self.makes_block_children(c));
                return fits.then_some(());
            }
            ([], &[(node, kind)], &[anchor]) => {
                let at = insertion_point(&self.boxes, original, anchor)?;
                let before = at.checked_sub(1).map(|i| original[i]);
                let first =
                    anchor.is_none() && original.first().is_some_and(|&c| self.anonymous(c));
                if first || (kind == Insert::OutOfFlow && before.is_some_and(|c| self.anonymous(c)))
                {
                    return None;
                }
                if self.run_at(&original[at..]).is_some() {
                    // White space starts the run where it is; a box goes before the run
                    // when no text lies between it and the in-flow box before it.
                    if kind == Insert::Space
                        || self.text_since_flow_box(source, node, &original[..at])?
                    {
                        return None;
                    }
                }
                let fits =
                    kind == Insert::Block || original.iter().any(|&c| self.makes_block_children(c));
                return fits.then_some(());
            }
            _ => {}
        }
        let mut children = original.clone();
        for &id in gone {
            let at = children.iter().rposition(|&c| c == id)?;
            if (at > 0 && self.anonymous(children[at - 1]))
                || self.run_at(&children[at + 1..]).is_some()
            {
                return None;
            }
            children.remove(at);
        }
        for (&(_, kind), &anchor) in inserting.iter().zip(anchors) {
            let at = insertion_point(&self.boxes, &children, anchor)?;
            if !self.insertion_fits(&children, at, kind, anchor.is_none()) {
                return None;
            }
            match kind {
                Insert::Block => children.insert(at, PLACEHOLDER),
                Insert::OutOfFlow => children.insert(at, PLACEHOLDER_OUT),
                Insert::Space => {}
            }
        }
        children
            .iter()
            .any(|&c| self.makes_block_children(c))
            .then_some(())
    }

    /// Whether a box of `kind` inserted at `at` among `children` (first: after the
    /// `::before` and marker boxes) leaves the anonymous blocks as a build makes them
    /// (with no run of inline content after it, which might take in what lies before).
    fn insertion_fits(&self, children: &[BoxId], at: usize, kind: Insert, first: bool) -> bool {
        let before = at.checked_sub(1).map(|i| children[i]);
        let fails = (kind == Insert::OutOfFlow && before.is_some_and(|id| self.anonymous(id)))
            || self.run_at(&children[at..]).is_some()
            || (first && children.first().is_some_and(|&id| self.anonymous(id)));
        !fails
    }

    /// Whether the text box `id` taking `text` leaves the boxes as a build makes them:
    /// white space that a build dropped (a box left out of the tree) is not, nor text
    /// turning into white space that leaves its anonymous parent (an anonymous block,
    /// table cell or flex item around a run) holding only white space and out-of-flow
    /// boxes, which a build drops.
    pub(crate) fn keeps_boxes_for_text(&self, id: BoxId, text: &str) -> bool {
        let b = self.get(id);
        let BoxKind::Text(current) = &b.kind else {
            return true;
        };
        let Some(parent) = b.parent else {
            return false;
        };
        if !is_collapsible_whitespace(text, &b.style)
            || is_collapsible_whitespace(current, &b.style)
        {
            return true;
        }
        let p = self.get(parent);
        p.node.is_some()
            || p.children.iter().any(|&c| {
                let other = self.get(c);
                c != id
                    && !other.is_out_of_flow()
                    && !matches!(&other.kind, BoxKind::Text(t) if is_collapsible_whitespace(t, &other.style))
            })
    }

    /// Whether `id` is an anonymous box (not a placeholder).
    fn anonymous(&self, id: BoxId) -> bool {
        !is_placeholder(id) && self.get(id).node.is_none()
    }

    /// The first of `children` that is not out of flow when it is an anonymous box (a run
    /// of inline content, which takes in what lies right before it).
    fn run_at(&self, children: &[BoxId]) -> Option<BoxId> {
        children
            .iter()
            .copied()
            .find(|&c| c != PLACEHOLDER_OUT && (c == PLACEHOLDER || !self.get(c).is_out_of_flow()))
            .filter(|&c| self.anonymous(c))
    }

    /// The node of the first box in the anonymous box `id` (looking through anonymous
    /// boxes), or `None` when it has none.
    fn first_node(&self, mut id: BoxId) -> Option<NodeKey> {
        loop {
            let b = self.get(id);
            if let Some(node) = b.node {
                return Some(node);
            }
            id = *b.children.first()?;
        }
    }

    /// Whether a text node lies in `source` between `node` and the node of the last of
    /// `before` (the children before it) that is not out of flow, or the first child when
    /// there is none: the out-of-flow boxes after that box may have come with white space
    /// before them that a build dropped. `None` when that is not known (the box is
    /// anonymous or not found, or the source cannot tell siblings).
    fn text_since_flow_box<S: LayoutSource + ?Sized>(
        &self,
        source: &S,
        node: NodeKey,
        before: &[BoxId],
    ) -> Option<bool> {
        let until = match before
            .iter()
            .rev()
            .find(|&&c| !self.get(c).is_out_of_flow())
        {
            Some(&c) => Some(self.get(c).node?),
            None => None,
        };
        let mut at = source.previous_sibling(node)?;
        while let Some(earlier) = at {
            if Some(earlier) == until {
                return Some(false);
            }
            if matches!(source.node(earlier), NodeData::Text(_)) {
                return Some(true);
            }
            at = source.previous_sibling(earlier)?;
        }
        until.is_none().then_some(false)
    }

    /// Whether child `id` makes its block container hold block-level children: an
    /// in-flow block-level box that is not an anonymous block around inline content.
    fn makes_block_children(&self, id: BoxId) -> bool {
        if is_placeholder(id) {
            return id == PLACEHOLDER;
        }
        let b = self.get(id);
        b.is_block_level_in_flow() && !(b.node.is_none() && b.kind == BoxKind::Block)
    }

    /// `id` and every box below it (markers included).
    fn subtree(&self, id: BoxId) -> Vec<BoxId> {
        subtree_of(&self.boxes, id)
    }

    /// Make `id` an unused box: off its node's list, with no children.
    fn forget(&mut self, id: BoxId) {
        if let Some(key) = self.boxes[id.index()].node
            && let Some(ids) = self.node_boxes.get_mut(&key)
        {
            ids.retain(|&b| b != id);
            if ids.is_empty() {
                self.node_boxes.remove(&key);
            }
        }
        let style = self.boxes[id.index()].style.clone();
        self.boxes[id.index()] = dead_box(&style);
    }

    /// The `overflow` propagated to the viewport.
    #[must_use]
    pub const fn viewport_overflow(&self) -> &ViewportOverflow {
        &self.viewport
    }

    /// The root writing mode (the document is laid out in its logical frame).
    #[must_use]
    pub const fn writing_mode(&self) -> WritingMode {
        self.writing_mode
    }

    /// Whether styles are stored mapped into logical frames (a vertical root, or a box
    /// orthogonal to its parent): a style change then rebuilds the tree to map it.
    #[must_use]
    pub const fn maps_frames(&self) -> bool {
        self.orthogonal || self.writing_mode.is_vertical()
    }

    /// The writing mode of the frame `id` lays out in, which its style is mapped to: its
    /// nearest orthogonal ancestor's (else the root's), or for an absolutely positioned box
    /// the frame its containing block places it in (`Frames`).
    #[must_use]
    pub fn frame_of(&self, id: BoxId) -> WritingMode {
        if !self.orthogonal {
            return self.writing_mode;
        }
        self.frames_around(id).own(self.get(id))
    }

    /// The frames boxes lay out in where `id` sits (below its parent).
    fn frames_around(&self, id: BoxId) -> Frames {
        let mut ancestors = Vec::new();
        let mut current = self.get(id).parent;
        while let Some(p) = current {
            ancestors.push(p);
            current = self.get(p).parent;
        }
        let mut frames = Frames::uniform(self.writing_mode);
        for &ancestor in ancestors.iter().rev() {
            let b = self.get(ancestor);
            frames = frames.below(b, frames.own(b));
        }
        frames
    }

    /// Splits orthogonal flows in, and maps the styles of, the subtree at `id` built anew
    /// (physical styles) under its parent's frame; boxes in `kept` (and their subtrees) are
    /// prepared already.
    pub(crate) fn prepare_subtree(&mut self, id: BoxId, kept: &std::collections::BTreeSet<BoxId>) {
        // (Before any orthogonal flow, every frame is the root's.)
        let frames = if self.orthogonal {
            self.frames_around(id)
        } else {
            Frames::uniform(self.writing_mode)
        };
        let split = prepare_box(&mut self.boxes, id, frames, kept);
        self.orthogonal |= split;
        if self.maps_frames() {
            map_frames(&mut self.boxes, id, frames, kept);
        }
    }

    /// The root box.
    #[must_use]
    pub const fn root(&self) -> Option<BoxId> {
        self.root
    }

    /// A box.
    ///
    /// # Panics
    ///
    /// Panics on an id from another tree.
    #[must_use]
    pub fn get(&self, id: BoxId) -> &LayoutBox {
        &self.boxes[id.index()]
    }

    /// Number of boxes.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.boxes.len()
    }

    /// Whether the tree has no boxes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.boxes.is_empty()
    }

    /// The boxes generated by a node (several for split inline boxes).
    #[must_use]
    pub fn boxes_of(&self, node: NodeKey) -> &[BoxId] {
        self.node_boxes.get(&node).map_or(&[], Vec::as_slice)
    }

    /// Mutable access for in-place style updates.
    pub(crate) fn get_mut(&mut self, id: BoxId) -> &mut LayoutBox {
        &mut self.boxes[id.index()]
    }

    /// A debug outline of the tree.
    #[must_use]
    pub fn dump(&self) -> String {
        let mut out = String::new();
        if let Some(root) = self.root {
            self.dump_box(root, 0, &mut out);
        }
        out
    }

    fn dump_box(&self, id: BoxId, depth: usize, out: &mut String) {
        use std::fmt::Write as _;
        let b = self.get(id);
        let kind = match &b.kind {
            BoxKind::Text(text) => format!("Text({text:?})"),
            other => format!("{other:?}"),
        };
        let _ = writeln!(
            out,
            "{:indent$}{kind}{}{}{}",
            "",
            if b.node.is_none() { " anon" } else { "" },
            if b.inline_content { " ifc" } else { "" },
            if b.inline_level { " inline-level" } else { "" },
            indent = depth * 2
        );
        if let Some(marker) = b.outside_marker {
            let _ = writeln!(
                out,
                "{:indent$}(outside marker)",
                "",
                indent = depth * 2 + 2
            );
            self.dump_box(marker, depth + 2, out);
        }
        for &child in &b.children {
            self.dump_box(child, depth + 1, out);
        }
    }
}

/// Where a box is being generated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParentContext {
    /// A block container or inline box.
    Flow,
    /// A flex or grid container (children are blockified).
    FlexOrGrid,
    /// A table structure.
    Table,
}

struct Builder<'s, S: LayoutSource + ?Sized> {
    source: &'s S,
    boxes: Vec<LayoutBox>,
    node_boxes: BTreeMap<NodeKey, Vec<BoxId>>,
    /// When rebuilding a subtree: the nodes whose boxes must be built afresh (the changed
    /// nodes and their ancestors). Other elements keep their existing box and subtree.
    blocked: Option<&'s std::collections::BTreeSet<NodeKey>>,
    /// Existing boxes kept with their subtrees.
    reused: std::collections::BTreeSet<BoxId>,
    /// The writing mode of the box whose children are being built (`None` for the root).
    parent_mode: Option<WritingMode>,
    /// How many elements' boxes hold the one being built, its own included.
    depth: u16,
}

/// A child of an element in box generation terms (after `display: contents` flattening).
#[derive(Clone)]
enum Item {
    Element(NodeKey, OwnedElement),
    Text(NodeKey, Arc<str>),
}

/// The anonymous style for a box of `display` inheriting from `parent`.
fn anonymous_style(parent: &ComputedValues, display: Display) -> ComputedValues {
    let mut reset = ComputedValues::initial_reset();
    if reset.display != display {
        Arc::make_mut(&mut reset).display = display;
    }
    ComputedValues {
        inherited: parent.inherited.clone(),
        reset,
        custom: parent.custom.clone(),
        inherits_reset: false,
    }
}

/// Splits every box whose writing mode is orthogonal to its parent's (vertical in a
/// horizontal frame, or the reverse) into the box, which keeps its node, style and place in
/// the parent, and an anonymous child of the box's formatting kind holding its contents (CSS
/// Writing Modes 4 §7.3: an orthogonal flow establishes an independent formatting context).
/// Styles are still physical. `frames` are those below `id`. An absolutely positioned box
/// is orthogonal to the frame its containing block places it in, which may lie outside the
/// flow it sits in ([`Frames`]). Returns whether any box was split.
fn split_orthogonal(
    boxes: &mut Vec<LayoutBox>,
    id: BoxId,
    frames: Frames,
    skip: &std::collections::BTreeSet<BoxId>,
) -> bool {
    let mut split = false;
    let children = boxes[id.index()].children.clone();
    for child in children {
        if skip.contains(&child) {
            continue;
        }
        split |= prepare_box(boxes, child, frames, skip);
    }
    split
}

/// Splits `id` (sitting where boxes lay out in `frames`) when it is orthogonal to its
/// frame, and the orthogonal boxes below it. Returns whether any box was split.
fn prepare_box(
    boxes: &mut Vec<LayoutBox>,
    id: BoxId,
    frames: Frames,
    skip: &std::collections::BTreeSet<BoxId>,
) -> bool {
    let own = frames.own(&boxes[id.index()]);
    let split = split_box(boxes, id, own);
    let below = frames.below(&boxes[id.index()], own);
    let inner = split.map_or(id, |(inner, _)| inner);
    split_orthogonal(boxes, inner, below, skip) || split.is_some()
}

/// The frames boxes lay out in below some box: in-flow boxes in their flow's, absolutely
/// positioned boxes in the frame their containing block places them in (the frame that
/// box lays out in itself: an orthogonal box places them in its parent's frame, as their
/// static positions come out of its contents mapped). They differ only inside orthogonal
/// flows, for positioned boxes whose containing block lies outside the flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Frames {
    flow: WritingMode,
    absolute: WritingMode,
    fixed: WritingMode,
}

impl Frames {
    const fn uniform(mode: WritingMode) -> Self {
        Self {
            flow: mode,
            absolute: mode,
            fixed: mode,
        }
    }

    /// The frame box `b` lays out in.
    fn own(self, b: &LayoutBox) -> WritingMode {
        if self.flow == self.absolute && self.flow == self.fixed {
            return self.flow;
        }
        if !b.style.is_absolutely_positioned() {
            self.flow
        } else if b.style.reset.position == Position::Fixed {
            self.fixed
        } else {
            self.absolute
        }
    }

    /// The frames below box `b`, which lays out in `own`.
    fn below(self, b: &LayoutBox, own: WritingMode) -> Self {
        let flow = b.orthogonal.map_or(own, |o| o.inner);
        if flow == own && self.absolute == own && self.fixed == own {
            return Self::uniform(own);
        }
        let (absolute, fixed) = holds_positioned(b);
        Self {
            flow,
            absolute: if absolute { own } else { self.absolute },
            fixed: if fixed { own } else { self.fixed },
        }
    }
}

/// Whether box `b` is the containing block of the absolutely positioned and of the fixed
/// boxes below it (as `engine::positioned::is_containing_block_for` decides, for the boxes
/// whose layout places positioned boxes).
fn holds_positioned(b: &LayoutBox) -> (bool, bool) {
    if !matches!(
        b.kind,
        BoxKind::Block | BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::Cell
    ) {
        return (false, false);
    }
    let fixed = positions_fixed(&b.style);
    (fixed || b.style.is_positioned(), fixed)
}

/// Whether a box of `style` holds fixed boxes (a transform, or layout or paint
/// containment).
pub(crate) fn positions_fixed(style: &ComputedValues) -> bool {
    use bmux_css::properties::values::Contain;
    !style.reset.transform.is_empty()
        || style.containment() & (Contain::LAYOUT | Contain::PAINT) != 0
}

/// Splits `id` when its writing mode lays out in another frame than `frame` (orthogonal to
/// it, or parallel but flowing the other way): its contents move to a new anonymous child,
/// returned with the box's writing mode.
fn split_box(
    boxes: &mut Vec<LayoutBox>,
    id: BoxId,
    frame: WritingMode,
) -> Option<(BoxId, WritingMode)> {
    let b = &boxes[id.index()];
    let mode = b.style.inherited.writing_mode;
    let candidate = b.node.is_some()
        && b.orthogonal.is_none()
        && matches!(
            b.kind,
            BoxKind::Block | BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::Cell
        )
        && !crate::writing::same_frame(mode, frame);
    if !candidate {
        return None;
    }
    let inner = BoxId(boxes.len().try_into().unwrap_or(u32::MAX));
    let outer = &mut boxes[id.index()];
    // A table cell stays a cell in its row; its contents are a block container.
    let kind = if outer.kind == BoxKind::Cell {
        BoxKind::Block
    } else {
        std::mem::replace(&mut outer.kind, BoxKind::Block)
    };
    let contents = LayoutBox {
        kind,
        node: None,
        pseudo: None,
        style: contents_style(&outer.style),
        parent: Some(id),
        children: std::mem::replace(&mut outer.children, vec![inner]),
        inline_content: std::mem::take(&mut outer.inline_content),
        inline_level: false,
        split: InlineSplit::default(),
        spans: TableSpans::default(),
        outside_marker: outer.outside_marker.take(),
        orthogonal: None,
        stamp: next_stamp(),
        depth: outer.depth,
    };
    // The box's children are now the contents box alone.
    outer.stamp = next_stamp();
    outer.orthogonal = Some(Orthogonal {
        outer: frame,
        inner: mode,
    });
    for &grandchild in contents
        .children
        .iter()
        .chain(contents.outside_marker.iter())
    {
        boxes[grandchild.index()].parent = Some(inner);
    }
    boxes.push(contents);
    Some((inner, mode))
}

/// The style of the anonymous box holding an orthogonal box's contents: inherited from the
/// box, with its formatting (display type, flex / grid / multi-column / table properties)
/// and none of its box decorations, sizes or position (the box keeps those).
pub(crate) fn contents_style(style: &ComputedValues) -> ComputedValues {
    let mut out = anonymous_style(style, style.reset.display.blockify());
    let r = Arc::make_mut(&mut out.reset);
    let p = &style.reset;
    r.flex_direction = p.flex_direction;
    r.flex_wrap = p.flex_wrap;
    r.flex_line_count = p.flex_line_count;
    r.justify_content = p.justify_content;
    r.align_content = p.align_content;
    r.align_items = p.align_items;
    r.justify_items = p.justify_items;
    r.row_gap.clone_from(&p.row_gap);
    r.column_gap.clone_from(&p.column_gap);
    r.grid_template_columns.clone_from(&p.grid_template_columns);
    r.grid_template_rows.clone_from(&p.grid_template_rows);
    r.grid_template_areas.clone_from(&p.grid_template_areas);
    r.grid_auto_columns.clone_from(&p.grid_auto_columns);
    r.grid_auto_rows.clone_from(&p.grid_auto_rows);
    r.grid_auto_flow = p.grid_auto_flow;
    r.table_layout = p.table_layout;
    r.column_count = p.column_count;
    r.column_width = p.column_width;
    r.column_fill = p.column_fill;
    r.column_rule_style = p.column_rule_style;
    r.column_rule_width.clone_from(&p.column_rule_width);
    r.column_rule_color.clone_from(&p.column_rule_color);
    r.unicode_bidi = p.unicode_bidi;
    out
}

/// Maps every box's style into the logical frame it lays out in, from `frames` where `id`
/// sits: an orthogonal box's own writing mode for its contents, a positioned box's
/// containing block's frame for it.
fn map_frames(
    boxes: &mut [LayoutBox],
    id: BoxId,
    frames: Frames,
    skip: &std::collections::BTreeSet<BoxId>,
) {
    let b = &mut boxes[id.index()];
    let frame = frames.own(b);
    let inner = frames.below(b, frame);
    if frame.is_vertical() {
        b.style = crate::writing::logical_style(&b.style, frame);
        if let BoxKind::Replaced(content) = &mut b.kind {
            // Natural sizes are physical: the natural height is the inline size here.
            *content = logical_replaced(*content);
        }
    }
    let children: Vec<BoxId> = b
        .children
        .iter()
        .chain(b.outside_marker.iter())
        .copied()
        .filter(|child| !skip.contains(child))
        .collect();
    for child in children {
        map_frames(boxes, child, inner, skip);
    }
}

/// A replaced element's natural dimensions in a vertical frame (width and height
/// swapped, the ratio inverted), as its style's sizes are mapped there. It lays out in that
/// frame and maps back, so it paints unrotated at its physical size.
fn logical_replaced(content: ReplacedContent) -> ReplacedContent {
    ReplacedContent {
        natural_width: content.natural_height,
        natural_height: content.natural_width,
        natural_ratio: content
            .natural_ratio
            .and_then(|r| (r > 0.0).then_some(1.0 / r)),
        text_baseline: content.text_baseline,
    }
}

fn is_collapsible_whitespace(text: &str, style: &ComputedValues) -> bool {
    match style.inherited.white_space_collapse {
        WhiteSpaceCollapse::Collapse | WhiteSpaceCollapse::Discard => text
            .chars()
            .all(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')),
        WhiteSpaceCollapse::PreserveBreaks => text.chars().all(|c| matches!(c, ' ' | '\t' | '\r')),
        _ => text.is_empty(),
    }
}

/// Where an inserted child's box goes.
enum Anchor {
    /// First (after `::before` and marker boxes).
    First,
    /// Right after this box.
    After(BoxId),
}

/// `id` and every box below it in `boxes` (markers included).
fn subtree_of(boxes: &[LayoutBox], id: BoxId) -> Vec<BoxId> {
    let mut out = Vec::new();
    let mut stack = vec![id];
    while let Some(g) = stack.pop() {
        let b = &boxes[g.index()];
        stack.extend(b.children.iter().copied());
        stack.extend(b.outside_marker);
        out.push(g);
    }
    out
}

/// What an inserted node adds to a block container's children.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Insert {
    /// A block-level box.
    Block,
    /// A float or absolutely positioned box.
    OutOfFlow,
    /// Collapsible white space (no box).
    Space,
}

/// A box id standing for a block-level box about to be inserted.
const PLACEHOLDER: BoxId = BoxId(u32::MAX);

/// A box id standing for an out-of-flow box about to be inserted.
const PLACEHOLDER_OUT: BoxId = BoxId(u32::MAX - 1);

/// Whether `id` stands for a box about to be inserted.
const fn is_placeholder(id: BoxId) -> bool {
    id.0 >= PLACEHOLDER_OUT.0
}

/// Where a box inserted after `anchor` (or first, after `::before` and marker boxes)
/// goes among `children` (placeholders count as inserted boxes).
fn insertion_point(
    boxes: &[LayoutBox],
    children: &[BoxId],
    anchor: Option<BoxId>,
) -> Option<usize> {
    anchor.map_or_else(
        || {
            Some(
                children
                    .iter()
                    .take_while(|&&c| {
                        !is_placeholder(c)
                            && matches!(
                                boxes[c.index()].pseudo,
                                Some(PseudoKind::Before | PseudoKind::Marker)
                            )
                    })
                    .count(),
            )
        },
        // Anchors are usually near the end (children appended).
        |anchor| children.iter().rposition(|&c| c == anchor).map(|at| at + 1),
    )
}

/// Nodes to insert, in that order, and the box each goes right after (`None`: first).
type Placed = (Vec<(NodeKey, Insert)>, Vec<Option<BoxId>>);

/// What [`BoxTree::splice_children`] changed.
pub(crate) struct Spliced {
    /// The roots of the new subtrees.
    pub added: Vec<BoxId>,
    /// The children removed.
    pub removed: Vec<BoxId>,
    /// The boxes left unused.
    pub garbage: Vec<BoxId>,
}

/// Whether a box can be added to or removed from a block container's block-level children
/// alone: one block-level or out-of-flow box of an element, not numbered by its siblings.
fn simple_child(b: &LayoutBox) -> bool {
    let generated = b.node.is_none() || b.pseudo.is_some();
    !generated
        && (b.is_block_level_in_flow() || b.is_out_of_flow())
        && b.outside_marker.is_none()
        && !b.style.reset.display.is_list_item()
        && matches!(
            b.kind,
            BoxKind::Block | BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::Replaced(_)
        )
}

/// Whether a display is a table-internal type that needs a table parent.
const fn is_table_internal(display: Display) -> bool {
    matches!(
        display,
        Display::Internal(
            DisplayInternal::TableRowGroup
                | DisplayInternal::TableHeaderGroup
                | DisplayInternal::TableFooterGroup
                | DisplayInternal::TableRow
                | DisplayInternal::TableCell
                | DisplayInternal::TableColumnGroup
                | DisplayInternal::TableColumn
                | DisplayInternal::TableCaption
        )
    )
}

impl<S: LayoutSource + ?Sized> Builder<'_, S> {
    fn push(&mut self, mut b: LayoutBox) -> BoxId {
        b.stamp = next_stamp();
        let id = BoxId(u32::try_from(self.boxes.len()).unwrap_or(u32::MAX));
        if let Some(node) = b.node {
            self.node_boxes.entry(node).or_default().push(id);
        }
        self.boxes.push(b);
        id
    }

    fn new_box(
        &mut self,
        kind: BoxKind,
        node: Option<NodeKey>,
        style: ComputedValues,
        inline_level: bool,
    ) -> BoxId {
        self.push(LayoutBox {
            kind,
            node,
            pseudo: None,
            style,
            parent: None,
            children: Vec::new(),
            inline_content: false,
            inline_level,
            split: InlineSplit::default(),
            spans: TableSpans::default(),
            outside_marker: None,
            orthogonal: None,
            stamp: 0,
            depth: self.depth,
        })
    }

    fn b(&self, id: BoxId) -> &LayoutBox {
        &self.boxes[id.index()]
    }

    /// The existing box of an unchanged element whose box and subtree a subtree rebuild
    /// keeps: its single box, one whose generation depends on nothing but the element and
    /// its own subtree (not an inline box, split around block-level descendants, nor table
    /// internals regrouped by their parent).
    fn reusable(&self, node: NodeKey) -> Option<BoxId> {
        let blocked = self.blocked?;
        if blocked.contains(&node) {
            return None;
        }
        let &[id] = self.node_boxes.get(&node)?.as_slice() else {
            return None;
        };
        let b = self.b(id);
        // Moved to another depth, its subtree may reach too deep now (or no longer).
        if b.depth != self.depth + 1 {
            return None;
        }
        // A marker the engine numbered counts the item's siblings.
        let numbered = b
            .outside_marker
            .iter()
            .chain(b.children.first())
            .any(|&m| self.b(m).pseudo == Some(PseudoKind::Marker) && self.b(m).node.is_none());
        (b.pseudo.is_none()
            && !numbered
            && b.parent.is_some()
            && matches!(
                b.kind,
                BoxKind::Block
                    | BoxKind::Flex
                    | BoxKind::Grid
                    | BoxKind::Table
                    | BoxKind::Cell
                    | BoxKind::Caption
                    | BoxKind::Replaced(_)
                    | BoxKind::LineBreak
            ))
        .then_some(id)
    }

    fn bm(&mut self, id: BoxId) -> &mut LayoutBox {
        &mut self.boxes[id.index()]
    }

    fn set_parents(&mut self, id: BoxId, parent: Option<BoxId>) {
        self.bm(id).parent = parent;
        if self.reused.contains(&id) {
            return;
        }
        let children = self.b(id).children.clone();
        for child in children {
            self.set_parents(child, Some(id));
        }
        if let Some(marker) = self.b(id).outside_marker {
            self.set_parents(marker, Some(id));
        }
    }

    /// Whether elements below the current one get no boxes of their own.
    const fn too_deep(&self) -> bool {
        self.depth >= MAX_DEPTH
    }

    fn build_root(&mut self, node: NodeKey) -> Option<BoxId> {
        let NodeData::Element(data) = self.source.node(node) else {
            return None;
        };
        let data = own(data);
        let mut style = data.style.clone();
        if style.reset.display == Display::Contents {
            Arc::make_mut(&mut style.reset).display = Display::BLOCK;
        }
        if style.reset.display.is_none() {
            return None;
        }
        // The root is always block-level.
        let display = style.reset.display.blockify();
        if display != style.reset.display {
            Arc::make_mut(&mut style.reset).display = display;
        }
        let data = OwnedElement { style, ..data };
        let parent_style = data.style.clone();
        let id = self.build_element(node, data, ParentContext::Flow)?;
        // A root that is table-internal gets wrapped like anywhere else.
        let fixed = self.fixup_table_parents(vec![id], &parent_style, false);
        fixed.into_iter().next()
    }

    /// The box-generating children of `node`, flattening `display: contents` (and all but
    /// replaced elements and line breaks below the deepest level) and dropping
    /// `display: none`.
    fn collect_items(&self, node: NodeKey) -> Vec<Item> {
        let mut out = Vec::new();
        let mut waiting = Vec::new();
        self.source.children(node, &mut waiting);
        waiting.reverse();
        let mut children = Vec::new();
        while let Some(child) = waiting.pop() {
            match self.source.node(child) {
                NodeData::Text(text) => {
                    if !text.is_empty() {
                        out.push(Item::Text(child, Arc::from(text)));
                    }
                }
                NodeData::Element(data) => {
                    let display = data.style.reset.display;
                    let flat = match data.kind {
                        ElementKind::Normal => display == Display::Contents || self.too_deep(),
                        ElementKind::LineBreak => display == Display::Contents,
                        ElementKind::Replaced(_) => false,
                    };
                    if display.is_none() {
                        continue;
                    }
                    if flat {
                        children.clear();
                        self.source.children(child, &mut children);
                        waiting.extend(children.iter().rev());
                    } else {
                        out.push(Item::Element(child, own(data)));
                    }
                }
            }
        }
        out
    }

    /// Builds the boxes for the children of `node`, whose style is `style`.
    fn build_children(
        &mut self,
        node: NodeKey,
        style: &ComputedValues,
        context: ParentContext,
    ) -> Vec<BoxId> {
        let items = self.collect_items(node);
        let outer = self.parent_mode.replace(style.inherited.writing_mode);
        let mut boxes = Vec::with_capacity(items.len());
        for item in items {
            match item {
                Item::Text(key, text) => {
                    boxes.push(self.new_box(
                        BoxKind::Text(text),
                        Some(key),
                        anonymous_style(style, Display::INLINE),
                        true,
                    ));
                }
                Item::Element(key, data) => {
                    if let Some(id) = self.reusable(key) {
                        self.reused.insert(id);
                        boxes.push(id);
                    } else if let Some(id) = self.build_element(key, data, context) {
                        boxes.push(id);
                    }
                }
            }
        }
        self.parent_mode = outer;
        boxes
    }

    /// Builds the box of an element with its subtree.
    fn build_element(
        &mut self,
        node: NodeKey,
        data: OwnedElement,
        context: ParentContext,
    ) -> Option<BoxId> {
        self.depth += 1;
        let built = self.build_element_box(node, data, context);
        self.depth -= 1;
        built
    }

    #[allow(clippy::too_many_lines)]
    // One dispatch over every display type.
    fn build_element_box(
        &mut self,
        node: NodeKey,
        data: OwnedElement,
        context: ParentContext,
    ) -> Option<BoxId> {
        let mut style = data.style;
        let mut display = style.reset.display;
        if display.is_none() {
            return None;
        }
        // Blockification (CSS Display §2.7). The cascade already does this for elements, but
        // pseudo-elements and hand-built styles may not.
        let blockify = context == ParentContext::FlexOrGrid
            || style.is_floated()
            || style.is_absolutely_positioned();
        if blockify && display != Display::Contents {
            display = display.blockify();
        }
        // An inline box whose writing mode differs from its parent's is an inline-block
        // (CSS Writing Modes 4 §3.1).
        if display == Display::INLINE
            && matches!(data.kind, ElementKind::Normal)
            && self
                .parent_mode
                .is_some_and(|mode| mode != style.inherited.writing_mode)
        {
            display = Display::Normal {
                outside: DisplayOutside::Inline,
                inside: DisplayInside::FlowRoot,
                list_item: false,
            };
        }
        if display != style.reset.display {
            Arc::make_mut(&mut style.reset).display = display;
        }
        let inline_level = matches!(
            display,
            Display::Normal {
                outside: DisplayOutside::Inline | DisplayOutside::RunIn,
                ..
            }
        );
        let id = match data.kind {
            ElementKind::Replaced(replaced) => {
                self.new_box(BoxKind::Replaced(replaced), Some(node), style, inline_level)
            }
            ElementKind::LineBreak => self.new_box(BoxKind::LineBreak, Some(node), style, true),
            ElementKind::Normal => match display {
                Display::None | Display::Contents => return None,
                Display::Normal {
                    inside, list_item, ..
                } => {
                    let inside = match inside {
                        DisplayInside::Ruby | DisplayInside::Math => DisplayInside::Flow,
                        other => other,
                    };
                    match inside {
                        DisplayInside::Flow if inline_level && !list_item => {
                            let id = self.new_box(BoxKind::Inline, Some(node), style.clone(), true);
                            let children = self.build_children(node, &style, ParentContext::Flow);
                            let children = self.fixup_table_parents(children, &style, true);
                            self.bm(id).children = children;
                            id
                        }
                        DisplayInside::Flow
                        | DisplayInside::FlowRoot
                        | DisplayInside::Ruby
                        | DisplayInside::Math => {
                            let id = self.new_box(
                                BoxKind::Block,
                                Some(node),
                                style.clone(),
                                inline_level,
                            );
                            let mut children =
                                self.build_children(node, &style, ParentContext::Flow);
                            if list_item {
                                self.add_marker(id, node, &style, &mut children);
                            }
                            self.finish_block_container(id, children);
                            id
                        }
                        DisplayInside::Flex | DisplayInside::Grid => {
                            let kind = if inside == DisplayInside::Flex {
                                BoxKind::Flex
                            } else {
                                BoxKind::Grid
                            };
                            let id = self.new_box(kind, Some(node), style.clone(), inline_level);
                            let mut children =
                                self.build_children(node, &style, ParentContext::FlexOrGrid);
                            if list_item {
                                self.add_marker(id, node, &style, &mut children);
                            }
                            let children = self.wrap_flex_items(children, &style);
                            self.bm(id).children = children;
                            id
                        }
                        DisplayInside::Table => {
                            let id = self.new_box(
                                BoxKind::Table,
                                Some(node),
                                style.clone(),
                                inline_level,
                            );
                            let children = self.build_children(node, &style, ParentContext::Table);
                            let children = self.fixup_table_children(children, &style);
                            self.bm(id).children = children;
                            id
                        }
                    }
                }
                Display::Internal(internal) => {
                    let (kind, child_context) = match internal {
                        DisplayInternal::TableRowGroup => {
                            (BoxKind::RowGroup(RowGroupKind::Body), ParentContext::Table)
                        }
                        DisplayInternal::TableHeaderGroup => (
                            BoxKind::RowGroup(RowGroupKind::Header),
                            ParentContext::Table,
                        ),
                        DisplayInternal::TableFooterGroup => (
                            BoxKind::RowGroup(RowGroupKind::Footer),
                            ParentContext::Table,
                        ),
                        DisplayInternal::TableRow => (BoxKind::Row, ParentContext::Table),
                        DisplayInternal::TableCell => (BoxKind::Cell, ParentContext::Flow),
                        DisplayInternal::TableColumnGroup => {
                            (BoxKind::ColumnGroup, ParentContext::Table)
                        }
                        DisplayInternal::TableColumn => (BoxKind::Column, ParentContext::Table),
                        DisplayInternal::TableCaption => (BoxKind::Caption, ParentContext::Flow),
                        // Ruby internals render as inline boxes.
                        _ => (BoxKind::Inline, ParentContext::Flow),
                    };
                    let id = self.new_box(
                        kind.clone(),
                        Some(node),
                        style.clone(),
                        kind == BoxKind::Inline,
                    );
                    self.bm(id).spans = data.spans;
                    if kind != BoxKind::Column {
                        let children = self.build_children(node, &style, child_context);
                        match kind {
                            BoxKind::Cell | BoxKind::Caption => {
                                self.finish_block_container(id, children);
                            }
                            BoxKind::Row => {
                                let children = self.wrap_runs(
                                    children,
                                    &style,
                                    |b| b.kind == BoxKind::Cell,
                                    &BoxKind::Cell,
                                    Display::Internal(DisplayInternal::TableCell),
                                );
                                self.bm(id).children = children;
                            }
                            BoxKind::RowGroup(_) => {
                                let children = self.wrap_runs(
                                    children,
                                    &style,
                                    |b| b.kind == BoxKind::Row,
                                    &BoxKind::Row,
                                    Display::Internal(DisplayInternal::TableRow),
                                );
                                let children =
                                    children.into_iter().map(|row| self.fix_row(row)).collect();
                                self.bm(id).children = children;
                            }
                            BoxKind::ColumnGroup => {
                                let children = children
                                    .into_iter()
                                    .filter(|&c| self.b(c).kind == BoxKind::Column)
                                    .collect();
                                self.bm(id).children = children;
                            }
                            _ => {
                                let children = self.fixup_table_parents(children, &style, true);
                                self.bm(id).children = children;
                            }
                        }
                    }
                    id
                }
            },
        };
        if let Some(pseudo) = data.pseudo {
            self.bm(id).pseudo = Some(pseudo);
        }
        Some(id)
    }

    /// Ensures a row's children are cells (anonymous cells wrap the rest).
    fn fix_row(&mut self, row: BoxId) -> BoxId {
        let children = std::mem::take(&mut self.bm(row).children);
        let style = self.b(row).style.clone();
        let children = self.wrap_runs(
            children,
            &style,
            |b| b.kind == BoxKind::Cell,
            &BoxKind::Cell,
            Display::Internal(DisplayInternal::TableCell),
        );
        self.bm(row).children = children;
        row
    }

    /// Wraps consecutive children that fail `proper` into anonymous boxes of `kind`, dropping
    /// collapsible white space between proper children.
    fn wrap_runs(
        &mut self,
        children: Vec<BoxId>,
        style: &ComputedValues,
        proper: impl Fn(&LayoutBox) -> bool,
        kind: &BoxKind,
        display: Display,
    ) -> Vec<BoxId> {
        let mut out = Vec::new();
        let mut run: Vec<BoxId> = Vec::new();
        let flush = |builder: &mut Self, run: &mut Vec<BoxId>, out: &mut Vec<BoxId>| {
            if run.is_empty() {
                return;
            }
            let all_space = run.iter().all(|&c| builder.is_whitespace_text(c));
            if all_space {
                run.clear();
                return;
            }
            let anon = builder.new_box(kind.clone(), None, anonymous_style(style, display), false);
            let items = std::mem::take(run);
            match kind {
                BoxKind::Cell => builder.finish_block_container(anon, items),
                BoxKind::Row => {
                    builder.bm(anon).children = items;
                    builder.fix_row(anon);
                }
                _ => builder.bm(anon).children = items,
            }
            out.push(anon);
        };
        for child in children {
            if proper(self.b(child)) {
                flush(self, &mut run, &mut out);
                out.push(child);
            } else {
                run.push(child);
            }
        }
        flush(self, &mut run, &mut out);
        out
    }

    fn is_whitespace_text(&self, id: BoxId) -> bool {
        let b = self.b(id);
        matches!(&b.kind, BoxKind::Text(text) if is_collapsible_whitespace(text, &b.style))
    }

    /// Table box children: captions, columns, column groups and row groups. Rows directly in
    /// the table and other content get anonymous row groups / rows / cells.
    fn fixup_table_children(&mut self, children: Vec<BoxId>, style: &ComputedValues) -> Vec<BoxId> {
        let mut out = Vec::new();
        let mut run: Vec<BoxId> = Vec::new();
        let flush = |builder: &mut Self, run: &mut Vec<BoxId>, out: &mut Vec<BoxId>| {
            if run.is_empty() {
                return;
            }
            if run.iter().all(|&c| builder.is_whitespace_text(c)) {
                run.clear();
                return;
            }
            let group = builder.new_box(
                BoxKind::RowGroup(RowGroupKind::Body),
                None,
                anonymous_style(style, Display::Internal(DisplayInternal::TableRowGroup)),
                false,
            );
            let items = std::mem::take(run);
            let rows = builder.wrap_runs(
                items,
                style,
                |b| b.kind == BoxKind::Row,
                &BoxKind::Row,
                Display::Internal(DisplayInternal::TableRow),
            );
            let rows = rows.into_iter().map(|row| builder.fix_row(row)).collect();
            builder.bm(group).children = rows;
            out.push(group);
        };
        for child in children {
            let kind = self.b(child).kind.clone();
            match kind {
                BoxKind::Caption
                | BoxKind::ColumnGroup
                | BoxKind::Column
                | BoxKind::RowGroup(_) => {
                    flush(self, &mut run, &mut out);
                    out.push(child);
                }
                _ => {
                    if self.b(child).is_out_of_flow() && !matches!(kind, BoxKind::Text(_)) {
                        // Out-of-flow children of a table are laid out as if in flow of a
                        // cell; keep them in a run.
                    }
                    run.push(child);
                }
            }
        }
        flush(self, &mut run, &mut out);
        out
    }

    /// Wraps runs of misparented table-internal boxes in anonymous tables (CSS 2.1 §17.2.1,
    /// rule 3). `inline` selects an inline-level table (inside inline boxes).
    fn fixup_table_parents(
        &mut self,
        children: Vec<BoxId>,
        style: &ComputedValues,
        inline: bool,
    ) -> Vec<BoxId> {
        let misparented = |b: &LayoutBox| {
            matches!(
                b.kind,
                BoxKind::RowGroup(_)
                    | BoxKind::Row
                    | BoxKind::Cell
                    | BoxKind::Caption
                    | BoxKind::Column
                    | BoxKind::ColumnGroup
            ) && is_table_internal(b.style.reset.display)
        };
        if !children.iter().any(|&c| misparented(self.b(c))) {
            return children;
        }
        let mut out = Vec::new();
        let mut run: Vec<BoxId> = Vec::new();
        let mut trailing_space: Vec<BoxId> = Vec::new();
        let flush = |builder: &mut Self, run: &mut Vec<BoxId>, out: &mut Vec<BoxId>| {
            if run.is_empty() {
                return;
            }
            let display = if inline {
                Display::Normal {
                    outside: DisplayOutside::Inline,
                    inside: DisplayInside::Table,
                    list_item: false,
                }
            } else {
                Display::Normal {
                    outside: DisplayOutside::Block,
                    inside: DisplayInside::Table,
                    list_item: false,
                }
            };
            let table = builder.new_box(
                BoxKind::Table,
                None,
                anonymous_style(style, display),
                inline,
            );
            let items = std::mem::take(run);
            let children = builder.fixup_table_children(items, style);
            builder.bm(table).children = children;
            out.push(table);
        };
        for child in children {
            if misparented(self.b(child)) {
                run.append(&mut trailing_space);
                run.push(child);
            } else if !run.is_empty() && self.is_whitespace_text(child) {
                trailing_space.push(child);
            } else {
                flush(self, &mut run, &mut out);
                out.append(&mut trailing_space);
                out.push(child);
            }
        }
        flush(self, &mut run, &mut out);
        out.append(&mut trailing_space);
        out
    }

    /// Flex / grid items: in-flow text runs become anonymous block items; collapsible
    /// white space between items is dropped.
    fn wrap_flex_items(&mut self, children: Vec<BoxId>, style: &ComputedValues) -> Vec<BoxId> {
        let mut out = Vec::new();
        let mut run: Vec<BoxId> = Vec::new();
        let flush = |builder: &mut Self, run: &mut Vec<BoxId>, out: &mut Vec<BoxId>| {
            if run.is_empty() {
                return;
            }
            if run.iter().all(|&c| builder.is_whitespace_text(c)) {
                run.clear();
                return;
            }
            let anon = builder.new_box(
                BoxKind::Block,
                None,
                anonymous_style(style, Display::BLOCK),
                false,
            );
            let items = std::mem::take(run);
            builder.finish_block_container(anon, items);
            out.push(anon);
        };
        for child in children {
            let b = self.b(child);
            let is_text_like = matches!(b.kind, BoxKind::Text(_) | BoxKind::LineBreak);
            if is_text_like {
                run.push(child);
            } else {
                flush(self, &mut run, &mut out);
                out.push(child);
            }
        }
        flush(self, &mut run, &mut out);
        let out = self.fixup_table_parents(out, style, false);
        // Table-internal boxes became blockified; anonymous tables are block-level items.
        out
    }

    /// Finishes a block container: table fixup, block-in-inline splitting and anonymous
    /// block wrapping.
    fn finish_block_container(&mut self, id: BoxId, children: Vec<BoxId>) {
        let style = self.b(id).style.clone();
        let children = self.fixup_table_parents(children, &style, false);
        let has_block = children.iter().any(|&c| self.contains_block_level(c));
        if !has_block {
            self.bm(id).children = children;
            self.bm(id).inline_content = true;
            return;
        }
        // Flatten inline boxes that contain block-level boxes.
        let mut pieces = Vec::new();
        for child in children {
            if self.b(child).kind == BoxKind::Inline && self.contains_block_level(child) {
                self.split_inline(child, &mut pieces);
            } else {
                pieces.push(child);
            }
        }
        let mut out = Vec::new();
        let mut run: Vec<BoxId> = Vec::new();
        let flush = |builder: &mut Self, run: &mut Vec<BoxId>, out: &mut Vec<BoxId>| {
            if run.is_empty() {
                return;
            }
            let significant = run.iter().any(|&c| {
                let b = builder.b(c);
                !(b.is_out_of_flow() || builder.is_whitespace_text(c))
                    || (b.kind == BoxKind::Inline && !builder.b(c).children.is_empty())
                    || (b.kind == BoxKind::Inline
                        && (b.style.padding_border(None).horizontal() > 0.0))
            });
            if !significant {
                // Keep out-of-flow boxes as direct children; drop the white space.
                for &c in run.iter() {
                    if builder.b(c).is_out_of_flow() {
                        out.push(c);
                    }
                }
                run.clear();
                return;
            }
            let anon = builder.new_box(
                BoxKind::Block,
                None,
                anonymous_style(&style, Display::BLOCK),
                false,
            );
            builder.bm(anon).children = std::mem::take(run);
            builder.bm(anon).inline_content = true;
            out.push(anon);
        };
        for piece in pieces {
            let b = self.b(piece);
            if b.is_block_level_in_flow() {
                flush(self, &mut run, &mut out);
                out.push(piece);
            } else if b.is_out_of_flow() && run.is_empty() {
                out.push(piece);
            } else {
                run.push(piece);
            }
        }
        flush(self, &mut run, &mut out);
        self.bm(id).children = out;
        self.bm(id).inline_content = false;
    }

    fn contains_block_level(&self, id: BoxId) -> bool {
        let b = self.b(id);
        if b.is_block_level_in_flow() {
            return true;
        }
        b.kind == BoxKind::Inline && b.children.iter().any(|&c| self.contains_block_level(c))
    }

    /// Splits inline box `id` around its block-level descendants (CSS 2.1 §9.2.1.1).
    fn split_inline(&mut self, id: BoxId, out: &mut Vec<BoxId>) {
        let children = std::mem::take(&mut self.bm(id).children);
        let mut current: Vec<BoxId> = Vec::new();
        let mut parts: Vec<BoxId> = Vec::new();
        let mut first_part = true;
        let make_part = |builder: &mut Self, first: bool, items: Vec<BoxId>| -> BoxId {
            let part = if first {
                id
            } else {
                let template = builder.b(id).clone();
                builder.push(LayoutBox {
                    children: Vec::new(),
                    ..template
                })
            };
            builder.bm(part).children = items;
            builder.bm(part).split = InlineSplit { first, last: false };
            part
        };
        for child in children {
            let b = self.b(child);
            if b.is_block_level_in_flow() {
                let part = make_part(self, first_part, std::mem::take(&mut current));
                first_part = false;
                parts.push(part);
                out.push(part);
                out.push(child);
            } else if b.kind == BoxKind::Inline && self.contains_block_level(child) {
                let mut nested = Vec::new();
                self.split_inline(child, &mut nested);
                for piece in nested {
                    if self.b(piece).is_block_level_in_flow() {
                        let part = make_part(self, first_part, std::mem::take(&mut current));
                        first_part = false;
                        parts.push(part);
                        out.push(part);
                        out.push(piece);
                    } else {
                        current.push(piece);
                    }
                }
            } else {
                current.push(child);
            }
        }
        let part = make_part(self, first_part, current);
        parts.push(part);
        out.push(part);
        if let Some(&last) = parts.last() {
            self.bm(last).split.last = true;
        }
    }

    /// Adds a `::marker` for a list item: the source's marker child if present, else one
    /// generated from `list-style-type`.
    fn add_marker(
        &mut self,
        id: BoxId,
        node: NodeKey,
        style: &ComputedValues,
        children: &mut Vec<BoxId>,
    ) {
        let existing = children
            .iter()
            .position(|&c| self.b(c).pseudo == Some(PseudoKind::Marker));
        let marker = if let Some(index) = existing {
            children.remove(index)
        } else {
            let Some(text) = self.marker_text(node, style) else {
                return;
            };
            let mut marker_style = anonymous_style(style, Display::INLINE);
            // CSS Lists 3 UA sheet: `::marker { white-space: pre }`, so the suffix space
            // separating an outside marker from the content stays.
            let inherited = Arc::make_mut(&mut marker_style.inherited);
            inherited.white_space_collapse = WhiteSpaceCollapse::Preserve;
            inherited.text_wrap_mode = TextWrapMode::Nowrap;
            let marker = self.new_box(BoxKind::Inline, None, marker_style.clone(), true);
            let text_box = self.new_box(BoxKind::Text(Arc::from(text)), None, marker_style, true);
            self.bm(marker).children = vec![text_box];
            self.bm(marker).pseudo = Some(PseudoKind::Marker);
            marker
        };
        if style.inherited.list_style_position == ListStylePosition::Inside {
            children.insert(0, marker);
        } else {
            // An outside marker is a block container next to the first line.
            let marker_box = self.bm(marker);
            marker_box.kind = BoxKind::Block;
            marker_box.inline_level = false;
            let mut style = marker_box.style.clone();
            Arc::make_mut(&mut style.reset).display = Display::Normal {
                outside: DisplayOutside::Block,
                inside: DisplayInside::FlowRoot,
                list_item: false,
            };
            marker_box.style = style;
            marker_box.inline_content = true;
            self.bm(id).outside_marker = Some(marker);
        }
    }

    fn marker_text(&self, node: NodeKey, style: &ComputedValues) -> Option<String> {
        let kind = match &style.inherited.list_style_type {
            ListStyleType::None => return None,
            ListStyleType::String(text) => return Some(text.to_string()),
            ListStyleType::Named(name) => name.clone(),
        };
        let ordinal = self.list_ordinal(node);
        Some(match &*kind {
            "disc" => "\u{2022} ".to_string(),
            "circle" => "\u{25e6} ".to_string(),
            "square" => "\u{25aa} ".to_string(),
            "disclosure-open" => "\u{25be} ".to_string(),
            "disclosure-closed" => "\u{25b8} ".to_string(),
            "decimal-leading-zero" => format!("{ordinal:02}. "),
            "lower-alpha" | "lower-latin" => format!("{}. ", alphabetic(ordinal, b'a')),
            "upper-alpha" | "upper-latin" => format!("{}. ", alphabetic(ordinal, b'A')),
            "lower-roman" => format!("{}. ", roman(ordinal).to_lowercase()),
            "upper-roman" => format!("{}. ", roman(ordinal)),
            _ => format!("{ordinal}. "),
        })
    }

    /// The 1-based position of a list item among its parent's list-item children.
    fn list_ordinal(&self, node: NodeKey) -> i64 {
        // Sources without parent links are searched from the root.
        let parent = self.source.parent(node);
        let mut waiting: Vec<NodeKey> = parent.or_else(|| self.source.root()).into_iter().collect();
        let mut children = Vec::new();
        while let Some(current) = waiting.pop() {
            children.clear();
            self.source.children(current, &mut children);
            let mut ordinal = 0;
            for &child in &children {
                if let NodeData::Element(data) = self.source.node(child)
                    && data.style.reset.display.is_list_item()
                {
                    ordinal += 1;
                }
                if child == node {
                    return ordinal.max(1);
                }
            }
            if parent.is_none() {
                waiting.extend(children.iter().rev());
            }
        }
        1
    }
}

/// Owned element data captured from the source.
#[derive(Clone)]
struct OwnedElement {
    style: ComputedValues,
    kind: ElementKind,
    pseudo: Option<PseudoKind>,
    spans: TableSpans,
}

fn own(data: ElementData<'_>) -> OwnedElement {
    OwnedElement {
        style: data.style.clone(),
        kind: data.kind,
        pseudo: data.pseudo,
        spans: data.spans,
    }
}

fn alphabetic(mut n: i64, base: u8) -> String {
    let mut out = Vec::new();
    while n > 0 {
        n -= 1;
        out.push(base + u8::try_from(n % 26).unwrap_or(0));
        n /= 26;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn roman(mut n: i64) -> String {
    const TABLE: [(i64, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut out = String::new();
    for (value, digits) in TABLE {
        while n >= value {
            out.push_str(digits);
            n -= value;
        }
    }
    out
}

/// Text of generated content items (strings only; counters render as numbers elsewhere).
#[must_use]
pub fn content_text(content: &Content) -> Option<String> {
    match content {
        Content::Items(items, _) => Some(
            items
                .iter()
                .filter_map(|item| match item {
                    ContentItem::String(s) => Some(s.to_string()),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    }
}
