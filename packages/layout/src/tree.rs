//! The flattened fragment tree in document coordinates, stacking contexts and geometry
//! queries (CSSOM View: `getBoundingClientRect`, `getClientRects`, offset / client / scroll
//! metrics, hit testing).

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::properties::keywords::{Isolation, MixBlendMode, Position, Visibility};
use bmux_css::properties::values::{Contain, ZIndex};

use crate::Viewport;
use crate::boxtree::{BoxId, BoxKind, BoxTree};
use crate::fragment::{Fragment, FragmentKind};
use crate::geom::{Point, Rect, Size};
use crate::input::NodeKey;
use crate::style::StyleExt;

/// Scroll offsets: the viewport's and each scroll container's (by node).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScrollState {
    /// The viewport scroll position.
    pub viewport: Point,
    /// Scroll positions of scroll containers.
    pub containers: BTreeMap<NodeKey, Point>,
}

/// One fragment in document coordinates.
#[allow(clippy::struct_excessive_bools)]
// Independent per-fragment flags read by queries and painting.
#[derive(Debug, Clone)]
pub struct FlatFragment {
    /// The fragment (sizes, kind, text, box model).
    pub fragment: Arc<Fragment>,
    /// The parent index.
    pub parent: Option<usize>,
    /// Child indices in tree order.
    pub children: Vec<usize>,
    /// The border box in document coordinates (after scrolling and sticky offsets).
    pub rect: Rect,
    /// The clip from ancestor scroll containers, in document coordinates.
    pub clip: Option<Rect>,
    /// Whether the box is fixed positioned (does not move with the viewport scroll).
    pub fixed: bool,
    /// Whether the box is positioned (an offset parent candidate).
    pub positioned: bool,
    /// Whether the box is a table, cell or caption (offset parent candidates).
    pub table_part: bool,
    /// Whether the box is visible (`visibility`).
    pub visible: bool,
}

impl FlatFragment {
    /// The generating node.
    #[must_use]
    pub fn node(&self) -> Option<NodeKey> {
        self.fragment.node
    }

    /// The padding box in document coordinates.
    #[must_use]
    pub fn padding_rect(&self) -> Rect {
        self.rect.deflate(&self.fragment.border)
    }

    /// The content box in document coordinates.
    #[must_use]
    pub fn content_rect(&self) -> Rect {
        self.padding_rect().deflate(&self.fragment.padding)
    }
}

/// A stacking context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackingContext {
    /// The fragment establishing it.
    pub fragment: usize,
    /// Its `z-index` (0 for `auto` roots).
    pub z_index: i32,
    /// Child stacking contexts in paint order (negative first, then zero, then positive).
    pub children: Vec<Self>,
}

/// A hit-test result.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// The hit fragment.
    pub fragment: usize,
    /// The node (the text node for text).
    pub node: Option<NodeKey>,
    /// The point relative to the fragment's border box.
    pub local: Point,
    /// For text: the byte offset in the source text closest to the point.
    pub text_offset: Option<usize>,
}

/// CSSOM offset metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OffsetMetrics {
    /// The offset parent's node (`None` for the root / fixed boxes).
    pub parent: Option<NodeKey>,
    /// `offsetLeft`.
    pub left: f32,
    /// `offsetTop`.
    pub top: f32,
    /// `offsetWidth`.
    pub width: f32,
    /// `offsetHeight`.
    pub height: f32,
}

/// CSSOM client metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientMetrics {
    /// `clientLeft`.
    pub left: f32,
    /// `clientTop`.
    pub top: f32,
    /// `clientWidth`.
    pub width: f32,
    /// `clientHeight`.
    pub height: f32,
}

/// CSSOM scroll metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollMetrics {
    /// `scrollLeft`.
    pub left: f32,
    /// `scrollTop`.
    pub top: f32,
    /// `scrollWidth`.
    pub width: f32,
    /// `scrollHeight`.
    pub height: f32,
}

/// The laid-out document.
#[derive(Debug, Clone)]
pub struct FragmentTree {
    fragments: Vec<FlatFragment>,
    by_node: BTreeMap<NodeKey, Vec<usize>>,
    viewport: Size,
    scroll: ScrollState,
    root_context: StackingContext,
    styles: Vec<Option<StyleInfo>>,
}

