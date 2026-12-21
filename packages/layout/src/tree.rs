//! The flattened fragment tree, its paint layers, stacking contexts and geometry queries
//! (CSSOM View: `getBoundingClientRect`, `getClientRects`, offset / client / scroll
//! metrics, hit testing).
//!
//! Fragments are positioned in the coordinates of their **layer**: a part of the tree that
//! moves as one when the document scrolls. The root layer is the document; the content of
//! each scroll container, each fixed-positioned box and each sticky-positioned box start
//! layers of their own. Scrolling changes only the layers' offsets ([`FragmentTree::set_scroll`],
//! linear in the number of layers): queries apply them as they read a fragment, so nothing
//! is flattened again.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::properties::keywords::{Isolation, MixBlendMode, Position, Visibility};
use bmux_css::properties::values::{Contain, ZIndex};

use crate::Viewport;
use crate::boxtree::{BoxId, BoxKind, BoxTree};
use crate::fragment::{Fragment, FragmentKind};
use crate::geom::{Point, Rect, Sides, Size};
use crate::index::RowIndex;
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

/// One fragment, positioned in its layer.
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
    /// The border box in its layer's coordinates: where it is with every scroll offset and
    /// sticky or fixed shift at zero ([`FragmentTree::rect`] places it in the document).
    pub local: Rect,
    /// The layer it moves with (index into [`FragmentTree::layers`]).
    pub layer: u32,
    /// The clip from ancestor scroll containers and clipping boxes (index into
    /// [`FragmentTree::clips`]; [`FragmentTree::clip_rect`] evaluates it).
    pub clip: Option<u32>,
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

    /// The padding box in layer coordinates.
    #[must_use]
    pub fn local_padding_rect(&self) -> Rect {
        self.local.deflate(&self.fragment.border)
    }

    /// The content box in layer coordinates.
    #[must_use]
    pub fn local_content_rect(&self) -> Rect {
        self.local_padding_rect().deflate(&self.fragment.padding)
    }
}

/// What starts a layer, and how it moves.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerKind {
    /// The document: does not move (the host scrolls the viewport over it).
    Root,
    /// The content of a scroll container: moves against the container's scroll offset.
    Scroll {
        /// The scroll container's fragment (it sits in the parent layer).
        container: usize,
        /// The scroll container's node, whose offset applies.
        node: Option<NodeKey>,
    },
    /// A fixed-positioned box and its subtree: move with the viewport scroll.
    Fixed {
        /// The fixed box's fragment.
        fragment: usize,
    },
    /// A sticky-positioned box and its subtree: shifted to stay inside its scrollport
    /// (CSS Position 3 §3.4).
    Sticky {
        /// The sticky box's fragment.
        fragment: usize,
        /// The nearest scroll container above it (`None`: the viewport).
        scrollport: Option<usize>,
        /// Its insets, resolved against the scrollport.
        inset: Sides<Option<f32>>,
    },
}

/// A paint layer.
#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    /// What starts it.
    pub kind: LayerKind,
    /// The layer it sits in (`None` for the root layer).
    pub parent: Option<u32>,
    /// The clip every fragment of the layer is under (index into [`FragmentTree::clips`]).
    pub clip: Option<u32>,
}

/// One clipping box in a clip chain: a scroll container or a box clipping its overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipNode {
    /// The enclosing clip.
    pub parent: Option<u32>,
    /// The clipping box's fragment (its padding box clips).
    pub fragment: usize,
}

/// How far a layer is moved from its own coordinates into the document.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LayerOffset {
    /// The part scroll containers contribute (the negated scroll offsets around it).
    pub scroll: Point,
    /// The part fixed (the viewport scroll) and sticky boxes contribute.
    pub shift: Point,
}

