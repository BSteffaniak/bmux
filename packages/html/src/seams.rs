//! The engine seams. Each trait exchanges only facade types, so any seam can be
//! replaced by another implementation without touching consumers or the other
//! seams.
//!
//! * [`Dom`] and [`StyleEngine`] are paired: a style engine cascades over its
//!   own DOM, so they are replaced together.
//! * [`LayoutEngine`] turns computed styles into a cell-grid [`LayoutSnapshot`].
//! * [`Rasterizer`] draws island content to pixels.
//! * [`ScriptEngine`] runs scripts against any [`Page`] through these traits.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::models::{
    Activation, CellPoint, CellRect, ComputedStyle, ConsoleMessage, Dirty, DispatchFlags,
    DispatchInit, DispatchStep, ErrorKind, EventTargetId, HtmlError, IslandId, LayoutSnapshot,
    ListenOptions, NodeId, PixelSize, RasterImage, Viewport,
};
pub use crate::models::{DomEvent, EventDetail};

/// The HTML namespace.
pub const HTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";
/// The SVG namespace.
pub const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
/// The `MathML` namespace.
pub const MATHML_NAMESPACE: &str = "http://www.w3.org/1998/Math/MathML";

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

    /// An element's namespace URI (HTML elements report [`HTML_NAMESPACE`]).
    fn namespace(&self, node: NodeId) -> Option<String> {
        self.tag_name(node).map(|_| HTML_NAMESPACE.to_string())
    }

    /// Create a detached element in `namespace` ([`SVG_NAMESPACE`] for SVG).
    /// Backends without other namespaces create an HTML element.
    fn create_element_ns(&mut self, namespace: &str, tag: &str) -> NodeId {
        let _ = namespace;
        self.create_element(tag)
    }

    /// Create a detached comment.
    fn create_comment(&mut self, text: &str) -> NodeId;

    /// Replace an element's children with `html` parsed as a fragment in the
    /// element's context.
    ///
    /// # Errors
    ///
    /// * The node does not exist or is not an element.
    fn set_inner_html(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError>;

    /// Whether a node is in the document.
    fn is_connected(&self, node: NodeId) -> bool {
        let document = self.document();
        let mut current = Some(node);
        while let Some(at) = current {
            if at == document {
                return true;
            }
            current = self.parent(at);
        }
        false
    }

    /// Elements matching a CSS selector among the descendants of `root`
    /// (connected or not), in document order.
    ///
    /// # Errors
    ///
    /// * The selector cannot be parsed.
    fn query_selector_all_in(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Vec<NodeId>, HtmlError> {
        let all = self.query_selector_all(selector)?;
        Ok(all
            .into_iter()
            .filter(|&node| {
                let mut current = self.parent(node);
                while let Some(at) = current {
                    if at == root {
                        return true;
                    }
                    current = self.parent(at);
                }
                false
            })
            .collect())
    }

    /// Whether an element matches a CSS selector.
    ///
    /// # Errors
    ///
    /// * The selector cannot be parsed.
    fn matches(&self, node: NodeId, selector: &str) -> Result<bool, HtmlError> {
        let mut root = node;
        while let Some(parent) = self.parent(root) {
            root = parent;
        }
        if root == node {
            return Ok(false);
        }
        Ok(self.query_selector_all_in(root, selector)?.contains(&node))
    }

    /// Attach a shadow root to `host` (`attachShadow`), open or closed.
    ///
    /// # Errors
    ///
    /// * The element cannot host a shadow root (its error message is the `DOMException`
    ///   name), or the backend has no shadow DOM (the default).
    fn attach_shadow(&mut self, host: NodeId, open: bool) -> Result<NodeId, HtmlError> {
        let _ = (host, open);
        Err(HtmlError::new(ErrorKind::NotFound, "NotSupportedError"))
    }

    /// The shadow root of `host` (open or closed), if it has one.
    fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        let _ = host;
        None
    }

    /// Replace a shadow root's adopted stylesheets with these CSS texts. The default
    /// ignores them.
    fn set_adopted_style_sheets(&mut self, root: NodeId, sheets: Vec<String>) {
        let _ = (root, sheets);
    }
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

    /// The computed value of any CSS property (`getComputedStyle`), serialized
    /// as CSS, or `None` when the property is unknown or the node is not an
    /// element.
    fn computed_property(&mut self, node: NodeId, property: &str) -> Option<String> {
        let _ = (node, property);
        None
    }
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

    /// Whether the document changed since the latest layout, so geometry
    /// queries need a new one.
    fn needs_layout(&self) -> bool {
        true
    }

    /// A node's border box from the latest layout in CSS pixels (`[x, y, width, height]`),
    /// for script geometry. Backends that lay out in pixels report their unsnapped
    /// geometry; the default scales [`Self::node_rect`] by the latest viewport's cell size.
    fn node_rect_px(&self, node: NodeId) -> Option<[f64; 4]> {
        let _ = node;
        None
    }
}