/// Style data the queries and paint order need, captured per fragment.
#[allow(clippy::struct_excessive_bools)]
// Independent style flags.
#[derive(Debug, Clone, Copy)]
struct StyleInfo {
    stacking: Option<i32>,
    positioned: bool,
    float: bool,
    block_level: bool,
    sticky: bool,
    scroll_container: bool,
}

struct Builder<'a> {
    boxes: &'a BoxTree,
    scroll: &'a ScrollState,
    viewport: Size,
    out: Vec<FlatFragment>,
    styles: Vec<Option<StyleInfo>>,
}

fn creates_stacking_context(boxes: &BoxTree, id: BoxId) -> Option<i32> {
    let b = boxes.get(id);
    let r = &b.style.reset;
    let z = match r.z_index {
        ZIndex::Auto => None,
        ZIndex::Integer(z) => Some(z),
    };
    let parent_is_flex_grid = b
        .parent
        .is_some_and(|p| matches!(boxes.get(p).kind, BoxKind::Flex | BoxKind::Grid));
    if b.parent.is_none() {
        return Some(0);
    }
    if let Some(z) = z
        && (r.position != Position::Static || parent_is_flex_grid)
    {
        return Some(z);
    }
    if matches!(r.position, Position::Fixed | Position::Sticky)
        || r.opacity < 1.0
        || !r.transform.is_empty()
        || r.isolation == Isolation::Isolate
        || r.mix_blend_mode != MixBlendMode::Normal
        || r.contain.0 & (Contain::LAYOUT | Contain::PAINT) != 0
    {
        return Some(z.unwrap_or(0));
    }
    None
}

impl Builder<'_> {
    fn flatten(
        &mut self,
        fragment: &Arc<Fragment>,
        origin: Point,
        parent: Option<usize>,
        clip: Option<Rect>,
        fixed: bool,
    ) -> usize {
        let index = self.out.len();
        let info = fragment.box_id.and_then(|id| {
            if !matches!(
                fragment.kind,
                FragmentKind::Box | FragmentKind::InlineBox { .. }
            ) {
                return None;
            }
            let b = self.boxes.get(id);
            Some(StyleInfo {
                stacking: creates_stacking_context(self.boxes, id),
                positioned: b.style.is_positioned(),
                float: b.style.is_floated(),
                block_level: !b.inline_level,
                sticky: b.style.position_value() == Position::Sticky,
                scroll_container: b.style.is_scroll_container(),
            })
        });
        let b = fragment.box_id.map(|id| self.boxes.get(id));
        let is_fixed = fixed
            || (matches!(fragment.kind, FragmentKind::Box)
                && b.is_some_and(|b| b.style.position_value() == Position::Fixed));
        let rect = Rect::from_origin_size(origin, fragment.size);
        self.out.push(FlatFragment {
            fragment: fragment.clone(),
            parent,
            children: Vec::new(),
            rect,
            clip,
            fixed: is_fixed,
            positioned: info.is_some_and(|i| i.positioned),
            table_part: b.is_some_and(|b| {
                matches!(b.kind, BoxKind::Table | BoxKind::Cell | BoxKind::Caption)
            }),
            visible: b.is_none_or(|b| b.style.inherited.visibility == Visibility::Visible),
        });
        self.styles.push(info);
        let scrolls = fragment.flags.scroll_container;
        let scroll_offset = if scrolls {
            fragment
                .node
                .and_then(|n| self.scroll.containers.get(&n).copied())
                .unwrap_or(Point::ZERO)
        } else {
            Point::ZERO
        };
        let child_clip = if fragment.flags.scroll_container
            || b.is_some_and(|b| {
                b.style.clips_overflow() && matches!(fragment.kind, FragmentKind::Box)
            }) {
            let padding = rect.deflate(&fragment.border);
            Some(clip.map_or(padding, |c| c.intersect(&padding)))
        } else {
            clip
        };
        for child in &fragment.children {
            let child_fixed = is_fixed;
            let child_origin = origin + child.offset - scroll_offset;
            let child_index = self.flatten(
                &child.fragment,
                child_origin,
                Some(index),
                child_clip,
                child_fixed,
            );
            self.out[index].children.push(child_index);
        }
        index
    }

    /// Applies sticky offsets (CSS Position 3 §3.4) top-down.
    #[allow(clippy::useless_let_if_seq)]
    // Each inset refines the offset in turn, as the specification describes.
    fn apply_sticky(&mut self) {
        for index in 0..self.out.len() {
            let Some(info) = self.styles[index] else {
                continue;
            };
            if !info.sticky {
                continue;
            }
            let Some(id) = self.out[index].fragment.box_id else {
                continue;
            };
            let style = &self.boxes.get(id).style;
            // The nearest scrollport.
            let mut ancestor = self.out[index].parent;
            let mut view = Rect::new(
                self.scroll.viewport.x,
                self.scroll.viewport.y,
                self.viewport.width,
                self.viewport.height,
            );
            while let Some(a) = ancestor {
                if self.styles[a].is_some_and(|i| i.scroll_container) {
                    view = self.out[a].padding_rect();
                    break;
                }
                ancestor = self.out[a].parent;
            }
            let Some(parent) = self.out[index].parent else {
                continue;
            };
            let cb = self.out[parent].content_rect();
            let rect = self.out[index].rect;
            let margin = self.out[index].fragment.margin;
            let inset = style.inset(Size::new(Some(view.width), Some(view.height)));
            let mut dy = 0.0f32;
            if let Some(top) = inset.top
                && rect.y < view.y + top
            {
                dy = (view.y + top - rect.y)
                    .min((cb.bottom() - rect.bottom() - margin.bottom).max(0.0));
            }
            if let Some(bottom) = inset.bottom
                && rect.bottom() > view.bottom() - bottom
            {
                dy = (view.bottom() - bottom - rect.bottom())
                    .max(-(rect.y - margin.top - cb.y).max(0.0));
            }
            let mut dx = 0.0f32;
            if let Some(left) = inset.left
                && rect.x < view.x + left
            {
                dx = (view.x + left - rect.x)
                    .min((cb.right() - rect.right() - margin.right).max(0.0));
            }
            if let Some(right) = inset.right
                && rect.right() > view.right() - right
            {
                dx = (view.right() - right - rect.right())
                    .max(-(rect.x - margin.left - cb.x).max(0.0));
            }
            if dx != 0.0 || dy != 0.0 {
                self.shift_subtree(index, Point::new(dx, dy));
            }
        }
    }

    fn shift_subtree(&mut self, index: usize, delta: Point) {
        self.out[index].rect = self.out[index].rect.translate(delta);
        let children = self.out[index].children.clone();
        for child in children {
            self.shift_subtree(child, delta);
        }
    }

    /// Fixed boxes are positioned against the viewport: move them by the viewport scroll so
    /// document coordinates stay consistent.
    fn apply_fixed(&mut self) {
        let delta = self.scroll.viewport;
        if delta == Point::ZERO {
            return;
        }
        for index in 0..self.out.len() {
            let is_top_fixed =
                self.out[index].fixed && self.out[index].parent.is_none_or(|p| !self.out[p].fixed);
            if is_top_fixed {
                self.shift_subtree(index, delta);
            }
        }
    }
}

