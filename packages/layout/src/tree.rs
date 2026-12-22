//! The fragment tree kept across layouts, its paint layers, paint order and geometry
//! queries (CSSOM View: `getBoundingClientRect`, `getClientRects`, offset / client / scroll
//! metrics, hit testing).
//!
//! # Structure
//!
//! Fragments live in a slab: a fragment's index stays the same for as long as layout keeps
//! producing the same fragment (the same `Arc`) in the same place, across relayouts.
//! [`FragmentTree::update`] walks a new layout's fragments against the kept ones and
//! touches only what changed (new or replaced fragments, and the child lists of their
//! parents): unchanged subtrees are kept whole, whatever moved. Each fragment stores its
//! offset from its parent, so a sibling growing moves everything after it without a write;
//! positions are summed up the parent chain when read (and memoized per layout).
//! [`FragmentTree::take_changes`] tells consumers (the display list) which fragments are
//! new, replaced or gone.
//!
//! # Layers
//!
//! Fragments are positioned in the coordinates of their **layer**: a part of the tree that
//! moves as one when the document scrolls. The root layer is the document; the content of
//! each scroll container, each fixed-positioned box and each sticky-positioned box start
//! layers of their own. Scrolling changes only the layers' offsets
//! ([`FragmentTree::set_scroll`], linear in the number of layers and clips): queries apply
//! them as they read a fragment, so nothing is flattened again.
//!
//! # Paint order and pruning
//!
//! Paint order (CSS 2.1 Appendix E) is walked on demand ([`FragmentTree::visit_paint`]),
//! skipping subtrees the caller rejects from their bounds ([`FragmentTree::bounds`]: a
//! fragment's box and its descendants in the same layer, sticky descendants over every
//! position they can stick at). Painting what a scrollport shows and hit testing a point
//! cost what lies there, not the size of the document.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::properties::keywords::{Isolation, MixBlendMode, Position, Visibility};
use bmux_css::properties::values::{Contain, ZIndex};

use crate::Viewport;
use crate::boxtree::{BoxId, BoxKind, BoxTree};
use crate::fragment::{Fragment, FragmentKind};
use crate::geom::{Point, Rect, Sides, Size};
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

/// One fragment, placed in the tree.
#[allow(clippy::struct_excessive_bools)]
// Independent per-fragment flags read by queries and painting.
#[derive(Debug, Clone)]
pub struct FlatFragment {
    /// The fragment (sizes, kind, text, box model).
    pub fragment: Arc<Fragment>,
    /// The parent index: the fragment this one is a child of, groups skipped (the children
    /// of a [`FragmentKind::Group`] have the group's parent as theirs).
    pub parent: Option<usize>,
    /// Child indices in tree order (groups among them: walk through a group to its
    /// children, which belong to this fragment).
    pub children: Vec<usize>,
    /// The border box origin relative to the border box origin of the fragment whose
    /// `children` list this one is in (its group's origin, for a group's children;
    /// [`FragmentTree::local`] sums these into layer coordinates).
    pub offset: Point,
    /// The fragment whose `children` list this one is in: `parent`, or a group.
    holder: Option<usize>,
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
    /// Whether it or an ancestor is placed provisionally
    /// ([`crate::fragment::FragmentFlags::provisional`]): not painted or hit.
    pub provisional: bool,
    /// Bumped whenever the slot holds a different fragment or new style data: what was
    /// derived from the fragment at an older generation is stale.
    pub generation: u32,
    live: bool,
    style: Option<StyleInfo>,
    /// The placement that decided `layer`, `clip` and `fixed`.
    context: Context,
    /// The layers and clip this fragment starts.
    owned: Owned,
    /// The subtree's extent relative to the border box origin, in its layer.
    bounds: Rect,
    /// What the subtree holds.
    below: Below,
    /// For fragments with many children: their extents, to find the children a region
    /// reaches without testing each.
    child_index: Option<Arc<ChildIndex>>,
}

/// The extents of a fragment's children (relative to its border box, unscrolled), for
/// [`FragmentTree::children_reaching`].
#[derive(Debug, Clone, Default)]
struct ChildIndex {
    /// Each child's top, in child order.
    tops: Vec<f32>,
    /// The largest bottom among each child and those before it.
    bottoms: Vec<f32>,
    /// Whether the tops never decrease (else the index is not used).
    monotone: bool,
    /// Children whose layer moves on its own (fixed and sticky boxes): always reached.
    layered: Vec<usize>,
    /// The largest right edge among the children.
    right: f32,
}

/// Children above which [`FragmentTree::children_reaching`] indexes a fragment's children.
const INDEXED_CHILDREN: usize = 32;

/// Decides what a filtered paint walk ([`FragmentTree::visit_paint_filtered`]) visits.
pub trait PaintFilter {
    /// Whether to walk into a fragment's subtree (asked before walking into it; may be asked
    /// again, and must answer the same).
    fn keep(&mut self, index: usize) -> bool;

    /// The vertical extent, in the unscrolled coordinates of a fragment's children, that
    /// children must reach to be kept (`None`: ask [`Self::keep`] for every child; an empty
    /// extent, top below bottom: only the extra children). A non-empty extent is used for
    /// fragments with many children.
    fn region(&mut self, index: usize) -> Option<(f32, f32)> {
        let _ = index;
        None
    }

    /// Children (positions among a fragment's children, ascending) to ask about besides
    /// those reaching [`Self::region`].
    fn extra(&mut self, index: usize) -> &[u32] {
        let _ = index;
        &[]
    }
}

/// The filter of a hit test: subtrees whose bounds hold the point.
struct HitFilter<'a> {
    tree: &'a FragmentTree,
    point: Point,
    unprunable: bool,
}

impl PaintFilter for HitFilter<'_> {
    fn keep(&mut self, index: usize) -> bool {
        let tree = self.tree;
        let flat = &tree.fragments[index];
        (self.unprunable && flat.below.fixed)
            || tree
                .bounds(index)
                .translate(tree.layer_offset(flat.layer).total())
                .contains(self.point)
    }

    fn region(&mut self, index: usize) -> Option<(f32, f32)> {
        if self.unprunable {
            return None;
        }
        let y = self.point.y
            - self
                .tree
                .layer_offset(self.tree.child_layer(index))
                .total()
                .y;
        Some((y, y))
    }
}

/// A filter from a closure (every child is asked).
struct KeepFn<'k>(&'k mut dyn FnMut(usize) -> bool);

impl PaintFilter for KeepFn<'_> {
    fn keep(&mut self, index: usize) -> bool {
        (self.0)(index)
    }
}

impl FlatFragment {
    /// The generating node.
    #[must_use]
    pub fn node(&self) -> Option<NodeKey> {
        self.fragment.node
    }

    /// Whether the slot holds a fragment of the current layout.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        self.live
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
    live: bool,
}

impl Layer {
    /// Whether the layer belongs to the current layout.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        self.live
    }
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

/// What [`FragmentTree::update`] changed since the last [`FragmentTree::take_changes`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeChanges {
    /// Fragments that are new or hold a different fragment or style data (by index).
    pub changed: Vec<usize>,
    /// Indices whose fragments are gone (a later update may reuse an index; it is then
    /// listed in `changed` too).
    pub freed: Vec<usize>,
}

