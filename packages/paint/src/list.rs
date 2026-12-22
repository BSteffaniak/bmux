//! The display list: what a laid-out document paints, in CSS px and paint order.
//!
//! The list is kept per fragment of the tree it was built from (the same indices): each
//! fragment's items, in the order it paints them, with rectangles relative to the
//! fragment's border box. A fragment keeps its index (and its items) for as long as layout
//! keeps it, wherever it moves, so a relayout rebuilds the items of the fragments it
//! changed ([`DisplayList::update`]) and nothing else; scrolling rebuilds nothing.
//! Painting walks the tree's paint order and reads each fragment's items.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use bmux_html_models::{
    Borders, ComputedStyle, FocusRole, IslandId, IslandKind, IslandSource, LineStyle, NodeId,
    PixelSize, Rgba, TextStyle,
};
use bmux_layout::geom::Rect;

/// A document's display list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayList {
    /// Items by fragment index.
    pub nodes: Vec<NodeItems>,
    /// Link targets text and islands refer to (by index).
    pub links: Vec<Link>,
    /// The document's scrollable size in CSS px.
    pub width: f32,
    /// The document's scrollable height in CSS px.
    pub height: f32,
    /// A dense number for every node that may get an anchor or a focus target (anchors,
    /// focusable elements, links), so projections mark them without a set lookup.
    pub slots: BTreeMap<NodeId, u32>,
    /// Link indices by link element.
    pub(crate) link_index: BTreeMap<NodeId, u32>,
    /// The fragments with metadata items (focus targets, anchors, links), in tree order,
    /// found when first asked for after a change ([`Self::meta_order`]).
    pub(crate) meta_order: MetaOrder,
    /// What builds derived from nodes and styles, kept while the source says nothing
    /// changed ([`crate::PaintSource::memo_epoch`]).
    pub(crate) memo: crate::build::Memo,
}

impl DisplayList {
    /// The fragments of `tree` (the tree this list was built from) with metadata items
    /// (focus targets, anchors, links), in tree order: projections add the document's
    /// metadata from these in this order.
    #[must_use]
    pub fn meta_order(&self, tree: &bmux_layout::tree::FragmentTree) -> &[usize] {
        self.meta_order
            .0
            .get_or_init(|| crate::build::meta_order(self, tree))
    }

    /// Start from what `previous` (a list of the same document, before a new layout of it
    /// at another size) derived from the document: its links and what its builds kept
    /// ([`crate::PaintSource::memo_epoch`]), so building this list reads geometry alone
    /// where nothing else changed. `previous` stays as it was.
    pub fn inherit(&mut self, previous: &Self) {
        if self.links.is_empty() {
            self.links.clone_from(&previous.links);
            self.link_index.clone_from(&previous.link_index);
            self.memo.clone_from(&previous.memo);
        }
    }
}

impl NodeItems {
    /// The children with metadata items below them, given the fragment's children in the
    /// tree ([`Self::meta_children`], or all of them with [`Self::meta_all`]).
    #[must_use]
    pub fn meta_children<'a>(&'a self, children: &'a [usize]) -> &'a [usize] {
        if self.meta_all {
            children
        } else {
            &self.meta_children
        }
    }
}

/// [`DisplayList::meta_order`], found on demand.
#[derive(Debug, Clone, Default)]
pub struct MetaOrder(std::cell::OnceCell<Vec<usize>>);

impl MetaOrder {
    /// Forget the order (the list changed).
    pub(crate) fn reset(&mut self) {
        self.0 = std::cell::OnceCell::new();
    }
}

impl PartialEq for MetaOrder {
    /// Derived from the items: lists with the same items are equal whether they found it.
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// One fragment's items.
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
// Independent per-fragment states, read on every paint.
pub struct NodeItems {
    /// The items, in paint order.
    pub items: Vec<DisplayItem>,
    /// Bumped whenever the items are rebuilt.
    pub generation: u32,
    /// Whether an item adds snapshot metadata wherever it is (focus targets, anchors,
    /// links).
    pub meta: bool,
    /// Whether the fragment or a descendant has such an item.
    pub meta_below: bool,
    /// The children with such items below them, in tree order.
    pub meta_children: Vec<usize>,
    /// Whether all the fragment's children may have such items (`meta_children` is then
    /// empty): a build that deferred its items assumes so without listing them.
    pub meta_all: bool,
    /// Bumped whenever the items of the fragment or of a descendant are rebuilt or
    /// dropped: what was derived from the subtree's items at an older value is stale.
    pub subtree: u32,
    /// Whether the items are not built yet ([`crate::update_deferred`]): `items` is empty
    /// and `meta` is assumed until [`crate::realize`] builds them.
    pub stale: bool,
    /// Whether the items last built here added metadata, for the key and memo they were
    /// built with: while those hold, a stale fragment of the same key adds the same.
    pub(crate) hint: MetaHint,
}

/// [`NodeItems::hint`]: (key, memo generation, metadata) of the slot's last build.
#[derive(Debug, Clone, Copy, Default)]
pub struct MetaHint(pub Option<(bmux_layout::input::NodeKey, u64, bool)>);

impl PartialEq for MetaHint {
    /// A cache: items that are the same are equal whatever it remembers.
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl DisplayList {
    /// Every item in paint order (built from `tree`), with its fragment index.
    pub fn items<'a>(
        &'a self,
        tree: &bmux_layout::tree::FragmentTree,
    ) -> impl Iterator<Item = (usize, &'a DisplayItem)> {
        tree.paint_order().into_iter().flat_map(move |index| {
            self.nodes
                .get(index)
                .map_or(&[][..], |node| node.items.as_slice())
                .iter()
                .map(move |item| (index, item))
        })
    }