impl LayerOffset {
    /// The whole offset.
    #[must_use]
    pub fn total(&self) -> Point {
        self.scroll + self.shift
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
    paint_order: Vec<usize>,
    layers: Vec<Layer>,
    clips: Vec<ClipNode>,
    /// Each layer's offset at `scroll`.
    offsets: Vec<LayerOffset>,
    /// Each clip node's rectangle at `scroll`.
    clip_rects: Vec<Rect>,
    /// The scroll containers' first fragments.
    scrollers: Vec<usize>,
    /// Each layer's hit-testable fragments by row.
    hit_index: Vec<RowIndex>,
    /// Each fragment's position in paint order.
    paint_rank: Vec<u32>,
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
    viewport: Size,
    out: Vec<FlatFragment>,
    styles: Vec<Option<StyleInfo>>,
    layers: Vec<Layer>,
    clips: Vec<ClipNode>,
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

fn index_u32(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// Where a fragment's subtree goes in the tree being flattened.
#[derive(Clone, Copy)]
struct Place {
    origin: Point,
    parent: Option<usize>,
    clip: Option<u32>,
    fixed: bool,
    layer: u32,
}

impl Builder<'_> {
    fn push_layer(&mut self, kind: LayerKind, parent: u32, clip: Option<u32>) -> u32 {
        self.layers.push(Layer {
            kind,
            parent: Some(parent),
            clip,
        });
        index_u32(self.layers.len() - 1)
    }

    fn flatten(&mut self, fragment: &Arc<Fragment>, place: Place) -> usize {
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
        let is_fixed = place.fixed
            || (matches!(fragment.kind, FragmentKind::Box)
                && b.is_some_and(|b| b.style.position_value() == Position::Fixed));
        let mut layer = place.layer;
        // The outermost fixed box moves with the viewport, its subtree with it.
        if is_fixed && !place.fixed {
            layer = self.push_layer(LayerKind::Fixed { fragment: index }, layer, place.clip);
        }
        if info.is_some_and(|info| info.sticky) && place.parent.is_some() {
            layer = self.push_layer(
                LayerKind::Sticky {
                    fragment: index,
                    scrollport: None,
                    inset: Sides::default(),
                },
                layer,
                place.clip,
            );
        }
        let rect = Rect::from_origin_size(place.origin, fragment.size);
        self.out.push(FlatFragment {
            fragment: fragment.clone(),
            parent: place.parent,
            children: Vec::new(),
            local: rect,
            layer,
            clip: place.clip,
            fixed: is_fixed,
            positioned: info.is_some_and(|i| i.positioned),
            table_part: b.is_some_and(|b| {
                matches!(b.kind, BoxKind::Table | BoxKind::Cell | BoxKind::Caption)
            }),
            visible: b.is_none_or(|b| b.style.inherited.visibility == Visibility::Visible),
        });
        self.styles.push(info);
        let scrolls = fragment.flags.scroll_container;
        let child_clip = if scrolls
            || b.is_some_and(|b| {
                b.style.clips_overflow() && matches!(fragment.kind, FragmentKind::Box)
            }) {
            self.clips.push(ClipNode {
                parent: place.clip,
                fragment: index,
            });
            Some(index_u32(self.clips.len() - 1))
        } else {
            place.clip
        };
        let child_layer = if scrolls && !fragment.children.is_empty() {
            self.push_layer(
                LayerKind::Scroll {
                    container: index,
                    node: fragment.node,
                },
                layer,
                child_clip,
            )
        } else {
            layer
        };
        for child in &fragment.children {
            let child_index = self.flatten(
                &child.fragment,
                Place {
                    origin: place.origin + child.offset,
                    parent: Some(index),
                    clip: child_clip,
                    fixed: is_fixed,
                    layer: child_layer,
                },
            );
            self.out[index].children.push(child_index);
        }
        index
    }

    /// Resolve each sticky layer's scrollport and insets.
    fn resolve_sticky(&mut self) {
        for layer in &mut self.layers {
            let LayerKind::Sticky {
                fragment,
                scrollport,
                inset,
            } = &mut layer.kind
            else {
                continue;
            };
            let index = *fragment;
            let mut ancestor = self.out[index].parent;
            let mut view = self.viewport;
            while let Some(a) = ancestor {
                if self.styles[a].is_some_and(|i| i.scroll_container) {
                    *scrollport = Some(a);
                    view = self.out[a].local_padding_rect().size();
                    break;
                }
                ancestor = self.out[a].parent;
            }
            if let Some(id) = self.out[index].fragment.box_id {
                *inset = self
                    .boxes
                    .get(id)
                    .style
                    .inset(Size::new(Some(view.width), Some(view.height)));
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
            viewport: viewport_size,
            out: Vec::new(),
            styles: Vec::new(),
            layers: vec![Layer {
                kind: LayerKind::Root,
                parent: None,
                clip: None,
            }],
            clips: Vec::new(),
        };
        builder.flatten(
            document,
            Place {
                origin: Point::ZERO,
                parent: None,
                clip: None,
                fixed: false,
                layer: 0,
            },
        );
        builder.resolve_sticky();
        let mut by_node: BTreeMap<NodeKey, Vec<usize>> = BTreeMap::new();
        for (index, f) in builder.out.iter().enumerate() {
            if let Some(node) = f.fragment.node
                && !matches!(f.fragment.kind, FragmentKind::Line { .. })
            {
                by_node.entry(node).or_default().push(index);
            }
        }
        let Builder {
            out,
            styles,
            layers,
            clips,
            ..
        } = builder;
        let mut tree = Self {
            fragments: out,
            by_node,
            viewport: viewport_size,
            scroll: ScrollState::default(),
            root_context: StackingContext {
                fragment: 0,
                z_index: 0,
                children: Vec::new(),
            },
            styles,
            paint_order: Vec::new(),
            layers,
            clips,
            offsets: Vec::new(),
            clip_rects: Vec::new(),
            scrollers: Vec::new(),
            hit_index: Vec::new(),
            paint_rank: Vec::new(),
        };
        tree.scrollers = tree.find_scroll_containers();
        tree.root_context = tree.build_stacking(0, 0);
        let mut order = Vec::with_capacity(tree.fragments.len());
        tree.paint_context(&tree.root_context, &mut order);
        tree.paint_order = order;
        tree.index_hits();
        tree.place(scroll);
        tree
    }

    /// Move the layers to other scroll offsets: scrolling moves and clips fragments without
    /// laying out or flattening anything (linear in the number of layers and clips).
    pub fn set_scroll(&mut self, scroll: &ScrollState) {
        if &self.scroll != scroll || self.offsets.len() != self.layers.len() {
            self.place(scroll);
        }
    }

    /// Compute the layers' offsets and the clips' rectangles at `scroll`.
    fn place(&mut self, scroll: &ScrollState) {
        self.scroll = scroll.clone();
        let mut offsets = Vec::with_capacity(self.layers.len());
        for layer in &self.layers {
            let base = layer
                .parent
                .map_or_else(LayerOffset::default, |parent| offsets[parent as usize]);
            let offset = match &layer.kind {
                LayerKind::Root => base,
                LayerKind::Scroll { node, .. } => {
                    let by = node
                        .and_then(|node| scroll.containers.get(&node).copied())
                        .unwrap_or(Point::ZERO);
                    LayerOffset {
                        scroll: base.scroll - by,
                        shift: base.shift,
                    }
                }
                LayerKind::Fixed { .. } => LayerOffset {
                    scroll: base.scroll,
                    shift: base.shift + scroll.viewport,
                },
                LayerKind::Sticky {
                    fragment,
                    scrollport,
                    inset,
                } => {
                    let delta = self.sticky_delta(
                        &offsets,
                        base,
                        (*fragment, *scrollport, inset),
                        scroll.viewport,
                    );
                    LayerOffset {
                        scroll: base.scroll,
                        shift: base.shift + delta,
                    }
                }
            };
            offsets.push(offset);
        }
        let mut clip_rects: Vec<Rect> = Vec::with_capacity(self.clips.len());
        for clip in &self.clips {
            let flat = &self.fragments[clip.fragment];
            // Clips follow the scroll offsets around the clipping box, not sticky or
            // fixed shifts.
            let padding = flat
                .local
                .translate(offsets[flat.layer as usize].scroll)
                .deflate(&flat.fragment.border);
            clip_rects.push(clip.parent.map_or(padding, |parent| {
                clip_rects[parent as usize].intersect(&padding)
            }));
        }
        self.offsets = offsets;
        self.clip_rects = clip_rects;
    }

    /// A sticky box's shift (CSS Position 3 §3.4) with the layers placed so far.
    #[allow(clippy::useless_let_if_seq)]
    // Each inset refines the offset in turn, as the specification describes.
    fn sticky_delta(
        &self,
        offsets: &[LayerOffset],
        base: LayerOffset,
        (index, scrollport, inset): (usize, Option<usize>, &Sides<Option<f32>>),
        viewport_scroll: Point,
    ) -> Point {
        let placed = |at: usize| {
            let flat = &self.fragments[at];
            flat.local.translate(offsets[flat.layer as usize].total())
        };
        let flat = &self.fragments[index];
        let view = scrollport.map_or_else(
            || {
                Rect::new(
                    viewport_scroll.x,
                    viewport_scroll.y,
                    self.viewport.width,
                    self.viewport.height,
                )
            },
            |a| placed(a).deflate(&self.fragments[a].fragment.border),
        );
        let Some(parent) = flat.parent else {
            return Point::ZERO;
        };
        let parent_flat = &self.fragments[parent];
        let cb = placed(parent)
            .deflate(&parent_flat.fragment.border)
            .deflate(&parent_flat.fragment.padding);
        let rect = flat.local.translate(base.total());
        let margin = flat.fragment.margin;
        let mut dy = 0.0f32;
        if let Some(top) = inset.top
            && rect.y < view.y + top
        {
            dy =
                (view.y + top - rect.y).min((cb.bottom() - rect.bottom() - margin.bottom).max(0.0));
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
            dx = (view.x + left - rect.x).min((cb.right() - rect.right() - margin.right).max(0.0));
        }
        if let Some(right) = inset.right
            && rect.right() > view.right() - right
        {
            dx = (view.right() - right - rect.right()).max(-(rect.x - margin.left - cb.x).max(0.0));
        }
        Point::new(dx, dy)
    }

    /// The scroll offsets the layers are placed at.
    #[must_use]
    pub const fn scroll_state(&self) -> &ScrollState {
        &self.scroll
    }

    /// The paint layers; index 0 is the root layer, and every layer comes after the layer
    /// it sits in.
    #[must_use]
    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }

    /// A layer's offset at the current scroll offsets.
    #[must_use]
    pub fn layer_offset(&self, layer: u32) -> LayerOffset {
        self.offsets
            .get(layer as usize)
            .copied()
            .unwrap_or_default()
    }

    /// The clip nodes; every node comes after its parent.
    #[must_use]
    pub fn clips(&self) -> &[ClipNode] {
        &self.clips
    }

    /// A clip node's rectangle in document coordinates at the current scroll offsets.
    #[must_use]
    pub fn clip_node_rect(&self, clip: u32) -> Option<Rect> {
        self.clip_rects.get(clip as usize).copied()
    }

    /// A fragment's border box in document coordinates (after scrolling and sticky and
    /// fixed shifts).
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn rect(&self, index: usize) -> Rect {
        let flat = &self.fragments[index];
        flat.local.translate(self.layer_offset(flat.layer).total())
    }

    /// A fragment's padding box in document coordinates.
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn padding_rect(&self, index: usize) -> Rect {
        self.rect(index)
            .deflate(&self.fragments[index].fragment.border)
    }

    /// A fragment's content box in document coordinates.
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn content_rect(&self, index: usize) -> Rect {
        self.padding_rect(index)
            .deflate(&self.fragments[index].fragment.padding)
    }

    /// The clip from a fragment's ancestor scroll containers and clipping boxes, in document
    /// coordinates.
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn clip_rect(&self, index: usize) -> Option<Rect> {
        self.fragments[index]
            .clip
            .and_then(|clip| self.clip_node_rect(clip))
    }

    /// The scroll containers' first fragments (index order: ancestors before descendants).
    #[must_use]
    pub fn scroll_containers(&self) -> &[usize] {
        &self.scrollers
    }

    fn find_scroll_containers(&self) -> Vec<usize> {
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
            Size::new(o.right().max(f.local.width), o.bottom().max(f.local.height))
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
            .map(|&i| self.to_client(self.rect(i)))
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
                let origin = self.to_client(self.padding_rect(p)).origin();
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
    pub fn paint_order(&self) -> &[usize] {
        &self.paint_order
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

    /// The topmost fragment at a point in viewport coordinates, found through each layer's
    /// row index (the layers' offsets applied at query time), so a hit test costs what lies
    /// under the point.
    #[must_use]
    pub fn hit_test(&self, point: Point) -> Option<Hit> {
        let doc_point = Point::new(
            point.x + self.scroll.viewport.x,
            point.y + self.scroll.viewport.y,
        );
        // Each layer's index holds the fragments that may be hit (visible, not lines, not the
        // document); the hit is the one painted last among those under the point.
        let mut best: Option<(u32, usize)> = None;
        let mut candidates = Vec::new();
        for (layer, index) in self.hit_index.iter().enumerate() {
            let y = doc_point.y
                - self
                    .offsets
                    .get(layer)
                    .copied()
                    .unwrap_or_default()
                    .total()
                    .y;
            candidates.clear();
            index.query(y, y, &mut candidates);
            for &candidate in &candidates {
                let candidate = candidate as usize;
                let rank = self.paint_rank[candidate];
                if best.is_some_and(|(top, _)| top >= rank)
                    || self
                        .clip_rect(candidate)
                        .is_some_and(|c| !c.contains(doc_point))
                    || !self.rect(candidate).contains(doc_point)
                {
                    continue;
                }
                best = Some((rank, candidate));
            }
        }
        best.map(|(_, index)| {
            let f = &self.fragments[index];
            let rect = self.rect(index);
            let local = doc_point - rect.origin();
            let mut node = f.fragment.node;
            let text_offset = match &f.fragment.kind {
                FragmentKind::Text(text) => {
                    let len = text.source_range.end - text.source_range.start;
                    let fraction = if rect.width > 0.0 {
                        (local.x / rect.width).clamp(0.0, 1.0)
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
            Hit {
                fragment: index,
                node,
                local,
                text_offset,
            }
        })
    }

    /// Each layer's hit-testable fragments by the rows of layer px they span, and every
    /// fragment's position in paint order (`u32::MAX` when it is not painted).
    fn index_hits(&mut self) {
        let mut rank = vec![u32::MAX; self.fragments.len()];
        for (position, &index) in self.paint_order.iter().enumerate() {
            rank[index] = index_u32(position);
        }
        let mut extents: Vec<Vec<(u32, f32, f32)>> = vec![Vec::new(); self.layers.len()];
        for (index, f) in self.fragments.iter().enumerate() {
            if index == 0
                || rank[index] == u32::MAX
                || !f.visible
                || matches!(f.fragment.kind, FragmentKind::Line { .. })
            {
                continue;
            }
            if let Some(layer) = extents.get_mut(f.layer as usize) {
                layer.push((index_u32(index), f.local.y, f.local.bottom()));
            }
        }
        self.hit_index = extents.iter().map(|items| RowIndex::new(items)).collect();
        self.paint_rank = rank;
    }
}