/// The laid-out document.
#[derive(Debug, Clone)]
pub struct FragmentTree {
    fragments: Vec<FlatFragment>,
    free: Vec<usize>,
    by_node: BTreeMap<NodeKey, Indices>,
    viewport: Size,
    scroll: ScrollState,
    layers: Vec<Layer>,
    free_layers: Vec<u32>,
    clips: Vec<ClipNode>,
    clip_live: Vec<bool>,
    free_clips: Vec<u32>,
    /// Each layer's offset at `scroll`.
    offsets: Vec<LayerOffset>,
    /// Each clip node's rectangle at `scroll`.
    clip_rects: Vec<Rect>,
    changes: TreeChanges,
    /// Bumped by every update: memoized origins of older epochs are stale.
    epoch: u32,
    /// Unique to this tree (and its clones' first states): with `epoch`, identifies what
    /// a query of it read ([`Self::serial`]).
    serial: u64,
    /// Memoized origins: shared by threads painting the tree at once.
    origins: OriginMemo,
}

/// Each fragment's origin ([`FragmentTree::origin`]) with the epoch it was found at, for
/// threads reading one tree together: an origin is written (the same value by whichever
/// thread finds it) before its epoch, and read only once its epoch is the tree's.
#[derive(Debug, Default)]
struct OriginMemo {
    epochs: Vec<std::sync::atomic::AtomicU32>,
    /// The origin's x and y as f32 bits, high and low halves.
    values: Vec<std::sync::atomic::AtomicU64>,
}

impl Clone for OriginMemo {
    /// A copy starts with nothing found (it is a cache).
    fn clone(&self) -> Self {
        let mut memo = Self::default();
        memo.fit(self.epochs.len());
        memo
    }
}

impl OriginMemo {
    /// Room for `len` fragments (new slots know nothing).
    fn fit(&mut self, len: usize) {
        if self.epochs.len() < len {
            self.epochs
                .resize_with(len, || std::sync::atomic::AtomicU32::new(u32::MAX));
            self.values
                .resize_with(len, || std::sync::atomic::AtomicU64::new(0));
        }
    }

    fn get(&self, index: usize, epoch: u32) -> Option<Point> {
        use std::sync::atomic::Ordering;
        if self.epochs.get(index)?.load(Ordering::Acquire) != epoch {
            return None;
        }
        let bits = self.values[index].load(Ordering::Relaxed);
        #[allow(clippy::cast_possible_truncation)]
        // The two halves of the packed value.
        Some(Point::new(
            f32::from_bits((bits >> 32) as u32),
            f32::from_bits(bits as u32),
        ))
    }

    fn set(&self, index: usize, epoch: u32, origin: Point) {
        use std::sync::atomic::Ordering;
        // Fragments placed since the memo was sized (during an update) are not kept.
        let (Some(slot), Some(value)) = (self.epochs.get(index), self.values.get(index)) else {
            return;
        };
        let bits = (u64::from(origin.x.to_bits()) << 32) | u64::from(origin.y.to_bits());
        value.store(bits, Ordering::Relaxed);
        slot.store(epoch, Ordering::Release);
    }
}

/// Style data the queries and paint order need, captured per fragment.
#[allow(clippy::struct_excessive_bools)]
// Independent style flags.
#[derive(Debug, Clone, Copy, PartialEq)]
struct StyleInfo {
    stacking: Option<i32>,
    /// A block box fragment (not an inline box), block-level: painted with the blocks.
    block: bool,
    positioned: bool,
    float: bool,
    sticky: bool,
    scroll_container: bool,
}

/// Where a fragment was placed: its parent and the layer, clip and fixed context its
/// parent handed down.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Context {
    parent: Option<usize>,
    /// The fragment whose children list it is in (its parent, or a group).
    holder: Option<usize>,
    layer: u32,
    clip: Option<u32>,
    fixed: bool,
    /// Inside a provisional fragment ([`crate::fragment::FragmentFlags::provisional`]).
    provisional: bool,
}

/// The layers and clip a fragment starts.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Owned {
    /// A fixed or sticky layer for itself and its subtree.
    own: Option<u32>,
    /// The layer of its children (a scroll container's content).
    content: Option<u32>,
    /// The clip of its children.
    clip: Option<u32>,
}

/// What a subtree holds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Below {
    /// A scroll container (for listing them).
    scrollers: bool,
    /// A fixed box (whose layer moves with the viewport, outside its parent's bounds).
    fixed: bool,
    /// A stacking context below the fragment (not counting itself).
    contexts: bool,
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
        || b.style.containment() & (Contain::LAYOUT | Contain::PAINT) != 0
    {
        return Some(z.unwrap_or(0));
    }
    None
}

fn index_u32(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

fn style_info(boxes: &BoxTree, fragment: &Fragment) -> Option<StyleInfo> {
    if fragment.is_group() {
        // Its children paint as its parent's children would: with the blocks.
        return Some(StyleInfo {
            stacking: None,
            block: true,
            positioned: false,
            float: false,
            sticky: false,
            scroll_container: false,
        });
    }
    let id = fragment.box_id?;
    if !matches!(
        fragment.kind,
        FragmentKind::Box | FragmentKind::InlineBox { .. }
    ) {
        return None;
    }
    let b = boxes.get(id);
    Some(StyleInfo {
        stacking: creates_stacking_context(boxes, id),
        block: matches!(fragment.kind, FragmentKind::Box) && !b.inline_level,
        positioned: b.style.is_positioned(),
        float: b.style.is_floated(),
        sticky: b.style.position_value() == Position::Sticky,
        scroll_container: b.style.is_scroll_container(),
    })
}

/// A node's fragment indices in tree order: most nodes have one, kept without a
/// vector of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Indices {
    One(usize),
    Many(Vec<usize>),
}

impl Default for Indices {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl Indices {
    fn as_slice(&self) -> &[usize] {
        match self {
            Self::One(index) => std::slice::from_ref(index),
            Self::Many(indices) => indices,
        }
    }

    fn insert(&mut self, at: usize, index: usize) {
        match self {
            Self::Many(indices) if indices.is_empty() => *self = Self::One(index),
            Self::Many(indices) => indices.insert(at, index),
            Self::One(only) => {
                let mut indices = vec![*only];
                indices.insert(at.min(1), index);
                *self = Self::Many(indices);
            }
        }
    }