/// What an island's pixels are drawn from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IslandContent {
    /// SVG markup.
    Svg {
        /// The complete `<svg>` document.
        source: Arc<str>,
    },
    /// An SVG document already parsed for drawing (an inline `<svg>` lowered from the
    /// DOM, or a decoded SVG image).
    PreparedSvg(PreparedSvg),
    /// Decoded pixels.
    Pixels(RasterImage),
}

/// A parsed SVG document, ready to draw at any size.
///
/// Opaque: it is built by backends with the `svg-raster` feature and drawn by its
/// rasterizer. Two values are equal when they share the same parsed document.
#[derive(Clone)]
pub struct PreparedSvg {
    #[cfg(feature = "svg-raster")]
    pub(crate) tree: Arc<bmux_svg::Tree>,
    /// The document's own size in CSS px.
    pub(crate) size: (f32, f32),
}

impl PreparedSvg {
    /// The document's own size in CSS px (`width` / `height`, else its `viewBox`).
    #[must_use]
    pub const fn size(&self) -> (f32, f32) {
        self.size
    }
}

impl std::fmt::Debug for PreparedSvg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSvg")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl PartialEq for PreparedSvg {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(feature = "svg-raster")]
        {
            Arc::ptr_eq(&self.tree, &other.tree)
        }
        #[cfg(not(feature = "svg-raster"))]
        {
            let _ = other;
            false
        }
    }
}

impl Eq for PreparedSvg {}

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

    /// The current content of the inline `<svg>` element `svg`, as scripts left it.
    ///
    /// The default serializes the subtree through the [`Dom`] seam (with each
    /// `<foreignObject>` replaced by SVG text); backends whose DOM an SVG renderer reads
    /// directly can lower it without serializing.
    fn svg_content(&self, svg: NodeId) -> IslandContent {
        IslandContent::Svg {
            source: crate::svg_markup::serialize(self, svg).into(),
        }
    }

    /// Process completed resource loads and other pending work.
    fn tick(&mut self, now: Duration) -> Dirty;

    /// Replace the document's content with a new parse of `source`, keeping the nodes whose
    /// tag, namespace and attributes are unchanged (see [`crate::StreamingDocument`]).
    ///
    /// # Errors
    ///
    /// * The backend cannot replace its source (the default).
    fn replace_source(&mut self, source: &str) -> Result<(), HtmlError> {
        let _ = source;
        Err(HtmlError::new(
            crate::models::ErrorKind::Load,
            "this backend cannot replace its source",
        ))
    }

    /// Continue parsing to the next parser-inserted script and return it (the script
    /// engine runs it, writing with [`Self::parser_write`], then asks again), or `None` when
    /// the document is fully parsed. Backends that parse up front return `None` (the
    /// default).
    fn next_parser_script(&mut self) -> Option<NodeId> {
        None
    }

    /// Insert markup at the paused parser's insertion point (`document.write` from a
    /// parser-inserted script). The default ignores it.
    fn parser_write(&mut self, markup: &str) {
        let _ = markup;
    }

    /// The document moved focus to `node` (for `:focus` styling).
    fn focus_changed(&mut self, node: Option<NodeId>) {
        let _ = node;
    }

    /// The pointer moved over `node` (for `:hover` styling).
    fn hover_changed(&mut self, node: Option<NodeId>) {
        let _ = node;
    }

    /// Whether the document keeps event listener lists and dispatches events itself
    /// ([`Self::listen`], [`Self::dispatch_begin`]); script engines keep their own lists
    /// otherwise (the default).
    fn hosts_events(&self) -> bool {
        false
    }

    /// Register a script listener (`callback` is the script engine's handle for it) on
    /// `target`. Returns `false` when it was already registered or the document does not
    /// host events.
    fn listen(
        &mut self,
        target: EventTargetId,
        event_type: &str,
        callback: u64,
        options: ListenOptions,
    ) -> bool {
        let _ = (target, event_type, callback, options);
        false
    }

    /// Remove a script listener.
    fn unlisten(&mut self, target: EventTargetId, event_type: &str, callback: u64, capture: bool) {
        let _ = (target, event_type, callback, capture);
    }

    /// Start dispatching an event at `target` through the document's own dispatch (event
    /// path with shadow retargeting, capture / target / bubble). Returns a handle and the
    /// event path (for `composedPath()`), or `None` when the document does not host events.
    fn dispatch_begin(
        &mut self,
        target: EventTargetId,
        init: &DispatchInit,
    ) -> Option<(u64, Vec<EventTargetId>)> {
        let _ = (target, init);
        None
    }

    /// The next listener call of a dispatch, given the script engine's propagation state
    /// after the previous call; `None` when the dispatch has no more listeners to call.
    fn dispatch_next(&mut self, handle: u64, flags: DispatchFlags) -> Option<DispatchStep> {
        let _ = (handle, flags);
        None
    }

    /// End a dispatch. Returns whether its default action should run (not canceled).
    fn dispatch_finish(&mut self, handle: u64, flags: DispatchFlags) -> bool {
        let _ = handle;
        !flags.canceled
    }

    /// The islands a [`Self::screenshot`] at `scale` draws, with their size in device
    /// pixels (none by default).
    fn screenshot_islands(&self, scale: f32) -> Vec<(IslandId, PixelSize)> {
        let _ = scale;
        Vec::new()
    }

    /// Draw the latest layout's whole document in pixels at `scale` device pixels per CSS
    /// px, with `islands` holding the pixels of the islands it draws.
    ///
    /// # Errors
    ///
    /// * The backend has no pixel painter (the default), or nothing was laid out yet.
    fn screenshot(
        &mut self,
        scale: f32,
        islands: &BTreeMap<IslandId, RasterImage>,
    ) -> Result<RasterImage, HtmlError> {
        let _ = (scale, islands);
        Err(HtmlError::new(
            crate::models::ErrorKind::Raster,
            "this backend cannot paint pixels",
        ))
    }
}