impl FragmentTree {
    /// Flattens a document fragment.
    #[must_use]
    pub fn new(
        document: &Arc<Fragment>,
        boxes: &BoxTree,
        viewport: Viewport,
        scroll: &ScrollState,
    ) -> Self {
        let viewport_size = Size::new(
            viewport.width.definite().unwrap_or(document.size.width),
            viewport.height.definite().unwrap_or(document.size.height),
        );
        let mut builder = Builder {
            boxes,
            scroll,
            viewport: viewport_size,
            out: Vec::new(),
            styles: Vec::new(),
        };
        builder.flatten(document, Point::ZERO, None, None, false);
        builder.apply_fixed();
        builder.apply_sticky();
        let mut by_node: BTreeMap<NodeKey, Vec<usize>> = BTreeMap::new();
        for (index, f) in builder.out.iter().enumerate() {
            if let Some(node) = f.fragment.node
                && !matches!(f.fragment.kind, FragmentKind::Line { .. })
            {
                by_node.entry(node).or_default().push(index);
            }
        }
        let styles = builder.styles;
        let fragments = builder.out;
        let mut tree = Self {
            fragments,
            by_node,
            viewport: viewport_size,
            scroll: scroll.clone(),
            root_context: StackingContext {
                fragment: 0,
                z_index: 0,
                children: Vec::new(),
            },
            styles,
        };
        tree.root_context = tree.build_stacking(0, 0);
        tree
    }

    /// The same layout flattened again with other scroll offsets: scrolling moves and clips
    /// fragments without laying anything out. `boxes` is the box tree the layout came from.
    #[must_use]
    pub fn rescrolled(&self, boxes: &BoxTree, scroll: &ScrollState) -> Self {
        let Some(document) = self.fragments.first() else {
            return self.clone();
        };
        let viewport = Size::new(
            crate::geom::AvailableSpace::Definite(self.viewport.width),
            crate::geom::AvailableSpace::Definite(self.viewport.height),
        );
        Self::new(&document.fragment, boxes, viewport, scroll)
    }