    fn remove(&mut self, index: usize) {
        match self {
            Self::One(only) if *only == index => *self = Self::Many(Vec::new()),
            Self::One(_) => {}
            Self::Many(indices) => indices.retain(|&i| i != index),
        }
    }
}

/// A placeholder fragment for free slots.
fn vacant() -> Arc<Fragment> {
    // One shared placeholder: a slot costs a reference count, not an allocation.
    static VACANT: std::sync::OnceLock<Arc<Fragment>> = std::sync::OnceLock::new();
    Arc::clone(VACANT.get_or_init(|| Arc::new(Fragment::new(FragmentKind::Box, Size::ZERO))))
}

/// How many fragments `document` holds (itself included).
fn count_fragments(document: &Fragment) -> usize {
    let mut count = 0;
    let mut stack = vec![document];
    while let Some(fragment) = stack.pop() {
        count += 1;
        stack.extend(fragment.children.iter().map(|child| &*child.fragment));
    }
    count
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
        let mut tree = Self {
            fragments: Vec::with_capacity(count_fragments(document)),
            free: Vec::new(),
            by_node: BTreeMap::new(),
            viewport: Size::ZERO,
            scroll: ScrollState::default(),
            layers: vec![Layer {
                kind: LayerKind::Root,
                parent: None,
                clip: None,
                live: true,
            }],
            free_layers: Vec::new(),
            clips: Vec::new(),
            clip_live: Vec::new(),
            free_clips: Vec::new(),
            offsets: Vec::new(),
            clip_rects: Vec::new(),
            changes: TreeChanges::default(),
            epoch: 0,
            serial: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
            origins: OriginMemo::default(),
        };
        tree.update(document, boxes, viewport, scroll, &[]);
        tree
    }

    /// Bring the tree up to date with a new layout of the same document: fragments the
    /// layout kept (the same `Arc`, in the same place) keep their indices and whatever was
    /// derived from them; only new and replaced fragments and their parents' child lists
    /// are touched. `restyled` lists nodes whose style changed without new fragments
    /// (paint-only changes), whose style data is read again.
    pub fn update(
        &mut self,
        document: &Arc<Fragment>,
        boxes: &BoxTree,
        viewport: Viewport,
        scroll: &ScrollState,
        restyled: &[NodeKey],
    ) {
        self.viewport = Size::new(
            viewport.width.definite().unwrap_or(document.size.width),
            viewport.height.definite().unwrap_or(document.size.height),
        );
        self.epoch = self.epoch.wrapping_add(1);
        let root = (!self.fragments.is_empty()).then_some(0);
        let mut sync = Sync {
            tree: self,
            boxes,
            pending: Vec::new(),
        };
        let placed = sync.place(
            root,
            document,
            Point::ZERO,
            Context {
                parent: None,
                holder: None,
                layer: 0,
                clip: None,
                fixed: false,
                provisional: false,
            },
        );
        debug_assert_eq!(placed, 0);
        let pending = std::mem::take(&mut sync.pending);
        if sync.tree.by_node.is_empty() {
            // A new tree: every node's fragments at once, in tree order (placement order).
            let mut pairs: Vec<(NodeKey, usize)> = pending
                .iter()
                .filter_map(|&index| {
                    let flat = &sync.tree.fragments[index];
                    let indexed =
                        flat.live && !matches!(flat.fragment.kind, FragmentKind::Line { .. });
                    flat.fragment
                        .node
                        .filter(|_| indexed)
                        .map(|node| (node, index))
                })
                .collect();
            pairs.sort_by_key(|&(node, _)| node);
            let mut grouped: Vec<(NodeKey, Indices)> = Vec::with_capacity(pairs.len());
            for (node, index) in pairs {
                match grouped.last_mut() {
                    Some((last, indices)) if *last == node => {
                        let at = indices.as_slice().len();
                        indices.insert(at, index);
                    }
                    _ => grouped.push((node, Indices::One(index))),
                }
            }
            sync.tree.by_node = grouped.into_iter().collect();
        } else {
            for index in pending {
                if sync.tree.fragments[index].live {
                    sync.index(index);
                }
            }
        }
        for &node in restyled {
            let ids = self.fragments_of(node).to_vec();
            for id in ids {
                let info = style_info(boxes, &self.fragments[id].fragment);
                let visible = self.fragments[id]
                    .fragment
                    .box_id
                    .is_none_or(|b| boxes.get(b).style.inherited.visibility == Visibility::Visible);
                let flat = &mut self.fragments[id];
                if flat.style != info || flat.visible != visible {
                    let gained = info.is_some_and(|i| i.stacking.is_some());
                    flat.style = info;
                    flat.visible = visible;
                    flat.positioned = info.is_some_and(|i| i.positioned);
                    flat.generation = flat.generation.wrapping_add(1);
                    self.changes.changed.push(id);
                    if gained {
                        // Ancestors now hold a stacking context.
                        let mut at = self.fragments[id].holder;
                        while let Some(parent) = at {
                            self.fragments[parent].below.contexts = true;
                            at = self.fragments[parent].holder;
                        }
                    }
                }
            }
        }
        self.origins.fit(self.fragments.len());
        self.resolve_sticky(boxes);
        self.place_layers(scroll);
    }

    /// Bumped by every [`Self::update`]: fragment positions (in their layers) read at the
    /// same epoch are still valid; scrolling does not change it.
    #[must_use]
    pub const fn epoch(&self) -> u32 {
        self.epoch
    }

    /// A number no other tree made by [`Self::new`] has: with [`Self::epoch`] it
    /// identifies the tree's geometry (results derived from it hold while both do; a
    /// clone shares both until either is updated).
    #[must_use]
    pub const fn serial(&self) -> u64 {
        self.serial
    }

    /// What changed since the last call.
    pub fn take_changes(&mut self) -> TreeChanges {
        std::mem::take(&mut self.changes)
    }

    /// Resolve every sticky layer's scrollport size into its insets.
    fn resolve_sticky(&mut self, boxes: &BoxTree) {
        for index in 0..self.layers.len() {
            let LayerKind::Sticky {
                fragment,
                scrollport,
                ..
            } = self.layers[index].kind
            else {
                continue;
            };
            if !self.layers[index].live {
                continue;
            }
            let view = scrollport.map_or(self.viewport, |a| {
                let f = &self.fragments[a].fragment;
                Rect::from_origin_size(Point::ZERO, f.size)
                    .deflate(&f.border)
                    .size()
            });
            let resolved = self.fragments[fragment]
                .fragment
                .box_id
                .map(|id| {
                    boxes
                        .get(id)
                        .style
                        .inset(Size::new(Some(view.width), Some(view.height)))
                })
                .unwrap_or_default();
            if let LayerKind::Sticky { inset, .. } = &mut self.layers[index].kind {
                *inset = resolved;
            }
        }
    }

    /// Move the layers to other scroll offsets: scrolling moves and clips fragments without
    /// laying out or flattening anything (linear in the number of layers and clips).
    pub fn set_scroll(&mut self, scroll: &ScrollState) {
        if &self.scroll != scroll || self.offsets.len() != self.layers.len() {
            self.place_layers(scroll);
        }
    }

    /// Compute the layers' offsets and the clips' rectangles at `scroll`.
    fn place_layers(&mut self, scroll: &ScrollState) {
        self.scroll = scroll.clone();
        let mut offsets: Vec<Option<LayerOffset>> = vec![None; self.layers.len()];
        for layer in 0..self.layers.len() {
            self.layer_offset_at(layer, &mut offsets);
        }
        self.offsets = offsets.into_iter().map(Option::unwrap_or_default).collect();
        let mut rects: Vec<Option<Rect>> = vec![None; self.clips.len()];
        for clip in 0..self.clips.len() {
            self.clip_rect_at(clip, &mut rects);
        }
        self.clip_rects = rects.into_iter().map(Option::unwrap_or_default).collect();
    }

