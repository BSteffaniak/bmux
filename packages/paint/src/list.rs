//! The display list: what a laid-out document paints, in CSS px and paint order.
//!
//! Items sit in the coordinates of their layer (see `bmux_layout::tree`): scrolling moves
//! layers, not items, so a list stays valid across scroll offsets. Each layer keeps a
//! [`RowIndex`] of its items, so painting a scrolled layer reads only the items its clip
//! shows.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use bmux_html_models::{
    Borders, ComputedStyle, FocusRole, IslandId, IslandKind, IslandSource, LineStyle, NodeId,
    PixelSize, Rgba, TextStyle,
};
use bmux_layout::geom::Rect;

pub use bmux_layout::index::RowIndex;

/// A document's display list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayList {
    /// Items in CSS paint order (stacking contexts flattened back to front).
    pub items: Vec<DisplayItem>,
    /// Link targets text and islands refer to, in the order they were first painted.
    pub links: Vec<Link>,
    /// The document's scrollable size in CSS px.
    pub width: f32,
    /// The document's scrollable height in CSS px.
    pub height: f32,
    /// The items of each layer of the fragment tree (by layer index), with their row index.
    pub layers: Vec<LayerItems>,
    /// Items whose projection adds snapshot metadata wherever they are (focus targets,
    /// anchors, links), in paint order.
    pub meta: Vec<u32>,
    /// Table cells that draw grid lines, by table, in paint order.
    pub grids: BTreeMap<NodeId, Vec<u32>>,
    /// A dense number for every node that may get an anchor or a focus target (anchors,
    /// focusable elements, links), so projections mark them without a set lookup.
    pub slots: BTreeMap<NodeId, u32>,
}

/// One layer's items.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LayerItems {
    /// Indices into [`DisplayList::items`], in paint order.
    pub items: Vec<u32>,
    /// The items that take cells, by the rows of the layer they span.
    pub index: RowIndex,
}

/// A link target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The link element.
    pub node: NodeId,
    /// The resolved URL.
    pub href: String,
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
    /// The border box.
    pub rect: Rect,
    /// The content box.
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
    pub anchor: Option<String>,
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
    /// The context's content box.
    pub context_content: Rect,
    /// The context's layer (its content box and padding box are in its coordinates).
    pub context_layer: u32,
    /// The fragment's border box.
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
    pub anchors: Vec<(NodeId, String)>,
    /// When the context clips overflowing lines with an ellipsis: its padding box.
    pub ellipsis: Option<Rect>,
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
    /// Where the text goes: the content box (the border box for [`ControlText::Blank`]).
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
    /// The content box.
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
    /// The border box it surrounds.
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

/// A layer's items and the extents of those taking cells, while indexing.
type LayerGroup = (Vec<u32>, Vec<(u32, f32, f32)>);

impl DisplayList {
    /// Group the items by layer and index the rows each item's cells may span: `layers` is
    /// the fragment tree's layer count, and `extent` gives an item's vertical extent in
    /// layer px (`None` for items that take no cells).
    pub fn index_layers(
        &mut self,
        layers: usize,
        extent: impl Fn(&DisplayItem) -> Option<(f32, f32)>,
    ) {
        let mut grouped: Vec<LayerGroup> = vec![LayerGroup::default(); layers];
        for (index, item) in self.items.iter().enumerate() {
            let Ok(index) = u32::try_from(index) else {
                break;
            };
            let Some(group) = grouped.get_mut(item.layer() as usize) else {
                continue;
            };
            group.0.push(index);
            if let Some((top, bottom)) = extent(item) {
                group.1.push((index, top, bottom));
            }
        }
        self.layers = grouped
            .into_iter()
            .map(|(items, extents)| LayerItems {
                items,
                index: RowIndex::new(&extents),
            })
            .collect();
    }
}
