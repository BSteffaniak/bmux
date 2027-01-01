//! What painting asks of the document: styles, element semantics and replaced content,
//! addressed by the layout's node keys.

use bmux_css::properties::ComputedValues;
use bmux_html_models::{FocusRole, IslandKind, IslandSource, NodeId, PixelSize};
use bmux_layout::input::NodeKey;

/// The pseudo-element a layout key stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pseudo {
    /// `::before` (or its text).
    Before,
    /// `::after` (or its text).
    After,
    /// `::marker` (or its text).
    Marker,
    /// `::backdrop`.
    Backdrop,
}

/// A layout key resolved to its element and the style its boxes paint with.
#[derive(Debug, Clone, Copy)]
pub struct Resolved<'a> {
    /// The element's own key (the originating element's for pseudo-elements).
    pub element: NodeKey,
    /// The element's id as hosts and snapshots know it.
    pub node: NodeId,
    /// The pseudo-element, for generated boxes and text.
    pub pseudo: Option<Pseudo>,
    /// The style the key's boxes are laid out and painted with.
    pub style: &'a ComputedValues,
    /// Border edges (top, right, bottom, left) the page drew thick, which the cell grid draws
    /// as heavy lines.
    pub heavy: [bool; 4],
    /// For a thin filled box the cell layout gave one row: whether its line is heavy.
    pub bar: Option<bool>,
}

/// Element facts painting needs once per element box.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Semantics {
    /// The fragment anchor name (`id`, or `name` on `<a>`).
    pub anchor: Option<String>,
    /// Focus role and tab index when the element takes focus (links register from their
    /// text instead).
    pub focus: Option<(FocusRole, i32)>,
    /// For a `<fieldset>`: its legend.
    pub legend: Option<NodeKey>,
    /// Whether this is the legend of its parent `<fieldset>`.
    pub is_legend: bool,
    /// Whether this element is focused (it paints a focus ring).
    pub focused: bool,
}

/// Pixel content of a replaced element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IslandContent {
    /// What produces the pixels.
    pub kind: IslandKind,
    /// Natural size in pixels, when known.
    pub intrinsic: Option<PixelSize>,
    /// How to obtain the pixels.
    pub source: IslandSource,
    /// Alternative text.
    pub alt: Option<String>,
    /// A figure caption.
    pub caption: Option<String>,
}

/// Text a control element shows.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlContent {
    /// Fixed text; `placeholder` text is told apart by slant.
    Text {
        /// The text.
        text: String,
        /// Whether it is a placeholder.
        placeholder: bool,
    },
    /// A range slider at `fraction` (0..=1).
    Range(f64),
}

/// The document as painting sees it. Keys are the layout's node keys; elements are
/// addressed by their own key.
pub trait PaintSource {
    /// Resolve a fragment's key (an element, a pseudo-element or generated text) to its
    /// element and style; `None` for document text nodes and unstyled keys.
    fn resolve(&self, key: NodeKey) -> Option<Resolved<'_>>;

    /// The parent of an element or text node, when it is a styled element.
    fn parent(&self, node: NodeKey) -> Option<NodeKey>;

    /// An element's own style (for propagation: backgrounds, decorations).
    fn style(&self, element: NodeKey) -> Option<&ComputedValues>;

    /// The element's id as hosts know it.
    fn node_id(&self, element: NodeKey) -> NodeId;

    /// Anchors, focus and fieldset structure of an element.
    fn semantics(&self, element: NodeKey) -> Semantics;

    /// Whether text inside the element is set in a code-like (monospace) element.
    fn code_like(&self, element: NodeKey) -> bool;

    /// The resolved URL when the element is a link (`<a href>`).
    fn link_href(&self, element: NodeKey) -> Option<String>;

    /// The element's `id` attribute.
    fn id_attribute(&self, element: NodeKey) -> Option<String>;

    /// Pixel content when the element is an image, SVG root or canvas.
    fn island(&self, element: NodeKey) -> Option<IslandContent>;

    /// Text the element shows as a control (values, placeholders, sliders, labels).
    fn controls(&self, element: NodeKey) -> Vec<ControlContent>;

    /// A value that changes whenever anything the answers above depend on may have changed
    /// (styles, the tree, attributes, focus), so a display list can keep what it derived
    /// from them across builds while the value holds (a new layout of the same document at
    /// another width). `None` (the default): derive everything again each build.
    fn memo_epoch(&self) -> Option<u64> {
        None
    }
}