    fn layer_offset_at(&self, layer: usize, offsets: &mut [Option<LayerOffset>]) -> LayerOffset {
        if let Some(offset) = offsets[layer] {
            return offset;
        }
        let entry = &self.layers[layer];
        if !entry.live {
            offsets[layer] = Some(LayerOffset::default());
            return LayerOffset::default();
        }
        let base = entry.parent.map_or_else(LayerOffset::default, |parent| {
            self.layer_offset_at(parent as usize, offsets)
        });
        let offset = match &entry.kind {
            LayerKind::Root => base,
            LayerKind::Scroll { node, .. } => {
                let by = node
                    .and_then(|node| self.scroll.containers.get(&node).copied())
                    .unwrap_or(Point::ZERO);
                LayerOffset {
                    scroll: base.scroll - by,
                    shift: base.shift,
                }
            }
            LayerKind::Fixed { .. } => LayerOffset {
                scroll: base.scroll,
                shift: base.shift + self.scroll.viewport,
            },
            LayerKind::Sticky {
                fragment,
                scrollport,
                inset,
            } => {
                let delta = self.sticky_delta(offsets, base, (*fragment, *scrollport, inset));
                LayerOffset {
                    scroll: base.scroll,
                    shift: base.shift + delta,
                }
            }
        };
        offsets[layer] = Some(offset);
        offset
    }

    fn clip_rect_at(&self, clip: usize, rects: &mut [Option<Rect>]) -> Rect {
        if let Some(rect) = rects[clip] {
            return rect;
        }
        if !self.clip_live[clip] {
            rects[clip] = Some(Rect::ZERO);
            return Rect::ZERO;
        }
        let node = self.clips[clip];
        let flat = &self.fragments[node.fragment];
        // Clips follow the scroll offsets around the clipping box, not sticky or fixed
        // shifts.
        let padding = self
            .local(node.fragment)
            .translate(self.offsets[flat.layer as usize].scroll)
            .deflate(&flat.fragment.border);
        let rect = node.parent.map_or(padding, |parent| {
            self.clip_rect_at(parent as usize, rects)
                .intersect(&padding)
        });
        rects[clip] = Some(rect);
        rect
    }