/// A page shared between the document and its script engine.
///
/// Both live on the document's worker thread. Script bindings borrow the page
/// only for the duration of one call, never across script callbacks.
pub type SharedPage = Rc<RefCell<dyn Page>>;

/// Something a script asked the document to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptRequest {
    /// Move focus (`element.focus()`, `element.blur()`). The script already
    /// fired the focus events.
    Focus(Option<NodeId>),
    /// Run an element's activation behavior after a script-dispatched click
    /// (`element.click()`): follow a link, submit a form, toggle a
    /// disclosure. `toggled` is set when the click checked or unchecked a box,
    /// which then fires `input` and `change`.
    Activate {
        /// The clicked element.
        node: NodeId,
        /// Whether a checkbox or radio button changed state.
        toggled: bool,
    },
}

/// Runs scripts against a [`SharedPage`] through the facade traits only.
///
/// An engine is created for one page on the page's worker thread and never
/// names a backend type, so any DOM or layout backend can run the same
/// bindings. Exceptions thrown by page scripts are reported to the console,
/// not returned: one failing script does not stop the others or the render.
pub trait ScriptEngine {
    /// Run the document's `<script>` elements in order, then fire
    /// `DOMContentLoaded` and `load`.
    ///
    /// # Errors
    ///
    /// * The engine stopped (a resource bound was exceeded or it failed).
    fn run_document_scripts(&mut self) -> Result<Dirty, HtmlError>;

    /// Evaluate a classic script and return its completion value as text.
    ///
    /// # Errors
    ///
    /// * The script throws (the error carries the exception message), or the
    ///   engine stopped.
    fn evaluate(&mut self, source: &str) -> Result<String, HtmlError>;

    /// Run timers, animation frames, and observer callbacks due at `now`.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn tick(&mut self, now: Duration) -> Result<Dirty, HtmlError>;

    /// Dispatch a DOM event to listeners. Returns whether the default action
    /// should run (no listener called `preventDefault`).
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn dispatch_event(&mut self, event: &DomEvent) -> Result<bool, HtmlError>;

    /// The document was laid out for `viewport`: deliver `resize` events and
    /// resize observations.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn laid_out(&mut self, viewport: Viewport) -> Result<Dirty, HtmlError>;

    /// The bitmap size of a `<canvas>` element scripts draw on.
    fn canvas_size(&self, node: NodeId) -> Option<PixelSize>;

    /// The pixels of a `<canvas>` element scripts have drawn on.
    fn canvas_pixels(&mut self, node: NodeId) -> Option<RasterImage>;

    /// Navigation, form submission, and host-bridge requests made since the
    /// last call.
    fn take_activations(&mut self) -> Vec<Activation>;

    /// Focus changes and element activations scripts requested since the last
    /// call, for the document to carry out.
    fn take_requests(&mut self) -> Vec<ScriptRequest>;

    /// Console messages logged since the last call.
    fn take_console(&mut self) -> Vec<ConsoleMessage>;

    /// Whether canvas pixels changed since the last call.
    fn take_painted(&mut self) -> bool;

    /// Whether scripts laid the document out themselves since the last call (a geometry query
    /// after a change), so the host's latest layout no longer shows the document.
    fn take_relaid(&mut self) -> bool {
        false
    }

    /// The document URL after same-document navigations (the history API or
    /// fragment links); `None` while it is still the URL it loaded with.
    fn location(&self) -> Option<String> {
        None
    }

    /// When the next timer or animation frame is due, if any.
    fn next_wake(&self) -> Option<Duration>;

    /// Collect garbage now (freeing detached nodes nothing references).
    fn collect_garbage(&mut self);
}

/// An error for a script engine that no longer runs.
#[must_use]
pub fn script_stopped(reason: &str) -> HtmlError {
    HtmlError::new(ErrorKind::Limit, format!("scripts stopped: {reason}"))
}