    /// The link at `index` (into [`Self::links`]).
    #[must_use]
    pub fn link(&self, index: u32) -> Option<&Link> {
        self.links.get(index as usize)
    }
}

/// A link target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The link element.
    pub node: NodeId,
    /// The resolved URL.
    pub href: Arc<str>,
}

/// One painted thing.
#[derive(Debug, Clone, PartialEq)]
pub enum DisplayItem {
    /// An element box: background, borders, and what hit tests and anchors need.
    Box(BoxItem),
    /// A run of document or generated text.
    Text(TextItem),
    /// Text a form control or placeholder element shows.
    Control(ControlItem),
    /// Replaced content painted from pixels (images, SVG, canvas).
    Island(IslandItem),
    /// An outline or focus ring around a box.
    Outline(OutlineItem),
}

/// How a box takes part in table painting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxRole {
    /// Any box that is not a table or a table cell.
    Block,
    /// A table, with its own (unweighted) border edges, drawn on the cell grid's frame.
    Table {
        /// The table's border edges.
        borders: Borders,
    },
    /// A table cell and the table element above it.
    TableCell {
        /// The nearest table above the cell.
        table: Option<NodeId>,
    },
}

/// An element box.
#[derive(Debug, Clone, PartialEq)]
pub struct BoxItem {
    /// The fragment index in the layout's fragment tree.
    pub fragment: usize,
    /// The element (the originating element for pseudo-elements).
    pub node: NodeId,
    /// Whether the box belongs to a pseudo-element.
    pub generated: bool,
    /// Whether the box is visible (`visibility`).
    pub visible: bool,
    /// The border box, relative to the fragment's border box (its origin is zero).
    pub rect: Rect,
    /// The content box, relative to the fragment's border box.
    pub content: Rect,
    /// The clip from ancestor scroll containers and clipping boxes (a clip node of the
    /// fragment tree).
    pub clip: Option<u32>,
    /// The fragment tree layer it moves with.
    pub layer: u32,
    /// Used border widths (top, right, bottom, left).
    pub border_widths: [f32; 4],
    /// The painted style subset: background composited over translucent ancestors, borders
    /// weighted heavy where the page drew them thick.
    pub style: ComputedStyle,
    /// Corner radii in px (top-left, top-right, bottom-right, bottom-left).
    pub radii: [f32; 4],
    /// Table role.
    pub role: BoxRole,
    /// A thin filled box the cell layout gave one row: whether its line is heavy.
    pub bar: Option<bool>,
    /// The fragment anchor name (`id`, or `name` on `<a>`).
    pub anchor: Option<Arc<str>>,
    /// Focus role and tab index when the element takes focus.
    pub focus: Option<(FocusRole, i32)>,
    /// For a `<fieldset>`: its legend's fragment index.
    pub legend: Option<usize>,
    /// Group opacity of the box and its ancestors (0..=1).
    pub opacity: f32,
}

/// A run of text from one text fragment.
#[derive(Debug, Clone, PartialEq)]
pub struct TextItem {
    /// The fragment index.
    pub fragment: usize,
    /// The element whose style the text uses.
    pub node: NodeId,
    /// The block whose inline formatting context holds the text.
    pub context: NodeId,
    /// The context's fragment (its content box bounds tab stops and hanging spaces).
    pub context_fragment: usize,
    /// The fragment's border box, relative to itself (its origin is zero).
    pub rect: Rect,
    /// The baseline offset from the top of `rect`.
    pub baseline: f32,
    /// The source text.
    pub text: Arc<str>,
    /// The fragment's byte range in `text` (also its offsets in the context's text).
    pub range: Range<usize>,
    /// Whether the run is right to left (clusters are in visual order when painted).
    pub rtl: bool,
    /// Text attributes, decorations propagated from ancestors.
    pub style: TextStyle,
    /// The inline background behind the text.
    pub background: Option<Rgba>,
    /// The link (index into [`DisplayList::links`]).
    pub link: Option<u32>,
    /// Whether this is list marker text.
    pub marker: bool,
    /// Elements between the text and its context carrying an `id` (fragment targets).
    pub anchors: Vec<(NodeId, Arc<str>)>,
    /// Whether the context clips overflowing lines with an ellipsis (at its padding box).
    pub ellipsis: bool,
    /// The clip from ancestor scroll containers and clipping boxes (a clip node of the
    /// fragment tree).
    pub clip: Option<u32>,
    /// The fragment tree layer it moves with.
    pub layer: u32,
    /// The computed font size in px.
    pub font_size: f32,
    /// Group opacity.
    pub opacity: f32,
}