    /// A sticky box's shift (CSS Position 3 §3.4) with the layers placed so far.
    #[allow(clippy::useless_let_if_seq)]
    // Each inset refines the offset in turn, as the specification describes.
    fn sticky_delta(
        &self,
        offsets: &mut [Option<LayerOffset>],
        base: LayerOffset,
        (index, scrollport, inset): (usize, Option<usize>, &Sides<Option<f32>>),
    ) -> Point {
        let mut placed = |at: usize| {
            let layer = self.fragments[at].layer as usize;
            let offset = self.layer_offset_at(layer, offsets);
            self.local(at).translate(offset.total())
        };
        let flat = &self.fragments[index];
        let viewport_scroll = self.scroll.viewport;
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
        let rect = self.local(index).translate(base.total());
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

    /// The paint layers (some slots may be free: see [`Layer::is_live`]); index 0 is the
    /// root layer.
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

    /// The clip nodes (some slots may be free).
    #[must_use]
    pub fn clips(&self) -> &[ClipNode] {
        &self.clips
    }

    /// A clip node's rectangle in document coordinates at the current scroll offsets.
    #[must_use]
    pub fn clip_node_rect(&self, clip: u32) -> Option<Rect> {
        self.clip_rects.get(clip as usize).copied()
    }

    /// A fragment's border box origin in its layer's coordinates (where it is with every
    /// scroll offset and sticky or fixed shift at zero).
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn origin(&self, index: usize) -> Point {
        let epoch = self.epoch;
        // The fragments up to the nearest one whose origin is known, deepest first (on the
        // stack: trees are rarely deeper).
        let mut near = [0usize; 64];
        let mut far: Vec<usize> = Vec::new();
        let mut depth = 0;
        let mut at = Some(index);
        let mut base = Point::ZERO;
        while let Some(current) = at {
            if let Some(known) = self.origins.get(current, epoch) {
                base = known;
                break;
            }
            if depth < near.len() {
                near[depth] = current;
            } else {
                far.push(current);
            }
            depth += 1;
            at = self.fragments[current].holder;
        }
        for &current in far
            .iter()
            .rev()
            .chain(near[..depth.min(near.len())].iter().rev())
        {
            base = base + self.fragments[current].offset;
            self.origins.set(current, epoch, base);
        }
        base
    }

    /// A fragment's border box in its layer's coordinates.
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn local(&self, index: usize) -> Rect {
        Rect::from_origin_size(self.origin(index), self.fragments[index].fragment.size)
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
        self.local(index)
            .translate(self.layer_offset(flat.layer).total())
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

    /// A fragment's subtree extent in its layer's coordinates: its box and its descendants
    /// in the same layer (sticky descendants over every position they can stick at; the
    /// content of scroll containers, which they clip, is not included).
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn bounds(&self, index: usize) -> Rect {
        self.fragments[index].bounds.translate(self.origin(index))
    }

    /// Whether a fragment's subtree holds a fixed box whose layer starts there (its place
    /// follows the viewport scroll, outside the subtree's bounds when that scroll is not
    /// zero).
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn holds_fixed(&self, index: usize) -> bool {
        self.fragments[index].below.fixed
    }

    /// The layer a fragment's children move with (a scroll container's content layer, else
    /// its own).
    ///
    /// # Panics
    ///
    /// When `index` is out of range.
    #[must_use]
    pub fn child_layer(&self, index: usize) -> u32 {
        let flat = &self.fragments[index];
        flat.owned.content.unwrap_or(flat.layer)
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

    /// The scroll containers' first fragments, in tree order (ancestors before
    /// descendants).
    #[must_use]
    pub fn scroll_containers(&self) -> Vec<usize> {
        let mut out = Vec::new();
        if self.fragments.is_empty() {
            return out;
        }
        let mut stack = vec![0];
        while let Some(index) = stack.pop() {
            let f = &self.fragments[index];
            if f.fragment.flags.scroll_container
                && matches!(f.fragment.kind, FragmentKind::Box)
                && f.fragment
                    .node
                    .is_some_and(|node| self.primary(node) == Some(index))
            {
                out.push(index);
            }
            stack.extend(
                f.children
                    .iter()
                    .rev()
                    .copied()
                    .filter(|&child| self.fragments[child].below.scrollers),
            );
        }
        out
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

    /// The live fragments with their indices; index 0 is the document (initial
    /// containing block). Indices are not dense: freed slots are skipped.
    pub fn fragments(&self) -> impl Iterator<Item = (usize, &FlatFragment)> {
        self.fragments
            .iter()
            .enumerate()
            .filter(|(_, flat)| flat.live)
    }

    /// One past the largest fragment index.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.fragments.len()
    }

    /// One fragment.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&FlatFragment> {
        self.fragments.get(index).filter(|flat| flat.live)
    }

    /// The fragments generated by a node, in tree order.
    #[must_use]
    pub fn fragments_of(&self, node: NodeKey) -> &[usize] {
        self.by_node.get(&node).map_or(&[], Indices::as_slice)
    }

    /// The viewport size.
    #[must_use]
    pub const fn viewport(&self) -> Size {
        self.viewport
    }

    /// The document size (scrollable overflow of the initial containing block).
    #[must_use]
    pub fn document_size(&self) -> Size {
        self.fragments.first().map_or(Size::ZERO, |f| {
            let o = f.fragment.overflow;
            Size::new(
                o.right().max(f.fragment.size.width),
                o.bottom().max(f.fragment.size.height),
            )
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

    /// Whether `a` comes before `b` in tree order.
    fn tree_before(&self, a: usize, b: usize) -> bool {
        fragments_before(&self.fragments, a, b)
    }

    /// Every live fragment in painting order (CSS 2.1 Appendix E, simplified): within each
    /// stacking context its own box, negative z-index contexts, in-flow block boxes, floats,
    /// inline content, positioned boxes and zero z-index contexts in tree order, then
    /// positive z-index contexts.
    #[must_use]
    pub fn paint_order(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.fragments.len());
        self.visit_paint(&mut |_| true, &mut |index| out.push(index));
        out
    }

    /// Visit fragments in painting order (as [`Self::paint_order`] lists them), skipping
    /// every subtree whose root `keep` rejects (decide from [`Self::bounds`] and the
    /// fragment's layer; the document is always visited).
    pub fn visit_paint(&self, keep: &mut dyn FnMut(usize) -> bool, visit: &mut dyn FnMut(usize)) {
        self.visit_paint_filtered(&mut KeepFn(keep), visit);
    }

    /// Visit fragments in painting order, walking into the subtrees `filter` keeps: as
    /// [`Self::visit_paint`], but children of fragments with many children are found from
    /// the filter's region and extra children instead of testing each, so the walk costs
    /// what it keeps.
    pub fn visit_paint_filtered(&self, filter: &mut dyn PaintFilter, visit: &mut dyn FnMut(usize)) {
        if self.fragments.is_empty() {
            return;
        }
        let mut walk = Walk {
            tree: self,
            filter,
            visit,
            buffer: Vec::new(),
        };
        walk.atomic(0);
    }

    /// The largest right edge among a fragment's children's extents (in their unscrolled
    /// coordinates), when its children are indexed.
    #[must_use]
    pub fn children_right(&self, index: usize) -> Option<f32> {
        let child_index = self.fragments.get(index)?.child_index.as_ref()?;
        Some(child_index.right + self.origin(index).x)
    }

    /// The fragment whose `children` list holds `index`: its parent, or the group it is in
    /// ([`FlatFragment::parent`] skips groups).
    #[must_use]
    pub fn holder(&self, index: usize) -> Option<usize> {
        self.get(index).and_then(|flat| flat.holder)
    }

    /// The positions of a fragment's children whose extents reach `top..=bottom` (in the
    /// children's unscrolled coordinates, as [`Self::origin`] gives them), ascending, with
    /// the children whose layers move on their own; `None` when the fragment's children are
    /// not indexed (few, or not in block order).
    #[must_use]
    pub fn children_reaching(&self, index: usize, top: f32, bottom: f32) -> Option<Vec<usize>> {
        let child_index = self.fragments.get(index)?.child_index.as_ref()?;
        if !child_index.monotone {
            return None;
        }
        let origin = self.origin(index);
        let (top, bottom) = (top - origin.y, bottom - origin.y);
        let start = child_index.bottoms.partition_point(|&b| b < top);
        let end = child_index
            .tops
            .partition_point(|&t| t <= bottom)
            .max(start);
        let mut out: Vec<usize> = (start..end).collect();
        if !child_index.layered.is_empty() {
            out.extend_from_slice(&child_index.layered);
            out.sort_unstable();
            out.dedup();
        }
        Some(out)
    }

    /// The topmost fragment at a point in viewport coordinates, found by walking paint order
    /// through the subtrees whose bounds hold the point (the layers' offsets applied at
    /// query time), so a hit test costs what lies under the point.
    #[must_use]
    pub fn hit_test(&self, point: Point) -> Option<Hit> {
        let doc_point = Point::new(
            point.x + self.scroll.viewport.x,
            point.y + self.scroll.viewport.y,
        );
        let mut best = None;
        let mut filter = HitFilter {
            tree: self,
            point: doc_point,
            unprunable: self.scroll.viewport != Point::ZERO,
        };
        self.visit_paint_filtered(&mut filter, &mut |index| {
            let f = &self.fragments[index];
            if index == 0 || !f.visible || matches!(f.fragment.kind, FragmentKind::Line { .. }) {
                return;
            }
            if self
                .clip_rect(index)
                .is_some_and(|c| !c.contains(doc_point))
            {
                return;
            }
            if self.rect(index).contains(doc_point) {
                best = Some(index);
            }
        });
        let index = best?;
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
        Some(Hit {
            fragment: index,
            node,
            local,
            text_offset,
        })
    }
}

/// A paint-order walk with pruning.
struct Walk<'a, 'k> {
    tree: &'a FragmentTree,
    filter: &'k mut dyn PaintFilter,
    visit: &'k mut dyn FnMut(usize),
    /// Children lists of the fragments being walked, stacked.
    buffer: Vec<usize>,
}

impl Walk<'_, '_> {
    fn info(&self, index: usize) -> Option<StyleInfo> {
        self.tree.fragments[index].style
    }

    fn keep(&mut self, index: usize) -> bool {
        !self.tree.fragments[index].provisional && self.filter.keep(index)
    }

    /// Push the children of `index` to walk into onto the buffer, in tree order; returns
    /// where they start (truncate back to it when done).
    fn children(&mut self, index: usize) -> usize {
        let tree = self.tree;
        let flat = &tree.fragments[index];
        let start = self.buffer.len();
        let region = self.filter.region(index);
        match region {
            // An empty region: only the extra children.
            Some((top, bottom)) if top > bottom => {
                let count = self.filter.extra(index).len();
                for at in 0..count {
                    let position = self.filter.extra(index)[at] as usize;
                    if let Some(&child) = flat.children.get(position)
                        && self.keep(child)
                    {
                        self.buffer.push(child);
                    }
                }
                return start;
            }
            Some((top, bottom)) if flat.children.len() > INDEXED_CHILDREN => {
                if let Some(mut positions) = tree.children_reaching(index, top, bottom) {
                    let extra = self.filter.extra(index);
                    if !extra.is_empty() {
                        positions.extend(extra.iter().map(|&p| p as usize));
                        positions.sort_unstable();
                        positions.dedup();
                    }
                    for position in positions {
                        if let Some(&child) = flat.children.get(position)
                            && self.keep(child)
                        {
                            self.buffer.push(child);
                        }
                    }
                    return start;
                }
            }
            _ => {}
        }
        for &child in &flat.children {
            if self.keep(child) {
                self.buffer.push(child);
            }
        }
        start
    }

    /// The stacking contexts below `index` that belong to it (not inside a nested one), in
    /// z order (tree order among equals).
    fn contexts(&mut self, index: usize) -> Vec<(i32, usize)> {
        let mut out = Vec::new();
        self.collect_contexts(index, &mut out);
        out.sort_by_key(|&(z, _)| z);
        out
    }

    fn collect_contexts(&mut self, index: usize, out: &mut Vec<(i32, usize)>) {
        if !self.tree.fragments[index].below.contexts {
            return;
        }
        let start = self.children(index);
        let end = self.buffer.len();
        for at in start..end {
            let child = self.buffer[at];
            match self.info(child).and_then(|s| s.stacking) {
                Some(z) => out.push((z, child)),
                None => self.collect_contexts(child, out),
            }
        }
        self.buffer.truncate(start);
    }

    /// Paint a stacking context, a float or a positioned box (which paints as if it created
    /// one).
    fn atomic(&mut self, index: usize) {
        let contexts = self.contexts(index);
        self.context(index, &contexts);
    }

    fn context(&mut self, index: usize, contexts: &[(i32, usize)]) {
        (self.visit)(index);
        for &(_, child) in contexts.iter().filter(|(z, _)| *z < 0) {
            self.atomic(child);
        }
        let mut lists = Lists::default();
        let start = self.children(index);
        let end = self.buffer.len();
        for at in start..end {
            let child = self.buffer[at];
            self.classify(child, &mut lists);
        }
        self.buffer.truncate(start);
        for block in lists.blocks {
            (self.visit)(block);
        }
        for float in lists.floats {
            self.atomic(float);
        }
        for inline in lists.inlines {
            (self.visit)(inline);
        }
        // Positioned descendants and zero z-index contexts, in tree order (each list is in
        // tree order already: merge them).
        let positioned = lists.positioned;
        let zero: Vec<usize> = contexts
            .iter()
            .filter(|(z, _)| *z == 0)
            .map(|&(_, child)| child)
            .collect();
        let (mut p, mut c) = (0, 0);
        while p < positioned.len() || c < zero.len() {
            let take_positioned = c >= zero.len()
                || (p < positioned.len() && self.tree.tree_before(positioned[p], zero[c]));
            if take_positioned {
                self.atomic(positioned[p]);
                p += 1;
            } else {
                self.atomic(zero[c]);
                c += 1;
            }
        }
        for &(_, child) in contexts.iter().filter(|(z, _)| *z > 0) {
            self.atomic(child);
        }
    }

    /// `index` is kept (its parent's walk asked).
    fn classify(&mut self, index: usize, lists: &mut Lists) {
        let info = self.info(index);
        if info.is_some_and(|i| i.stacking.is_some()) {
            return;
        }
        if info.is_some_and(|i| i.positioned) {
            lists.positioned.push(index);
            return;
        }
        if info.is_some_and(|i| i.float) {
            lists.floats.push(index);
            return;
        }
        let block = info.is_some_and(|i| i.block);
        if block {
            lists.blocks.push(index);
        } else {
            lists.inlines.push(index);
        }
        let start = self.children(index);
        let end = self.buffer.len();
        for at in start..end {
            let child = self.buffer[at];
            if block {
                self.classify(child, lists);
            } else {
                self.classify_inline(child, lists);
            }
        }
        self.buffer.truncate(start);
    }

    /// `index` is kept (its parent's walk asked).
    fn classify_inline(&mut self, index: usize, lists: &mut Lists) {
        let info = self.info(index);
        if info.is_some_and(|i| i.stacking.is_some()) {
            return;
        }
        if info.is_some_and(|i| i.positioned) {
            lists.positioned.push(index);
            return;
        }
        if info.is_some_and(|i| i.float) {
            lists.floats.push(index);
            return;
        }
        lists.inlines.push(index);
        let start = self.children(index);
        let end = self.buffer.len();
        for at in start..end {
            let child = self.buffer[at];
            self.classify_inline(child, lists);
        }
        self.buffer.truncate(start);
    }
}

/// The paint phases of one stacking context's descendants.
#[derive(Default)]
struct Lists {
    blocks: Vec<usize>,
    floats: Vec<usize>,
    inlines: Vec<usize>,
    positioned: Vec<usize>,
}

/// One [`FragmentTree::update`] pass.
struct Sync<'a> {
    tree: &'a mut FragmentTree,
    boxes: &'a BoxTree,
    /// Placed fragments to index by node once the tree is whole (tree order needs it).
    pending: Vec<usize>,
}

impl Sync<'_> {
    fn alloc(&mut self) -> usize {
        if let Some(index) = self.tree.free.pop() {
            return index;
        }
        self.tree.fragments.push(FlatFragment {
            fragment: vacant(),
            parent: None,
            children: Vec::new(),
            offset: Point::ZERO,
            holder: None,
            layer: 0,
            clip: None,
            fixed: false,
            positioned: false,
            table_part: false,
            visible: true,
            provisional: false,
            generation: 0,
            live: false,
            style: None,
            context: Context::default(),
            owned: Owned::default(),
            bounds: Rect::ZERO,
            below: Below::default(),
            child_index: None,
        });
        self.tree.fragments.len() - 1
    }

    fn alloc_layer(&mut self, reuse: Option<u32>, layer: Layer) -> u32 {
        if let Some(index) = reuse {
            self.tree.layers[index as usize] = layer;
            return index;
        }
        if let Some(index) = self.tree.free_layers.pop() {
            self.tree.layers[index as usize] = layer;
            return index;
        }
        self.tree.layers.push(layer);
        index_u32(self.tree.layers.len() - 1)
    }

    fn free_layer(&mut self, layer: Option<u32>) {
        if let Some(index) = layer {
            self.tree.layers[index as usize].live = false;
            self.tree.free_layers.push(index);
        }
    }

    fn alloc_clip(&mut self, reuse: Option<u32>, clip: ClipNode) -> u32 {
        let index = reuse
            .or_else(|| self.tree.free_clips.pop())
            .unwrap_or_else(|| {
                self.tree.clips.push(clip);
                self.tree.clip_live.push(true);
                index_u32(self.tree.clips.len() - 1)
            });
        self.tree.clips[index as usize] = clip;
        self.tree.clip_live[index as usize] = true;
        index
    }

    fn free_clip(&mut self, clip: Option<u32>) {
        if let Some(index) = clip {
            self.tree.clip_live[index as usize] = false;
            self.tree.free_clips.push(index);
        }
    }

    /// Free a fragment and its subtree.
    fn free(&mut self, index: usize) {
        let children = std::mem::take(&mut self.tree.fragments[index].children);
        for child in children {
            self.free(child);
        }
        let owned = self.tree.fragments[index].owned;
        self.free_layer(owned.own);
        self.free_layer(owned.content);
        self.free_clip(owned.clip);
        self.unindex(index);
        let flat = &mut self.tree.fragments[index];
        flat.live = false;
        flat.fragment = vacant();
        flat.parent = None;
        flat.holder = None;
        flat.owned = Owned::default();
        self.tree.free.push(index);
        self.tree.changes.freed.push(index);
    }

    fn unindex(&mut self, index: usize) {
        if let Some(node) = self.tree.fragments[index].fragment.node
            && let Some(list) = self.tree.by_node.get_mut(&node)
        {
            list.remove(index);
            if list.as_slice().is_empty() {
                self.tree.by_node.remove(&node);
            }
        }
    }

    fn index(&mut self, index: usize) {
        let flat = &self.tree.fragments[index];
        if matches!(flat.fragment.kind, FragmentKind::Line { .. }) {
            return;
        }
        let Some(node) = flat.fragment.node else {
            return;
        };
        let tree = &mut *self.tree;
        let list = tree.by_node.entry(node).or_default();
        // Usually the node's only fragment, or after its others.
        let slice = list.as_slice();
        let at = match slice.last() {
            None => 0,
            Some(&latest) if !fragments_before(&tree.fragments, index, latest) => slice.len(),
            Some(_) => slice
                .iter()
                .position(|&other| fragments_before(&tree.fragments, index, other))
                .unwrap_or(slice.len()),
        };
        list.insert(at, index);
    }

    /// Place `fragment` at `offset` in `context`, reusing slot `slot` (the fragment that
    /// stood there in the last layout). Returns its index.
    fn place(
        &mut self,
        slot: Option<usize>,
        fragment: &Arc<Fragment>,
        offset: Point,
        context: Context,
    ) -> usize {
        if let Some(index) = slot {
            let flat = &mut self.tree.fragments[index];
            if flat.live && Arc::ptr_eq(&flat.fragment, fragment) && flat.context == context {
                flat.offset = offset;
                return index;
            }
        }
        let index = slot.unwrap_or_else(|| self.alloc());
        if self.tree.fragments[index].live {
            self.unindex(index);
        }
        let boxes = self.boxes;
        let info = style_info(boxes, fragment);
        let b = fragment.box_id.map(|id| boxes.get(id));
        let is_fixed = context.fixed
            || (matches!(fragment.kind, FragmentKind::Box)
                && b.is_some_and(|b| b.style.position_value() == Position::Fixed));
        let previous = self.tree.fragments[index].owned;
        let mut owned = Owned::default();
        let mut layer = context.layer;
        // The outermost fixed box moves with the viewport, its subtree with it.
        let own_kind = if is_fixed && !context.fixed {
            Some(LayerKind::Fixed { fragment: index })
        } else if info.is_some_and(|info| info.sticky) && context.parent.is_some() {
            Some(LayerKind::Sticky {
                fragment: index,
                scrollport: self.scrollport(context.parent),
                inset: Sides::default(),
            })
        } else {
            None
        };
        match own_kind {
            Some(kind) => {
                let own = self.alloc_layer(
                    previous.own,
                    Layer {
                        kind,
                        parent: Some(layer),
                        clip: context.clip,
                        live: true,
                    },
                );
                owned.own = Some(own);
                layer = own;
            }
            None => self.free_layer(previous.own),
        }
        {
            let flat = &mut self.tree.fragments[index];
            flat.fragment = fragment.clone();
            flat.parent = context.parent;
            flat.holder = context.holder;
            flat.offset = offset;
            flat.layer = layer;
            flat.clip = context.clip;
            flat.fixed = is_fixed;
            flat.positioned = info.is_some_and(|i| i.positioned);
            flat.table_part = b.is_some_and(|b| {
                matches!(b.kind, BoxKind::Table | BoxKind::Cell | BoxKind::Caption)
            });
            flat.visible = b.is_none_or(|b| b.style.inherited.visibility == Visibility::Visible);
            flat.provisional = context.provisional || fragment.flags.provisional;
            flat.style = info;
            flat.context = context;
            flat.live = true;
            flat.generation = flat.generation.wrapping_add(1);
        }
        self.pending.push(index);
        self.tree.changes.changed.push(index);
        let child_context = self.child_context(
            index,
            fragment,
            (context, layer, is_fixed),
            previous,
            &mut owned,
        );
        self.tree.fragments[index].owned = owned;
        self.children(index, fragment, child_context);
        self.measure(index);
        index
    }

    /// The context of a placed fragment's children: the clip it adds (when it clips its
    /// overflow) and the layer of its scrolled content (when it scrolls), reusing the
    /// clip and layer slots it owned before.
    fn child_context(
        &mut self,
        index: usize,
        fragment: &Arc<Fragment>,
        (context, layer, is_fixed): (Context, u32, bool),
        previous: Owned,
        owned: &mut Owned,
    ) -> Context {
        let boxes = self.boxes;
        let b = fragment.box_id.map(|id| boxes.get(id));
        let scrolls = fragment.flags.scroll_container;
        // Paint containment clips to the padding box like `overflow: clip` (CSS Contain 2
        // §3.4), for boxes it applies to (not inline boxes or table internals).
        let clip = if scrolls
            || b.is_some_and(|b| {
                matches!(fragment.kind, FragmentKind::Box)
                    && (b.style.clips_overflow()
                        || (b.style.containment() & Contain::PAINT != 0
                            && !matches!(
                                b.kind,
                                BoxKind::Inline
                                    | BoxKind::Text(_)
                                    | BoxKind::LineBreak
                                    | BoxKind::Row
                                    | BoxKind::RowGroup(_)
                                    | BoxKind::Column
                                    | BoxKind::ColumnGroup
                            )))
            }) {
            Some(self.alloc_clip(
                previous.clip,
                ClipNode {
                    parent: context.clip,
                    fragment: index,
                },
            ))
        } else {
            self.free_clip(previous.clip);
            None
        };
        owned.clip = clip;
        let clip = clip.or(context.clip);
        let child_layer = if scrolls && !fragment.children.is_empty() {
            let scrolled = self.alloc_layer(
                previous.content,
                Layer {
                    kind: LayerKind::Scroll {
                        container: index,
                        node: fragment.node,
                    },
                    parent: Some(layer),
                    clip,
                    live: true,
                },
            );
            owned.content = Some(scrolled);
            scrolled
        } else {
            self.free_layer(previous.content);
            layer
        };
        Context {
            // A group's children are its parent's.
            parent: if fragment.is_group() {
                context.parent
            } else {
                Some(index)
            },
            holder: Some(index),
            layer: child_layer,
            clip,
            fixed: is_fixed,
            provisional: context.provisional || fragment.flags.provisional,
        }
    }

    /// Match a fragment's children to the slots of its last children (by `Arc`, prefix and
    /// suffix first) and place them.
    fn children(&mut self, index: usize, fragment: &Arc<Fragment>, context: Context) {
        let old = std::mem::take(&mut self.tree.fragments[index].children);
        let new = &fragment.children;
        if old.is_empty() {
            // New children only (a new tree, or a fragment that had none): no matching.
            let mut children = Vec::with_capacity(new.len());
            for child in new {
                children.push(self.place(None, &child.fragment, child.offset, context));
            }
            self.tree.fragments[index].children = children;
            return;
        }
        let same = |tree: &FragmentTree, slot: usize, child: &crate::fragment::Child| {
            Arc::ptr_eq(&tree.fragments[slot].fragment, &child.fragment)
        };
        let mut start = 0;
        while start < old.len() && start < new.len() && same(self.tree, old[start], &new[start]) {
            start += 1;
        }
        let mut end_old = old.len();
        let mut end_new = new.len();
        while end_old > start
            && end_new > start
            && same(self.tree, old[end_old - 1], &new[end_new - 1])
        {
            end_old -= 1;
            end_new -= 1;
        }
        // The middle: match by position first (a fragment changed in place), then by
        // fragment identity (fragments moved), else reuse the slots left over in order.
        let middle_old = &old[start..end_old];
        let middle_new = &new[start..end_new];
        let mut slots: Vec<Option<usize>> = Vec::with_capacity(new.len());
        slots.extend(old[..start].iter().map(|&s| Some(s)));
        let mut taken = vec![false; middle_old.len()];
        let mut unmatched_new = Vec::new();
        for (at, child) in middle_new.iter().enumerate() {
            match middle_old.get(at) {
                Some(&slot) if same(self.tree, slot, child) => {
                    taken[at] = true;
                    slots.push(Some(slot));
                }
                _ => {
                    unmatched_new.push(slots.len());
                    slots.push(None);
                }
            }
        }
        slots.extend(old[end_old..].iter().map(|&s| Some(s)));
        if !unmatched_new.is_empty() {
            let mut spare: BTreeMap<usize, usize> = BTreeMap::new();
            for (at, &slot) in middle_old.iter().enumerate() {
                if !taken[at] {
                    spare.insert(
                        Arc::as_ptr(&self.tree.fragments[slot].fragment) as usize,
                        at,
                    );
                }
            }
            for &position in &unmatched_new {
                let child = &new[position];
                if let Some(at) = spare.remove(&(Arc::as_ptr(&child.fragment) as usize)) {
                    taken[at] = true;
                    slots[position] = Some(middle_old[at]);
                }
            }
        }
        // The slots left over, in their old order (reused in order for new fragments).
        let mut leftover: Vec<usize> = middle_old
            .iter()
            .zip(&taken)
            .filter(|&(_, &taken)| !taken)
            .map(|(&slot, _)| slot)
            .collect();
        leftover.reverse();
        for slot in &mut slots {
            if slot.is_none() {
                *slot = leftover.pop();
            }
        }
        for slot in leftover {
            self.free(slot);
        }
        let mut children = Vec::with_capacity(new.len());
        for (child, slot) in new.iter().zip(slots) {
            children.push(self.place(slot, &child.fragment, child.offset, context));
        }
        self.tree.fragments[index].children = children;
    }

    /// The nearest scroll container (by style) at or above `parent`.
    fn scrollport(&self, parent: Option<usize>) -> Option<usize> {
        let mut at = parent;
        while let Some(index) = at {
            if self.tree.fragments[index]
                .style
                .is_some_and(|s| s.scroll_container)
            {
                return Some(index);
            }
            at = self.tree.fragments[index].parent;
        }
        None
    }

    /// Recompute a fragment's subtree bounds and flags from its children.
    fn measure(&mut self, index: usize) {
        let tree = &*self.tree;
        let flat = &tree.fragments[index];
        let own = Rect::from_origin_size(Point::ZERO, flat.fragment.size);
        let group = flat.fragment.is_group();
        // Sticky children stick inside their parent's content box (a group's parent's,
        // through the groups that hold it).
        let mut offset = flat.offset;
        let mut holder = flat.holder.filter(|_| group);
        while let Some(up) = holder.map(|h| &tree.fragments[h])
            && up.fragment.is_group()
        {
            offset = offset + up.offset;
            holder = up.holder;
        }
        let content = holder.map_or_else(
            || {
                own.deflate(&flat.fragment.border)
                    .deflate(&flat.fragment.padding)
            },
            |parent| {
                tree.fragments[parent]
                    .fragment
                    .content_rect()
                    .translate(Point::new(-offset.x, -offset.y))
            },
        );
        // A group has no box of its own.
        let mut bounds: Option<Rect> = (!group).then_some(own);
        let mut below = Below {
            scrollers: flat.fragment.flags.scroll_container,
            fixed: flat.fixed && !flat.context.fixed,
            contexts: false,
        };
        for &child in &flat.children {
            let c = &tree.fragments[child];
            below.scrollers |= c.below.scrollers;
            below.fixed |= c.below.fixed;
            below.contexts |= c.below.contexts || c.style.is_some_and(|s| s.stacking.is_some());
            let mut extent = c.bounds.translate(c.offset);
            if c.layer != flat.layer {
                match c.owned.own.map(|layer| &tree.layers[layer as usize].kind) {
                    Some(LayerKind::Sticky { .. }) => {
                        // Over every position it can stick at inside its containing block.
                        let rect = Rect::from_origin_size(c.offset, c.fragment.size);
                        let m = c.fragment.margin;
                        let up = (rect.y - m.top - content.y).max(0.0);
                        let down = (content.bottom() - rect.bottom() - m.bottom).max(0.0);
                        let left = (rect.x - m.left - content.x).max(0.0);
                        let right = (content.right() - rect.right() - m.right).max(0.0);
                        extent = Rect::new(
                            extent.x - left,
                            extent.y - up,
                            extent.width + left + right,
                            extent.height + up + down,
                        );
                    }
                    Some(LayerKind::Fixed { .. }) => {}
                    // A scroll container's content: it clips it.
                    _ => continue,
                }
            }
            bounds = Some(bounds.map_or(extent, |b| b.union(&extent)));
        }
        let bounds = bounds.unwrap_or(own);
        let child_index = (flat.children.len() > INDEXED_CHILDREN).then(|| {
            let mut index = ChildIndex {
                monotone: true,
                right: f32::NEG_INFINITY,
                ..ChildIndex::default()
            };
            let mut previous = f32::NEG_INFINITY;
            let mut lowest = f32::NEG_INFINITY;
            for (position, &child) in flat.children.iter().enumerate() {
                let c = &tree.fragments[child];
                let extent = c.bounds.translate(c.offset);
                if c.owned.own.is_some() {
                    index.layered.push(position);
                }
                index.monotone &= extent.y >= previous;
                previous = extent.y;
                lowest = lowest.max(extent.bottom());
                index.right = index.right.max(extent.right());
                index.tops.push(extent.y);
                index.bottoms.push(lowest);
            }
            Arc::new(index)
        });
        let flat = &mut self.tree.fragments[index];
        flat.bounds = bounds;
        flat.below = below;
        flat.child_index = child_index;
    }
}

/// Whether fragment `a` comes before `b` in tree order.
fn fragments_before(fragments: &[FlatFragment], a: usize, b: usize) -> bool {
    if a == b {
        return false;
    }
    let chain = |mut at: usize| {
        let mut out = vec![at];
        while let Some(parent) = fragments[at].holder {
            out.push(parent);
            at = parent;
        }
        out.reverse();
        out
    };
    let (ca, cb) = (chain(a), chain(b));
    let common = ca.iter().zip(&cb).take_while(|(x, y)| x == y).count();
    match (ca.get(common), cb.get(common)) {
        // An ancestor comes first.
        (None, _) => true,
        (_, None) => false,
        (Some(&x), Some(&y)) => {
            let parent = ca[common - 1];
            let children = &fragments[parent].children;
            children.iter().position(|&c| c == x) < children.iter().position(|&c| c == y)
        }
    }
}
