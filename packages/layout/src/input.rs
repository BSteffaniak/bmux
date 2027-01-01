//! The box-tree builder input: a host document exposed as a tree of styled nodes.
//!
//! Hosts (a DOM, a simulator, tests) implement [`LayoutSource`]. The layout engine only reads
//! it while building the box tree; afterwards the box tree keeps the [`NodeKey`]s so geometry
//! queries can be answered per node.

use bmux_css::properties::ComputedValues;

/// An opaque host node identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeKey(pub u64);

/// The kind of a generated (pseudo-element) node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PseudoKind {
    /// `::before`.
    Before,
    /// `::after`.
    After,
    /// `::marker`.
    Marker,
    /// `::backdrop`.
    Backdrop,
}

/// Intrinsic dimensions of a replaced element (image, video, canvas, iframe...).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ReplacedContent {
    /// Natural width in px.
    pub natural_width: Option<f32>,
    /// Natural height in px.
    pub natural_height: Option<f32>,
    /// Natural aspect ratio (width / height).
    pub natural_ratio: Option<f32>,
    /// A form control showing one line of text (a text field, a button-type `<input>`, a
    /// `<select>`): its baseline is that text's, centred in the content box, rather than
    /// the bottom margin edge (CSS 2.1 10.8.1, HTML 15.5).
    pub text_baseline: bool,
}

impl ReplacedContent {
    /// A replaced element with a natural size.
    #[must_use]
    pub fn sized(width: f32, height: f32) -> Self {
        Self {
            natural_width: Some(width),
            natural_height: Some(height),
            natural_ratio: (height > 0.0).then_some(width / height),
            text_baseline: false,
        }
    }

    /// This content as a control showing one line of text.
    #[must_use]
    pub const fn with_text_baseline(mut self) -> Self {
        self.text_baseline = true;
        self
    }

    /// The natural ratio, derived from the natural size when not given.
    #[must_use]
    pub fn ratio(&self) -> Option<f32> {
        self.natural_ratio
            .or(match (self.natural_width, self.natural_height) {
                (Some(w), Some(h)) if h > 0.0 && w > 0.0 => Some(w / h),
                _ => None,
            })
    }
}

/// What kind of element a node is, beyond its style.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ElementKind {
    /// An ordinary element whose children generate its content.
    #[default]
    Normal,
    /// A replaced element; its children are ignored.
    Replaced(ReplacedContent),
    /// A forced line break (`<br>`).
    LineBreak,
}

/// Table spans from HTML attributes (`colspan`, `rowspan`, `<col span>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableSpans {
    /// Columns spanned by a cell, or columns represented by a column (group).
    pub colspan: u32,
    /// Rows spanned by a cell (0 means "to the end of the row group").
    pub rowspan: u32,
}

impl Default for TableSpans {
    fn default() -> Self {
        Self {
            colspan: 1,
            rowspan: 1,
        }
    }
}

/// An element node.
#[derive(Debug, Clone, Copy)]
pub struct ElementData<'a> {
    /// The computed style.
    pub style: &'a ComputedValues,
    /// Replaced / line break / normal.
    pub kind: ElementKind,
    /// The pseudo-element this node represents, if generated.
    pub pseudo: Option<PseudoKind>,
    /// Table spans (only read for table cells and columns).
    pub spans: TableSpans,
}

impl<'a> ElementData<'a> {
    /// A normal element.
    #[must_use]
    pub fn new(style: &'a ComputedValues) -> Self {
        Self {
            style,
            kind: ElementKind::Normal,
            pseudo: None,
            spans: TableSpans::default(),
        }
    }
}

/// One node of the host tree.
#[derive(Debug, Clone, Copy)]
pub enum NodeData<'a> {
    /// An element (or pseudo-element).
    Element(ElementData<'a>),
    /// A text node; it is styled by its parent element.
    Text(&'a str),
}

/// A host tree that can be turned into a box tree.
///
/// `children` must report nodes in tree order with generated content included where it
/// belongs: `::marker` first, then `::before`, the element's children, and `::after`. When a
/// list item has no `::marker` child, the engine generates one from `list-style-type`.
pub trait LayoutSource {
    /// The root element, if the document has one.
    fn root(&self) -> Option<NodeKey>;

    /// The data of a node.
    fn node(&self, node: NodeKey) -> NodeData<'_>;

    /// Appends the children of `node` to `out`.
    fn children(&self, node: NodeKey, out: &mut Vec<NodeKey>);

    /// Whether the root is a document's root element, whose `overflow` (or the body's)
    /// propagates to the viewport (CSS Overflow 3 §3.3). The default, `false`, lays the
    /// root out as an ordinary element (a fragment or test harness root).
    fn propagates_overflow(&self) -> bool {
        false
    }

    /// The HTML `body` element when the root is an HTML `html` element: its `overflow`
    /// propagates to the viewport when the root's is `visible` (with
    /// [`LayoutSource::propagates_overflow`]).
    fn body(&self) -> Option<NodeKey> {
        None
    }

    /// The parent of a node in the tree `children` describes (the flat tree; an element for
    /// its generated content), or `None` for the root. Sources that answer it let
    /// [`crate::LayoutTree::rebuild_subtrees`] rebuild only the boxes of changed subtrees;
    /// the default, `None` for every node, rebuilds the whole tree instead.
    fn parent(&self, _node: NodeKey) -> Option<NodeKey> {
        None
    }

    /// The node before `node` among its parent's children in the tree `children`
    /// describes (`Some(None)` for the first child), or `None` when not answered. Sources
    /// that answer it let [`crate::LayoutTree::splice_children`] insert the boxes of a new
    /// child without visiting its siblings.
    fn previous_sibling(&self, _node: NodeKey) -> Option<Option<NodeKey>> {
        None
    }
}
