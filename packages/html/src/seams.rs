//! The engine seams. Each trait exchanges only facade types, so any seam can be
//! replaced by another implementation without touching consumers or the other
//! seams.
//!
//! * [`Dom`] and [`StyleEngine`] are paired: a style engine cascades over its
//!   own DOM, so they are replaced together.
//! * [`LayoutEngine`] turns computed styles into a cell-grid [`LayoutSnapshot`].
//! * [`Rasterizer`] draws island content to pixels.
//! * [`ScriptEngine`] runs scripts against any [`Page`] through these traits.

use std::sync::Arc;
use std::time::Duration;

use crate::models::{
    CellPoint, CellRect, ComputedStyle, Dirty, HtmlError, IslandId, LayoutSnapshot, NodeId,
    PixelSize, RasterImage, Viewport,
};

/// The kind of a DOM node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeKind {
    /// The document root.
    Document,
    /// An element.
    Element,
    /// A text node.
    Text,
    /// A comment.
    Comment,
    /// Any other node (doctype, processing instruction, internal nodes).
    Other,
}

/// A document tree that can be read and mutated.
///
/// Mutations mark the document dirty; the next [`LayoutEngine::layout`] reflects
/// them. Methods given a node that no longer exists return `None`, an empty
/// value, or an error of kind [`crate::models::ErrorKind::NotFound`].
pub trait Dom {
    /// The document root.
    fn document(&self) -> NodeId;

    /// A node's parent.
    fn parent(&self, node: NodeId) -> Option<NodeId>;

    /// A node's children in document order.
    fn children(&self, node: NodeId) -> Vec<NodeId>;

    /// A node's kind, or `None` when it does not exist.
    fn kind(&self, node: NodeId) -> Option<NodeKind>;

    /// An element's lower-case local name.
    fn tag_name(&self, node: NodeId) -> Option<String>;

    /// An element attribute.
    fn attribute(&self, node: NodeId, name: &str) -> Option<String>;

    /// An element's attribute names in document order.
    fn attribute_names(&self, node: NodeId) -> Vec<String>;

    /// The concatenated text of a node and its descendants.
    fn text_content(&self, node: NodeId) -> String;

    /// The connected element with an `id`.
    fn element_by_id(&self, id: &str) -> Option<NodeId>;

    /// Connected elements matching a CSS selector, in document order.
    ///
    /// # Errors
    ///
    /// * The selector cannot be parsed.
    fn query_selector_all(&self, selector: &str) -> Result<Vec<NodeId>, HtmlError>;

    /// Create a detached HTML element.
    fn create_element(&mut self, tag: &str) -> NodeId;

    /// Create a detached text node.
    fn create_text(&mut self, text: &str) -> NodeId;

    /// Insert `child` into `parent` before `before`, or at the end. A child that
    /// already has a parent moves.
    ///
    /// # Errors
    ///
    /// * A node does not exist.
    /// * `before` is not a child of `parent`.
    fn insert_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), HtmlError>;

    /// Detach a node from its parent. It stays alive until released.
    ///
    /// # Errors
    ///
    /// * The node does not exist.
    fn remove(&mut self, node: NodeId) -> Result<(), HtmlError>;

    /// Set an element attribute.
    ///
    /// # Errors
    ///
    /// * The node does not exist or is not an element.
    fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), HtmlError>;

    /// Remove an element attribute.
    ///
    /// # Errors
    ///
    /// * The node does not exist or is not an element.
    fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), HtmlError>;

    /// Replace a node's children with one text node, or a text node's text.
    ///
    /// # Errors
    ///
    /// * The node does not exist.
    fn set_text_content(&mut self, node: NodeId, text: &str) -> Result<(), HtmlError>;

    /// The caller no longer references `node`. A detached subtree whose root is
    /// released is freed; connected nodes are unaffected.
    fn release(&mut self, node: NodeId);
}

/// The cascade over a [`Dom`].
pub trait StyleEngine: Dom {
    /// The computed style subset of an element, cascading first if needed.
    fn computed_style(&mut self, node: NodeId) -> Option<ComputedStyle>;

    /// Set one inline style property (`element.style.setProperty`).
    ///
    /// # Errors
    ///
    /// * The node does not exist or is not an element.
    fn set_style_property(
        &mut self,
        node: NodeId,
        property: &str,
        value: &str,
    ) -> Result<(), HtmlError>;
}

/// Layout on the terminal cell grid.
pub trait LayoutEngine {
    /// Lay the document out for `viewport`.
    ///
    /// # Errors
    ///
    /// * Layout fails.
    fn layout(&mut self, viewport: Viewport) -> Result<LayoutSnapshot, HtmlError>;

    /// A node's border box from the latest layout.
    fn node_rect(&self, node: NodeId) -> Option<CellRect>;

    /// The deepest element painted at `point` in the latest layout.
    fn hit_test(&self, point: CellPoint) -> Option<NodeId>;
}

/// What an island's pixels are drawn from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IslandContent {
    /// SVG markup.
    Svg {
        /// The complete `<svg>` document.
        source: Arc<str>,
    },
    /// Decoded pixels.
    Pixels(RasterImage),
}

/// Draws island content to pixels.
pub trait Rasterizer: Send {
    /// Draw `content` at `size` pixels.
    ///
    /// # Errors
    ///
    /// * The content cannot be decoded or drawn.
    fn rasterize(
        &mut self,
        content: &IslandContent,
        size: PixelSize,
    ) -> Result<RasterImage, HtmlError>;
}

/// A loaded document as every seam sees it.
pub trait Page: StyleEngine + LayoutEngine {
    /// The base URL relative references resolve against.
    fn base_url(&self) -> &str;

    /// The content an island's pixels are drawn from.
    ///
    /// # Errors
    ///
    /// * The island does not exist in the latest layout or has no content.
    fn island_content(&self, island: IslandId) -> Result<IslandContent, HtmlError>;

    /// Process completed resource loads and other pending work.
    fn tick(&mut self, now: Duration) -> Dirty;
}

/// Runs scripts against a [`Page`] through the facade traits only.
///
/// No backend implements this yet; static pages render without it.
pub trait ScriptEngine: Send {
    /// Evaluate a classic script.
    ///
    /// # Errors
    ///
    /// * The script throws or exceeds a resource bound.
    fn evaluate(&mut self, page: &mut dyn Page, source: &str) -> Result<(), HtmlError>;

    /// Run timers and animation callbacks due at `now`.
    ///
    /// # Errors
    ///
    /// * A callback exceeds a resource bound.
    fn tick(&mut self, page: &mut dyn Page, now: Duration) -> Result<Dirty, HtmlError>;
}