    /// The scroll offsets the tree was flattened with.
    #[must_use]
    pub const fn scroll_state(&self) -> &ScrollState {
        &self.scroll
    }

    /// The scroll containers' first fragments (index order: ancestors before descendants).
    #[must_use]
    pub fn scroll_containers(&self) -> Vec<usize> {
        self.fragments
            .iter()
            .enumerate()
            .filter(|(index, f)| {
                f.fragment.flags.scroll_container
                    && matches!(f.fragment.kind, FragmentKind::Box)
                    && f.fragment
                        .node
                        .is_some_and(|node| self.primary(node) == Some(*index))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// How far a scroll container scrolls: its scrollable overflow less its scrollport, per
    /// axis (CSSOM View: `scrollWidth - clientWidth`, `scrollHeight - clientHeight`).
    /// `None` when `node` is not a scroll container.
    #[must_use]
    pub fn scroll_range(&self, node: NodeKey) -> Option<Size> {
        let index = self.primary(node)?;
        if !self.fragments[index].fragment.flags.scroll_container {
            return None;
        }
        let client = self.client_metrics(node)?;
        let scroll = self.scroll_metrics(node)?;
        Some(Size::new(
            (scroll.width - client.width).max(0.0),
            (scroll.height - client.height).max(0.0),
        ))
    }

    /// All fragments; index 0 is the document (initial containing block).
    #[must_use]
    pub fn fragments(&self) -> &[FlatFragment] {
        &self.fragments
    }

    /// One fragment.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&FlatFragment> {
        self.fragments.get(index)
    }

    /// The fragments generated by a node.
    #[must_use]
    pub fn fragments_of(&self, node: NodeKey) -> &[usize] {
        self.by_node.get(&node).map_or(&[], Vec::as_slice)
    }

    /// The viewport size.
    #[must_use]
    pub const fn viewport(&self) -> Size {
        self.viewport
    }

    /// The root stacking context.
    #[must_use]
    pub const fn stacking_context(&self) -> &StackingContext {
        &self.root_context
    }

    /// The document size (scrollable overflow of the initial containing block).
    #[must_use]
    pub fn document_size(&self) -> Size {
        self.fragments.first().map_or(Size::ZERO, |f| {
            let o = f.fragment.overflow;
            Size::new(o.right().max(f.rect.width), o.bottom().max(f.rect.height))
        })
    }

    fn to_client(&self, rect: Rect) -> Rect {
        rect.translate(Point::new(-self.scroll.viewport.x, -self.scroll.viewport.y))
    }

    /// `getClientRects()`: border boxes of the node's box and inline fragments, in viewport
    /// coordinates.
    #[must_use]
    pub fn client_rects(&self, node: NodeKey) -> Vec<Rect> {
        self.fragments_of(node)
            .iter()
            .map(|&i| self.to_client(self.fragments[i].rect))
            .collect()
    }

    /// `getBoundingClientRect()`: the union of the client rects.
    #[must_use]
    pub fn bounding_client_rect(&self, node: NodeKey) -> Option<Rect> {
        let rects = self.client_rects(node);
        let mut iter = rects.into_iter();
        let first = iter.next()?;
        Some(iter.fold(first, |acc, r| acc.union(&r)))
    }

    /// The first box fragment of a node.
    fn primary(&self, node: NodeKey) -> Option<usize> {
        self.fragments_of(node).first().copied()
    }

    /// `offsetParent` / `offsetLeft` / `offsetTop` / `offsetWidth` / `offsetHeight`.
    #[must_use]
    pub fn offset_metrics(&self, node: NodeKey) -> Option<OffsetMetrics> {
        let index = self.primary(node)?;
        let rect = self.bounding_client_rect(node)?;
        let f = &self.fragments[index];
        let mut parent = None;
        if !f.fixed || !f.positioned {
            let mut ancestor = f.parent;
            while let Some(a) = ancestor {
                let candidate = &self.fragments[a];
                if candidate.fragment.node.is_some()
                    && matches!(candidate.fragment.kind, FragmentKind::Box)
                    && (candidate.positioned
                        || (candidate.table_part && !f.positioned)
                        || candidate.parent == Some(0))
                {
                    parent = Some(a);
                    break;
                }
                ancestor = candidate.parent;
            }
        }
        let (left, top, parent_node) = parent.map_or(
            (
                rect.x + self.scroll.viewport.x,
                rect.y + self.scroll.viewport.y,
                None,
            ),
            |p| {
                let pf = &self.fragments[p];
                let origin = self.to_client(pf.padding_rect()).origin();
                (rect.x - origin.x, rect.y - origin.y, pf.fragment.node)
            },
        );
        Some(OffsetMetrics {
            parent: parent_node,
            left,
            top,
            width: rect.width,
            height: rect.height,
        })
    }

    /// `clientLeft` / `clientTop` / `clientWidth` / `clientHeight` (inline boxes report 0).
    #[must_use]
    pub fn client_metrics(&self, node: NodeKey) -> Option<ClientMetrics> {
        let index = self.primary(node)?;
        let f = &self.fragments[index];
        if !matches!(f.fragment.kind, FragmentKind::Box) {
            return Some(ClientMetrics {
                left: 0.0,
                top: 0.0,
                width: 0.0,
                height: 0.0,
            });
        }
        let padding = f.fragment.padding_rect();
        let gutter = self.scrollbar_space(index);
        Some(ClientMetrics {
            left: f.fragment.border.left,
            top: f.fragment.border.top,
            width: (padding.width - gutter.width).max(0.0),
            height: (padding.height - gutter.height).max(0.0),
        })
    }

    fn scrollbar_space(&self, index: usize) -> Size {
        let f = &self.fragments[index].fragment;
        // Space between the padding box and the content box beyond the padding is the
        // scrollbar gutter.
        let padding = f.padding_rect();
        let content = f.content_rect();
        let extra_w = (padding.width - content.width - f.padding.horizontal()).max(0.0);
        let extra_h = (padding.height - content.height - f.padding.vertical()).max(0.0);
        Size::new(extra_w, extra_h)
    }

    /// `scrollLeft` / `scrollTop` / `scrollWidth` / `scrollHeight`.
    #[must_use]
    pub fn scroll_metrics(&self, node: NodeKey) -> Option<ScrollMetrics> {
        let index = self.primary(node)?;
        let f = &self.fragments[index];
        let client = self.client_metrics(node)?;
        let padding = f.fragment.padding_rect();
        let overflow = f.fragment.overflow;
        let offset = self
            .scroll
            .containers
            .get(&node)
            .copied()
            .unwrap_or(Point::ZERO);
        Some(ScrollMetrics {
            left: offset.x,
            top: offset.y,
            width: client.width.max(overflow.right() - padding.x),
            height: client.height.max(overflow.bottom() - padding.y),
        })
    }

    fn build_stacking(&self, index: usize, z: i32) -> StackingContext {
        let mut contexts = Vec::new();
        self.collect_contexts(index, &mut contexts);
        contexts.sort_by_key(|c| c.z_index);
        StackingContext {
            fragment: index,
            z_index: z,
            children: contexts,
        }
    }

    fn collect_contexts(&self, index: usize, out: &mut Vec<StackingContext>) {
        for &child in &self.fragments[index].children {
            match self.styles[child].and_then(|s| s.stacking) {
                Some(z) => {
                    out.push(self.build_stacking(child, z));
                }
                _ => self.collect_contexts(child, out),
            }
        }
    }

    /// Fragment indices in painting order (CSS 2.1 Appendix E, simplified): within each
    /// stacking context its own box, negative z-index contexts, in-flow block boxes, floats,
    /// inline content, positioned boxes and zero z-index contexts in tree order, then
    /// positive z-index contexts.
    #[must_use]
    pub fn paint_order(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.fragments.len());
        self.paint_context(&self.root_context, &mut out);
        out
    }

    fn paint_context(&self, context: &StackingContext, out: &mut Vec<usize>) {
        out.push(context.fragment);
        for child in context.children.iter().filter(|c| c.z_index < 0) {
            self.paint_context(child, out);
        }
        let mut blocks = Vec::new();
        let mut floats = Vec::new();
        let mut inlines = Vec::new();
        let mut positioned = Vec::new();
        for &child in &self.fragments[context.fragment].children {
            self.classify(
                child,
                &mut blocks,
                &mut floats,
                &mut inlines,
                &mut positioned,
            );
        }
        out.extend(blocks);
        for f in floats {
            self.paint_atomic(f, out);
        }
        out.extend(inlines);
        // Positioned descendants and zero z-index contexts, in tree order.
        let mut layered: Vec<(usize, Option<&StackingContext>)> =
            positioned.into_iter().map(|p| (p, None)).collect();
        layered.extend(
            context
                .children
                .iter()
                .filter(|c| c.z_index == 0)
                .map(|c| (c.fragment, Some(c))),
        );
        layered.sort_by_key(|(i, _)| *i);
        for (index, ctx) in layered {
            match ctx {
                Some(ctx) => self.paint_context(ctx, out),
                None => self.paint_atomic(index, out),
            }
        }
        for child in context.children.iter().filter(|c| c.z_index > 0) {
            self.paint_context(child, out);
        }
    }

    fn classify(
        &self,
        index: usize,
        blocks: &mut Vec<usize>,
        floats: &mut Vec<usize>,
        inlines: &mut Vec<usize>,
        positioned: &mut Vec<usize>,
    ) {
        let info = self.styles[index];
        if info.is_some_and(|i| i.stacking.is_some()) {
            return;
        }
        if info.is_some_and(|i| i.positioned) {
            positioned.push(index);
            return;
        }
        if info.is_some_and(|i| i.float) {
            floats.push(index);
            return;
        }
        let f = &self.fragments[index];
        let is_block =
            matches!(f.fragment.kind, FragmentKind::Box) && info.is_some_and(|i| i.block_level);
        if is_block {
            blocks.push(index);
            for &child in &f.children {
                self.classify(child, blocks, floats, inlines, positioned);
            }
        } else {
            inlines.push(index);
            for &child in &f.children {
                self.classify_inline(child, floats, inlines, positioned);
            }
        }
    }

    fn classify_inline(
        &self,
        index: usize,
        floats: &mut Vec<usize>,
        inlines: &mut Vec<usize>,
        positioned: &mut Vec<usize>,
    ) {
        let info = self.styles[index];
        if info.is_some_and(|i| i.stacking.is_some()) {
            return;
        }
        if info.is_some_and(|i| i.positioned) {
            positioned.push(index);
            return;
        }
        if info.is_some_and(|i| i.float) {
            floats.push(index);
            return;
        }
        inlines.push(index);
        for &child in &self.fragments[index].children {
            self.classify_inline(child, floats, inlines, positioned);
        }
    }

    /// Paints a float or positioned box as if it created a stacking context.
    fn paint_atomic(&self, index: usize, out: &mut Vec<usize>) {
        let context = StackingContext {
            fragment: index,
            z_index: 0,
            children: {
                let mut contexts = Vec::new();
                self.collect_contexts(index, &mut contexts);
                contexts.sort_by_key(|c| c.z_index);
                contexts
            },
        };
        self.paint_context(&context, out);
    }

    /// The topmost fragment at a point in viewport coordinates.
    #[must_use]
    pub fn hit_test(&self, point: Point) -> Option<Hit> {
        let doc_point = Point::new(
            point.x + self.scroll.viewport.x,
            point.y + self.scroll.viewport.y,
        );
        let order = self.paint_order();
        for &index in order.iter().rev() {
            let f = &self.fragments[index];
            if index == 0 || !f.visible || matches!(f.fragment.kind, FragmentKind::Line { .. }) {
                continue;
            }
            if f.clip.is_some_and(|c| !c.contains(doc_point)) {
                continue;
            }
            if !f.rect.contains(doc_point) {
                continue;
            }
            let local = doc_point - f.rect.origin();
            let mut node = f.fragment.node;
            let text_offset = match &f.fragment.kind {
                FragmentKind::Text(text) => {
                    let len = text.source_range.end - text.source_range.start;
                    let fraction = if f.rect.width > 0.0 {
                        (local.x / f.rect.width).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        clippy::cast_precision_loss
                    )]
                    // Text lengths are far below f32 precision limits for this estimate.
                    let offset = (fraction * len as f32).round() as usize;
                    Some(text.source_range.start + offset.min(len))
                }
                _ => None,
            };
            if node.is_none() {
                // Anonymous boxes report their nearest named ancestor.
                let mut ancestor = f.parent;
                while let Some(a) = ancestor {
                    if let Some(n) = self.fragments[a].fragment.node {
                        node = Some(n);
                        break;
                    }
                    ancestor = self.fragments[a].parent;
                }
            }
            return Some(Hit {
                fragment: index,
                node,
                local,
                text_offset,
            });
        }
        None
    }
}