impl TextItem {
    /// The painted text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.text.get(self.range.clone()).unwrap_or("")
    }
}

/// What a control shows.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlText {
    /// Fixed text (a value, a placeholder, a label like `[video]`).
    Text(String),
    /// A range slider with its thumb at `fraction` (0..=1) of the track.
    Range(f64),
    /// Blank cells across the row (a legend interrupting its fieldset's top edge).
    Blank,
}

/// Generated text of a form control or an embedded-content placeholder.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlItem {
    /// The element's fragment index.
    pub fragment: usize,
    /// The element.
    pub node: NodeId,
    /// Where the text goes: the content box (the border box for [`ControlText::Blank`]),
    /// relative to the fragment's border box.
    pub rect: Rect,
    /// The text.
    pub text: ControlText,
    /// Text attributes.
    pub style: TextStyle,
    /// The clip from ancestor scroll containers and clipping boxes (a clip node of the
    /// fragment tree).
    pub clip: Option<u32>,
    /// The fragment tree layer it moves with.
    pub layer: u32,
    /// The computed font size in px.
    pub font_size: f32,
    /// Group opacity.
    pub opacity: f32,
}

/// Replaced content painted from pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct IslandItem {
    /// The element's fragment index.
    pub fragment: usize,
    /// The element.
    pub node: NodeId,
    /// The island's identity.
    pub island: IslandId,
    /// The content box, relative to the fragment's border box.
    pub rect: Rect,
    /// What produces its pixels.
    pub kind: IslandKind,
    /// Natural size in pixels, when known.
    pub intrinsic: Option<PixelSize>,
    /// How to obtain the pixels.
    pub source: IslandSource,
    /// Alternative text.
    pub alt: Option<String>,
    /// A figure caption.
    pub caption: Option<String>,
    /// The link (index into [`DisplayList::links`]).
    pub link: Option<u32>,
    /// The clip from ancestor scroll containers and clipping boxes (a clip node of the
    /// fragment tree).
    pub clip: Option<u32>,
    /// The fragment tree layer it moves with.
    pub layer: u32,
    /// Group opacity.
    pub opacity: f32,
}

/// An outline or a focus ring.
#[derive(Debug, Clone, PartialEq)]
pub struct OutlineItem {
    /// The element's fragment index.
    pub fragment: usize,
    /// The element.
    pub node: NodeId,
    /// The border box it surrounds, relative to the fragment's border box.
    pub rect: Rect,
    /// Line width in px.
    pub width: f32,
    /// Distance from the border box in px.
    pub offset: f32,
    /// Line style.
    pub line: LineStyle,
    /// Line colour; `None` uses the host's foreground.
    pub color: Option<Rgba>,
    /// Whether this is the focus ring of the focused element (not an authored outline).
    pub focus_ring: bool,
    /// The clip from ancestor scroll containers and clipping boxes (a clip node of the
    /// fragment tree).
    pub clip: Option<u32>,
    /// The fragment tree layer it moves with.
    pub layer: u32,
    /// Group opacity.
    pub opacity: f32,
}

impl DisplayItem {
    /// The fragment tree layer the item moves with.
    #[must_use]
    pub const fn layer(&self) -> u32 {
        match self {
            Self::Box(item) => item.layer,
            Self::Text(item) => item.layer,
            Self::Control(item) => item.layer,
            Self::Island(item) => item.layer,
            Self::Outline(item) => item.layer,
        }
    }

    /// The item's clip node.
    #[must_use]
    pub const fn clip(&self) -> Option<u32> {
        match self {
            Self::Box(item) => item.clip,
            Self::Text(item) => item.clip,
            Self::Control(item) => item.clip,
            Self::Island(item) => item.clip,
            Self::Outline(item) => item.clip,
        }
    }

    /// The element the item paints.
    #[must_use]
    pub const fn node(&self) -> NodeId {
        match self {
            Self::Box(item) => item.node,
            Self::Text(item) => item.node,
            Self::Control(item) => item.node,
            Self::Island(item) => item.node,
            Self::Outline(item) => item.node,
        }
    }

    /// The item's fragment index.
    #[must_use]
    pub const fn fragment(&self) -> usize {
        match self {
            Self::Box(item) => item.fragment,
            Self::Text(item) => item.fragment,
            Self::Control(item) => item.fragment,
            Self::Island(item) => item.fragment,
            Self::Outline(item) => item.fragment,
        }
    }
}
