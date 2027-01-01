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
    ListenOptions, NodeId, NodeInit, PixelSize, QualifiedAttribute, RasterImage, SnapshotRequest,
    TopLayerKind, Viewport,
};
pub use crate::models::{DomEvent, EventDetail};

/// A point in a document: a node, and an offset among its children or in its data.
pub type Boundary = (NodeId, usize);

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
    /// A CDATA section (of an XML document).
    CData,
    /// A comment.
    Comment,
    /// A document type.
    Doctype,
    /// A processing instruction.
    ProcessingInstruction,
    /// The contents of a template, or a shadow root.
    Fragment,
    /// Any other node.
    Other,
}

/// A document tree that can be read and mutated.
///
/// Mutations mark the document dirty; the next [`LayoutEngine::layout`] reflects
/// them. Methods given a node that no longer exists return `None`, an empty
/// value, or an error of kind [`crate::models::ErrorKind::NotFound`].
pub trait Dom {
    /// The number of a new range before the first child of `node`. The host moves the two ends
    /// of a range as the DOM standard says when the tree or a text changes.
    fn create_range(&mut self, node: NodeId) -> u64;

    /// The two ends of a range; `None` when the nodes are gone.
    fn range(&self, range: u64) -> Option<(Boundary, Boundary)>;

    /// Move a range.
    fn set_range(&mut self, range: u64, start: Boundary, end: Boundary);

    /// Forget a range.
    fn drop_range(&mut self, range: u64);

    /// Replace `count` UTF-16 units from `offset` on in the data of a text, a comment or a
    /// processing instruction.
    fn replace_data(&mut self, node: NodeId, offset: usize, count: usize, data: &str);

    /// Split a text at the UTF-16 offset `offset`: the new text after it.
    fn split_text(&mut self, node: NodeId, offset: usize) -> Option<NodeId>;

    /// Join the texts below `node` that are next to each other, and remove empty ones.
    fn normalize(&mut self, node: NodeId);

    /// The document root.
    fn document(&self) -> NodeId;

    /// A node's parent.
    fn parent(&self, node: NodeId) -> Option<NodeId>;

    /// A node's children in document order.
    fn children(&self, node: NodeId) -> Vec<NodeId>;

    /// The HTML elements at and below `root` whose name has a hyphen, in tree order; what is in
    /// a shadow tree comes before its host's children.
    fn hyphenated(&self, root: NodeId) -> Vec<NodeId> {
        let mut found = Vec::new();
        let mut next = vec![root];
        while let Some(node) = next.pop() {
            if self.tag_name(node).is_some_and(|name| name.contains('-'))
                && self.namespace(node).as_deref() == Some("http://www.w3.org/1999/xhtml")
            {
                found.push(node);
            }
            next.extend(self.children(node).into_iter().rev());
            next.extend(self.shadow_root(node));
        }
        found
    }

    /// A node's first child.
    fn first_child(&self, node: NodeId) -> Option<NodeId> {
        self.children(node).first().copied()
    }

    /// A node's last child.
    fn last_child(&self, node: NodeId) -> Option<NodeId> {
        self.children(node).last().copied()
    }

    /// The sibling after a node.
    fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        let siblings = self.children(self.parent(node)?);
        let at = siblings.iter().position(|&sibling| sibling == node)?;
        siblings.get(at.checked_add(1)?).copied()
    }

    /// The sibling before a node.
    fn previous_sibling(&self, node: NodeId) -> Option<NodeId> {
        let siblings = self.children(self.parent(node)?);
        let at = siblings.iter().position(|&sibling| sibling == node)?;
        siblings.get(at.checked_sub(1)?).copied()
    }

    /// A place for a `NodeIterator` below `root`, at first before it. It moves as the DOM
    /// standard says when nodes are removed.
    fn node_iterator(&mut self, root: NodeId) -> u64 {
        let _ = root;
        0
    }

    /// The node a place is at, and whether it is before it; `None` when it is gone.
    fn node_iterator_at(&self, iterator: u64) -> Option<(NodeId, bool)> {
        let _ = iterator;
        None
    }

    /// Move a place.
    fn move_node_iterator(&mut self, iterator: u64, node: NodeId, before: bool) {
        let _ = (iterator, node, before);
    }

    /// Forget a place.
    fn drop_node_iterator(&mut self, iterator: u64) {
        let _ = iterator;
    }

    /// The document a node belongs to: this one, or an inert one, such as that of the
    /// contents of templates (a document belongs to itself).
    fn node_document(&self, node: NodeId) -> Option<NodeId>;

    /// Whether a node is in a document, this one or an inert one.
    fn is_in_document(&self, node: NodeId) -> bool;

    /// A new empty document next to this one, for HTML or for XML. It is inert: nothing in it
    /// is shown, runs or loads.
    fn create_document(&mut self, html: bool) -> NodeId;

    /// A new inert document of `html`, whose templates may declare shadow roots when
    /// `shadow_roots`.
    fn parse_document(&mut self, html: &str, shadow_roots: bool) -> NodeId;

    /// Move a node, with what is in it, from its parent and its document to `document`.
    fn adopt(&mut self, node: NodeId, document: NodeId);

    /// A new detached node of `document`; `None` when its name or data is not valid.
    fn create_node(&mut self, document: NodeId, init: NodeInit<'_>) -> Option<NodeId>;

    /// The names of a node: the prefix and the local name of an element (in their case), the
    /// name, the public and the system identifier of a document type, the target of a
    /// processing instruction.
    fn names(&self, node: NodeId) -> Vec<String>;

    /// The attributes of an element with their namespaces.
    fn attributes(&self, node: NodeId) -> Vec<QualifiedAttribute>;

    /// Set the attribute with a namespace and the local part of a name, which may have a
    /// prefix.
    ///
    /// # Errors
    ///
    /// * The node is no element, or the name does not go with the namespace.
    fn set_attribute_ns(
        &mut self,
        node: NodeId,
        namespace: &str,
        name: &str,
        value: &str,
    ) -> Result<(), HtmlError>;

    /// The fragment that holds the contents of a `template` element. They are not its
    /// children, and not in the document. Or the inert document that the contents of the
    /// templates of a document belong to, once there is one.
    fn template_contents(&self, node: NodeId) -> Option<NodeId> {
        let _ = node;
        None
    }

    /// The `template` element whose contents the fragment `node` holds, or the document whose
    /// templates' contents belong to the document `node`.
    fn template_host(&self, node: NodeId) -> Option<NodeId> {
        let _ = node;
        None
    }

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

    /// The elements that `name` stands for as a global of the page, in document order: those
    /// with that `id`, and the forms, images, frames, embeds and objects with that `name`.
    fn named_elements(&self, name: &str) -> Vec<NodeId>;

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

    /// Replace an element's children (the contents of a `template`) with `html` parsed as a
    /// fragment in the element's context.
    ///
    /// # Errors
    ///
    /// * The node does not exist or is not an element.
    fn set_inner_html(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError>;

    /// As [`Self::set_inner_html`], but the templates in `html` may declare shadow roots (the
    /// default does not know any).
    ///
    /// # Errors
    ///
    /// * The node does not exist or is not an element.
    fn set_html_unsafe(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError> {
        self.set_inner_html(node, html)
    }

    /// The `<iframe>`s put into the document since the last call, in that order. One may have
    /// left it again, or be there twice.
    fn take_inserted_frames(&mut self) -> Vec<NodeId>;

    /// Whether a node is in the document (this one, not an inert one).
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

    /// The first of [`Self::query_selector_all_in`].
    ///
    /// # Errors
    ///
    /// * The selector cannot be parsed.
    fn query_selector_in(&self, root: NodeId, selector: &str) -> Result<Option<NodeId>, HtmlError> {
        let all = self.query_selector_all_in(root, selector)?;
        Ok(all.into_iter().next())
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
    fn attach_shadow(
        &mut self,
        host: NodeId,
        open: bool,
        manual: bool,
    ) -> Result<NodeId, HtmlError> {
        let _ = (host, open, manual);
        Err(HtmlError::new(ErrorKind::NotFound, "NotSupportedError"))
    }

    /// Has `slot`, of a shadow tree whose slots are assigned by hand, show `nodes`.
    fn assign_slot(&mut self, slot: NodeId, nodes: &[NodeId]) {
        let _ = (slot, nodes);
    }

    /// The shadow root of `host` (open or closed), if it has one.
    fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        let _ = host;
        None
    }

    /// The nodes that `slot` shows (with `flatten`, those in the end: see `WebHost`).
    fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        let _ = (slot, flatten);
        Vec::new()
    }

    /// The slot of an open shadow tree that `node` is shown in.
    fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        let _ = node;
        None
    }

    /// The slots that got or lost nodes since the last time.
    fn take_slot_changes(&mut self) -> Vec<NodeId> {
        Vec::new()
    }

    /// Replace a shadow root's adopted stylesheets with these CSS texts. The default
    /// ignores them.
    fn set_adopted_style_sheets(&mut self, root: NodeId, sheets: Vec<String>) {
        let _ = (root, sheets);
    }

    /// The bytes the document's nodes, attributes and text hold (0: not counted).
    fn memory_bytes(&self) -> u64 {
        0
    }

    /// Leave out what markup (the document's own, or [`Self::set_inner_html`]) would add
    /// past `bytes` of [`Self::memory_bytes`]. The default has no limit.
    fn set_memory_limit(&mut self, bytes: u64) {
        let _ = bytes;
    }

    /// Whether markup may have been left out for the memory limit.
    fn memory_full(&self) -> bool {
        false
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

    /// The same without what only a layout tells: a size or a margin is as the style has it
    /// (`auto`, `50%`). By default [`Self::computed_property`].
    fn property_before_layout(&mut self, node: NodeId, property: &str) -> Option<String> {
        self.computed_property(node, property)
    }

    /// [`Self::property_before_layout`] of each of `properties` (empty for `None`), which can
    /// take less time than asking for one after the other.
    fn properties_before_layout(&mut self, node: NodeId, properties: &[&str]) -> Vec<String> {
        properties
            .iter()
            .map(|property| {
                self.property_before_layout(node, property)
                    .unwrap_or_default()
            })
            .collect()
    }

    /// [`Self::computed_property`] with sizes and margins as in the layout that is shown, for
    /// those who read a page after it was laid out: it makes no other layout, as those for
    /// scripts can be. That one is made for cells: text takes whole ones, and margins around
    /// the page are left out. By default the same.
    fn property_as_laid_out(&mut self, node: NodeId, property: &str) -> Option<String> {
        self.computed_property(node, property)
    }

    /// Whether the media query list `query` matches when the document is shown in `viewport`, as
    /// for its stylesheets. `None` (the default) when that is not known.
    fn matches_media(&self, query: &str, viewport: Viewport) -> Option<bool> {
        let _ = (query, viewport);
        None
    }

    /// Whether stylesheets support `property` with `value`, or without a `property` the
    /// `@supports` condition `value`. By default nothing is.
    fn supports_css(&self, property: Option<&str>, value: &str) -> bool {
        let _ = (property, value);
        false
    }

    /// A number that elements have in common only when [`Self::property_before_layout`] is the
    /// same for them, for every property, until the document changes. `None` when that is not
    /// known.
    fn style_identity(&mut self, node: NodeId) -> Option<u64> {
        let _ = node;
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

    /// The deepest element painted at `point` in the latest layout (a frame document's
    /// node, namespaced by its frame, where a frame shows: [`NodeId::frame`]).
    fn hit_test(&self, point: CellPoint) -> Option<NodeId>;

    /// Paint only the root content on document rows `rows` (the host shows those) from the
    /// next layout on, with a margin, or all of it (`None`). Snapshots say which rows they
    /// list (`LayoutSnapshot::root_rows`). Backends that cannot window paint everything.
    fn set_root_window(&mut self, rows: Option<std::ops::Range<u32>>) {
        let _ = rows;
    }

    /// Lay out on up to `threads` threads (1: on the engine's own thread alone). Layouts
    /// come out the same at any count; a simulated engine always uses one.
    fn set_layout_threads(&mut self, threads: usize) {
        let _ = threads;
    }

    // ---- frames ----
    //
    // A frame document is a page of its own, shown in its `<iframe>` (see the crate
    // README, "Frames"). The page owns the frame's root scroll and composes the frame's
    // snapshot into its own; frames of frames are their frame page's. The defaults show
    // no frames.

    /// Show `frame` in the `<iframe>` `element` (this page's own node) from the next layout
    /// on, replacing any frame shown there.
    fn attach_frame(&mut self, element: NodeId, frame: crate::frames::Subdocument) {
        let _ = (element, frame);
    }

    /// Stop showing the frame of `element`.
    fn detach_frame(&mut self, element: NodeId) {
        let _ = element;
    }

    /// The frames this page shows, by `<iframe>` element.
    fn frames(&self) -> Vec<(NodeId, crate::frames::Subdocument)> {
        Vec::new()
    }

    /// The frame showing at `point` of the latest layout, with the cell in the frame
    /// document (its root scroll applied). A frame's own frames are found by asking its
    /// page in turn.
    fn frame_at(&self, point: CellPoint) -> Option<crate::frames::FrameHit> {
        let _ = point;
        None
    }

    /// Scroll the root of the frame shown in `element` by `cols` / `rows` cells; whether it
    /// moved (the next layout shows it).
    fn scroll_frame(&mut self, element: NodeId, cols: i32, rows: i32) -> bool {
        let _ = (element, cols, rows);
        false
    }

    /// Bring script geometry ([`Self::node_rect_px`] and the like) up to date for
    /// `viewport`, and return whether that laid the page out as [`Self::layout`] does.
    /// Backends with a layout of their own for scripts make only that one: the page then
    /// still needs its layout ([`Self::needs_layout`]). The default lays out.
    ///
    /// # Errors
    ///
    /// If the document cannot be laid out.
    fn prepare_geometry(&mut self, viewport: Viewport) -> Result<bool, HtmlError> {
        let is_needed = self.needs_layout();
        if is_needed {
            self.layout(viewport)?;
        }
        Ok(is_needed)
    }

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

    /// Where `y` px down the document that is shown is in the document as scripts measure it
    /// ([`Self::node_rect_px`]), or the other way round if not `to_script`. By default the same.
    fn map_y(&self, y: f64, to_script: bool) -> f64 {
        let _ = to_script;
        y
    }

    /// The height of the document in CSS px as it is shown, and as scripts measure it; `None`
    /// without a layout.
    fn document_heights(&self) -> Option<(f64, f64)> {
        None
    }

    /// [`Self::node_rect_px`] in the layout that is shown (see
    /// [`StyleEngine::property_as_laid_out`]). By default the same.
    fn node_rect_px_as_laid_out(&self, node: NodeId) -> Option<[f64; 4]> {
        self.node_rect_px(node)
    }

    // ---- scroll containers ----
    //
    // The host scrolls the document (the root scroller); backends that know scroll
    // containers scroll those themselves. The defaults have none.

    /// The scroll container `node` in the latest layout, if it is one.
    fn scroll_port(&self, node: NodeId) -> Option<ScrollPort> {
        let _ = node;
        None
    }

    /// Every scroll container of the latest layout, outermost first.
    fn scroll_ports(&self) -> Vec<ScrollPort> {
        Vec::new()
    }

    /// The scroll containers that scroll `node`, innermost first (its containing block
    /// chain in the flat tree), or `None` when the backend does not know (callers then
    /// try the node's DOM ancestors).
    fn scroll_ancestors(&self, node: NodeId) -> Option<Vec<NodeId>> {
        let _ = node;
        None
    }

    /// Scroll a scroll container to `(x, y)` CSS px, clamped to its scroll range. Returns
    /// whether its offset changed; the next [`Self::layout`] shows it (and
    /// [`Self::hit_test`] follows it at once).
    fn set_scroll_offset(&mut self, node: NodeId, x: f64, y: f64) -> bool {
        let _ = (node, x, y);
        false
    }

    /// Scroll every scroll container around `node` so it shows (CSSOM View *scroll an
    /// element into view*, innermost first). Returns whether any offset changed.
    fn scroll_into_view(&mut self, node: NodeId, block: ScrollAlign, inline: ScrollAlign) -> bool {
        let _ = (node, block, inline);
        false
    }

    /// The scroll containers whose offsets changed since the last call (for `scroll`
    /// events), in the order they first changed.
    fn take_scrolled(&mut self) -> Vec<NodeId> {
        Vec::new()
    }

    /// The host is about to show `node` (a find match, fragment or focus target it
    /// reveals): from the next layout on, its `content-visibility: auto` ancestors are
    /// relevant to the user and lay their contents out (CSS Contain 2 §4.1), until the
    /// host's window moves on after showing it.
    fn keep_relevant(&mut self, node: NodeId) {
        let _ = node;
    }

    /// The `content-visibility: auto` elements whose skipping of their contents differs
    /// from the last call's report (every one the first time it is laid out), with
    /// whether they skip now (for `contentvisibilityautostatechange` events).
    fn take_skip_changes(&mut self) -> Vec<(NodeId, bool)> {
        Vec::new()
    }

    /// What the latest layout paints of the whole document, as `request` asks: the items
    /// [`Self::layout`]'s snapshot leaves out because a clip hides them entirely or the
    /// root window does not show them included (cut by their clips), on the requested
    /// rows, at the requested scroll offsets, with the whole document's links, anchors and
    /// focus targets when asked. Whole-document queries use it: find in page (the text
    /// that may hold a match), focus traversal and fragment targets (the metadata), list
    /// markers, extraction. Backends build only what the request asks for. `None` when the
    /// backend's layout snapshots leave nothing out (use those).
    fn snapshot(&mut self, request: &SnapshotRequest) -> Option<Arc<LayoutSnapshot>> {
        let _ = request;
        None
    }

    /// The document laid out for print (paged media): with `@media print` styles, on pages
    /// whose boxes come from `setup` and the document's `@page` rules, each page painted
    /// to cells. `None` when the backend cannot paginate.
    fn paginate(&mut self, setup: &PrintSetup) -> Option<Vec<PrintedPage>> {
        let _ = setup;
        None
    }

    /// The islands (images, SVG, canvas) printed page `index` of the latest
    /// [`Self::paginate`] with a raster scale draws, with their size in device pixels at
    /// `scale` (none by default).
    fn printed_islands(&self, index: usize, scale: f32) -> Vec<(IslandId, PixelSize)> {
        let _ = (index, scale);
        Vec::new()
    }

    /// Printed page `index` of the latest [`Self::paginate`] with a raster scale, drawn in
    /// pixels at `scale` with `islands` holding its islands' pixels and with its
    /// page-margin boxes. `None` by default.
    fn printed_raster(
        &self,
        index: usize,
        scale: f32,
        islands: &BTreeMap<IslandId, RasterImage>,
    ) -> Option<RasterImage> {
        let _ = (index, scale, islands);
        None
    }

    /// Drop what the latest [`Self::paginate`] kept for [`Self::printed_raster`].
    fn release_print(&mut self) {}

    /// Whether scrolling changed what the latest layout painted without changing geometry:
    /// the next [`Self::layout`] repaints (cheaply) rather than lays out.
    fn needs_paint(&self) -> bool {
        false
    }

    /// CSSOM scroll metrics of an element in CSS px for scripts: `[scrollLeft, scrollTop,
    /// scrollWidth, scrollHeight]`.
    fn scroll_metrics_px(&self, node: NodeId) -> Option<[f64; 4]> {
        let _ = node;
        None
    }

    /// CSSOM client metrics of an element in CSS px for scripts: `[clientLeft, clientTop,
    /// clientWidth, clientHeight]`.
    fn client_metrics_px(&self, node: NodeId) -> Option<[f64; 4]> {
        let _ = node;
        None
    }
}

/// How to print a document ([`LayoutEngine::paginate`], `Document::paginate`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrintSetup {
    /// The page size (CSS px) for `@page` rules that leave it `auto`.
    pub page: (f32, f32),
    /// The page margins (CSS px: top, right, bottom, left) for rules that leave them `auto`.
    pub margins: [f32; 4],
    /// The cell size pages are painted on.
    pub cell: crate::models::CellPixels,
    /// The host's color scheme.
    pub color_scheme: crate::models::ColorScheme,
    /// Also draw each page's pixels, at this many device pixels per CSS px, with its
    /// images and page-margin boxes.
    pub raster: Option<f32>,
}

impl PrintSetup {
    /// A4 pages with 0.75in (72px) margins, on cells of `cell` size.
    #[must_use]
    pub const fn a4(cell: crate::models::CellPixels) -> Self {
        Self {
            page: (793.7, 1122.5),
            margins: [72.0; 4],
            cell,
            color_scheme: crate::models::ColorScheme::Light,
            raster: None,
        }
    }
}

/// One printed page ([`LayoutEngine::paginate`]).
#[derive(Debug, Clone, PartialEq)]
pub struct PrintedPage {
    /// Its index (0 is the first page).
    pub index: usize,
    /// The named page (`page`) of its content.
    pub name: Option<String>,
    /// Whether it is a left page.
    pub left: bool,
    /// Whether it is blank (a forced `left` / `right` break inserted it).
    pub blank: bool,
    /// Its page box size in CSS px.
    pub size: (f32, f32),
    /// Its margins in CSS px (top, right, bottom, left).
    pub margins: [f32; 4],
    /// The page painted to cells: the page box at the origin, the content in its area.
    pub snapshot: LayoutSnapshot,
    /// Its pixels, when [`PrintSetup::raster`] asked for them.
    pub raster: Option<crate::models::RasterImage>,
}

/// A scroll container as [`LayoutEngine`] reports it, in CSS px of the painted layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollPort {
    /// The element.
    pub node: NodeId,
    /// Its scroll offset (x, y).
    pub offset: (f64, f64),
    /// Its largest offset (x, y): scrollable overflow less the scrollport.
    pub max: (f64, f64),
    /// Its scrollport (padding box) in document px: `[x, y, width, height]`.
    pub rect: [f64; 4],
    /// Whether the user may scroll it along x / y (`overflow` `auto` or `scroll`; `hidden`
    /// scrolls only from scripts).
    pub user: (bool, bool),
    /// Whether it is visible: not clipped away entirely by an ancestor.
    pub visible: bool,
}

impl ScrollPort {
    /// How far it can move by `(dx, dy)` px from where it is (per axis, toward the deltas'
    /// signs), counting only the axes the user may scroll when `user` is set.
    #[must_use]
    pub fn room(&self, (dx, dy): (f64, f64), user: bool) -> (f64, f64) {
        let axis = |delta: f64, offset: f64, max: f64, allowed: bool| {
            if !allowed || delta == 0.0 {
                0.0
            } else if delta > 0.0 {
                (max - offset).max(0.0).min(delta)
            } else {
                -offset.max(0.0).min(-delta)
            }
        };
        (
            axis(dx, self.offset.0, self.max.0, !user || self.user.0),
            axis(dy, self.offset.1, self.max.1, !user || self.user.1),
        )
    }
}

/// Where scrolling an element into view puts it within a scrollport (CSSOM View
/// `ScrollLogicalPosition`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ScrollAlign {
    /// Its start edge at the scrollport's start edge.
    Start,
    /// Centred.
    Center,
    /// Its end edge at the scrollport's end edge.
    End,
    /// The least scrolling that shows it (none when it already shows).
    #[default]
    Nearest,
}

impl ScrollAlign {
    /// Parse a `block` / `inline` option value (`start`, `center`, `end`, `nearest`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "start" => Self::Start,
            "center" => Self::Center,
            "end" => Self::End,
            "nearest" => Self::Nearest,
            _ => return None,
        })
    }

    /// The offset along one axis that puts `[start, start + size)` (in the same
    /// coordinates as the scrollport `[port, port + extent)`, at scroll offset `offset`)
    /// where this alignment says.
    #[must_use]
    pub fn offset(self, offset: f64, port: f64, extent: f64, start: f64, size: f64) -> f64 {
        // Positions in the scrolled content: `start` moves up as the offset grows.
        let top = start - port + offset;
        let bottom = top + size;
        match self {
            Self::Start => top,
            Self::End => bottom - extent,
            Self::Center => top + (size - extent) / 2.0,
            Self::Nearest => {
                let (before, after) = (top < offset, bottom > offset + extent);
                let larger = size > extent;
                if before == after {
                    // Inside the scrollport, or covering it: leave it.
                    offset
                } else if before != larger {
                    top
                } else {
                    bottom - extent
                }
            }
        }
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

/// An image as scripts use it.
#[derive(Debug, Clone)]
pub enum Picture {
    /// Its pixels.
    Pixels(RasterImage),
    /// One that is drawn in any size, with its natural one.
    Drawing(PixelSize),
    /// It cannot be shown.
    Failed,
}

/// A loaded document as every seam sees it.
pub trait Page: StyleEngine + LayoutEngine {
    /// The base URL relative references resolve against.
    fn base_url(&self) -> &str;

    /// Changes whenever a `<meta>` or `<base>` of the document does, comes or goes (it may more
    /// often). `None` (the default) when that is not known.
    fn metadata_version(&self) -> Option<u64> {
        None
    }

    /// The URL of the image that the `<img>` element `node` shows, as the document has it, and how
    /// many of its pixels are a CSS pixel; `None` if it names none.
    fn image_source(&self, node: NodeId) -> Option<(String, f64)> {
        let url = self.attribute(node, "src")?;
        (!url.trim().is_empty()).then_some((url, 1.0))
    }

    /// Whether the document has the image at `url`, or knows that there is none.
    fn has_picture(&self, url: &str) -> bool {
        let _ = url;
        false
    }

    /// The image at `url`, which the document shares with its scripts. It waits for the network
    /// if it did not come yet. `None` (the default) if the document does not do that.
    fn picture(&mut self, url: &str) -> Option<Picture> {
        let _ = url;
        None
    }

    /// Changes whenever a node of any tree here comes, goes or moves and, unless `structure`, when
    /// an attribute changes. `None` (the default) when that is not known.
    fn tree_version(&self, structure: bool) -> Option<u64> {
        let _ = structure;
        None
    }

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

    /// Uses the time that the document waits for its stylesheets, before it is first laid out
    /// for `viewport`, for what can be done with those that came. The default does nothing.
    fn prepare_styles(&mut self, viewport: Viewport) {
        let _ = viewport;
    }

    /// Whether images wait until they are near the view, or the page is done with the rest.
    fn has_later_images(&self) -> bool {
        false
    }

    /// Loads the images that wait ([`Self::has_later_images`]), wherever they are.
    fn load_later_images(&mut self) {}

    /// Starts to load what scripts added links to, without waiting for the next layout. The
    /// default leaves it to that.
    fn load_new_links(&mut self) {}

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

    /// Whether the parser stopped ([`Self::next_parser_script`] was `None`) only as far as the
    /// document's source came: it goes on when more of it does. The default has all of it.
    fn awaits_source(&self) -> bool {
        false
    }

    /// Whether the scripts the parser is paused at wait for the network: until this is called
    /// with `false`, a layout shows what is parsed so far instead of parsing on. The default
    /// ignores it.
    fn hold_parser(&mut self, is_held: bool) {
        let _ = is_held;
    }

    /// The line of the source, counted from 1, that the script [`Self::next_parser_script`] gave
    /// ends on, if the backend knows (the default does not).
    fn parser_line(&mut self) -> Option<u32> {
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

    /// How `node` shows as a popover (`None`: it is none). Without a top layer (the default),
    /// nothing is one.
    fn popover_kind(&self, node: NodeId) -> Option<TopLayerKind> {
        let _ = node;
        None
    }

    /// The modal dialogs and popovers that show, the lowest first.
    fn top_layer(&self) -> Vec<(NodeId, TopLayerKind)> {
        Vec::new()
    }

    /// Show `node` over the rest of the page, opened by `from`, when `focused` has the focus.
    fn enter_top_layer(
        &mut self,
        node: NodeId,
        kind: TopLayerKind,
        from: Option<NodeId>,
        focused: Option<NodeId>,
    ) {
        let _ = (node, kind, from, focused);
    }

    /// Take `node` out of the top layer. Returns what had the focus when it entered, or `None`
    /// when it was not there.
    fn leave_top_layer(&mut self, node: NodeId) -> Option<Option<NodeId>> {
        let _ = node;
        None
    }

    /// The popovers to close, the topmost first, when `opening` opens from `from`, or for a
    /// click on `from` when nothing opens.
    fn popovers_to_close(&self, opening: Option<NodeId>, from: Option<NodeId>) -> Vec<NodeId> {
        let _ = (opening, from);
        Vec::new()
    }

    /// The popovers that close when `node` does, the topmost first.
    fn popovers_over(&self, node: NodeId) -> Vec<NodeId> {
        let _ = node;
        Vec::new()
    }

    /// What gets the focus in the dialog or popover `node` when it opens, if anything does.
    fn top_layer_focus(&self, node: NodeId) -> Option<NodeId> {
        let _ = node;
        None
    }

    /// The `returnValue` of a dialog.
    fn dialog_value(&self, dialog: NodeId) -> String {
        let _ = dialog;
        String::new()
    }

    /// Set the `returnValue` of a dialog.
    fn set_dialog_value(&mut self, dialog: NodeId, value: &str) {
        let _ = (dialog, value);
    }

    /// Whether the user cannot use `node` now: `inert` holds it, or a modal dialog shows over
    /// it.
    fn is_inert(&self, node: NodeId) -> bool {
        let _ = node;
        false
    }

    /// Whether the pointer can be at `node` (not with `pointer-events: none`, and not when it
    /// is inert).
    fn takes_pointer(&self, node: NodeId) -> bool {
        let _ = node;
        true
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
    /// Show the document from this row on (`window.scrollTo`).
    ScrollView(u32),
    /// Show an element (`element.scrollIntoView()`, fragment navigation): the script
    /// already scrolled its scroll containers; the host is asked to show the rest.
    Reveal(NodeId),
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

    /// [`Self::run_document_scripts`] in steps, for a document that loads its scripts beside
    /// the page (see [`crate::NetworkHooks::spawn`]): runs those that can run without waiting
    /// for the network, until `until` at most, in the same order. To be called again until it is
    /// [`crate::models::ScriptProgress::Done`]. The default runs them all.
    ///
    /// # Errors
    ///
    /// * As [`Self::run_document_scripts`].
    fn continue_document_scripts(
        &mut self,
        until: Option<std::time::Instant>,
    ) -> Result<crate::models::ScriptProgress, HtmlError> {
        let _ = until;
        self.run_document_scripts()
            .map(|_| crate::models::ScriptProgress::Done)
    }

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

    /// The page became hidden (`true`) or visible again: `document.visibilityState`
    /// changes and `visibilitychange` fires. The default ignores it.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn set_hidden(&mut self, hidden: bool) -> Result<(), HtmlError> {
        let _ = hidden;
        Ok(())
    }

    /// The host's view of the document starts at `row` now (`None`: it shows all of it):
    /// `scroll` fires if scripts did not scroll it there. The default ignores it.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn view_moved(&mut self, row: Option<u32>) -> Result<(), HtmlError> {
        let _ = row;
        Ok(())
    }

    /// Another document takes the place of this one, which the host would like to keep to come
    /// back to if `keep`: `pagehide` fires, and `unload` if it is not kept. Returns whether it
    /// can be. The default has nobody to tell.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn leave(&mut self, keep: bool) -> Result<bool, HtmlError> {
        Ok(keep)
    }

    /// The host came back to the document it kept: `pageshow` fires.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn come_back(&mut self) -> Result<(), HtmlError> {
        Ok(())
    }

    /// What the document keeps with each of its entries. The default keeps nothing.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn saved_states(&mut self) -> Result<Vec<crate::SavedState>, HtmlError> {
        Ok(Vec::new())
    }

    /// Where the document is in the history of its tab. The default has nobody to tell.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn set_history(&mut self, place: &crate::HistoryPlace) -> Result<(), HtmlError> {
        let _ = place;
        Ok(())
    }

    /// Go `delta` entries in the document's own history. The default has one entry.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn traverse(&mut self, delta: i32) -> Result<(), HtmlError> {
        let _ = delta;
        Ok(())
    }

    /// The document's entries in the session history, if they changed more than `changes` times.
    fn history_since(&self, changes: u64) -> Option<crate::PageHistory> {
        let _ = changes;
        None
    }

    /// Deliver a [`crate::models::WindowEvent`] about a linked top-level context. The default
    /// ignores it.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn window_event(&mut self, event: &crate::models::WindowEvent) -> Result<(), HtmlError> {
        let _ = event;
        Ok(())
    }

    /// A window for a top-level context a link (with `rel=opener`) is opening at `href`: its
    /// handle for [`crate::models::Activation::OpenWindow`] (0: none; the default).
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn link_window(&mut self, href: &str) -> Result<u64, HtmlError> {
        let _ = href;
        Ok(0)
    }

    /// Navigate the frame document `frame` (a link followed in it) to `href`. The default
    /// does nothing.
    ///
    /// # Errors
    ///
    /// * The engine stopped.
    fn navigate_frame(
        &mut self,
        frame: crate::models::FrameId,
        href: &str,
    ) -> Result<(), HtmlError> {
        let _ = (frame, href);
        Ok(())
    }

    /// Count instruction samples by script name (profiles); the default does not.
    fn set_script_profile(&mut self, on: bool) {
        let _ = on;
    }

    /// The instruction samples counted since profiling started, by script name.
    fn take_script_profile(&mut self) -> Vec<(String, u64)> {
        Vec::new()
    }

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

    /// The most bytes the page and its frames held at once outside the script heap, as
    /// counted for [`crate::models::ResourceLimits::page_memory_bytes`].
    fn peak_page_memory(&self) -> u64 {
        0
    }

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

    /// Whether scripts wait for the network: for the head of a response or for a whole body.
    /// Bodies that they read in pieces do not count.
    fn is_loading(&self) -> bool {
        false
    }

    /// Whether scripts wait for anything of the network, the next piece of a body included.
    fn is_receiving(&self) -> bool {
        false
    }

    /// Collect garbage now (freeing detached nodes nothing references).
    fn collect_garbage(&mut self);

    /// Offer the code compiled since the scripts loaded (or since the last offer) to the
    /// process's code cache now; returns whether there was any.
    fn offer_code(&mut self) -> bool {
        false
    }
}

/// An error for a script engine that no longer runs.
#[must_use]
pub fn script_stopped(reason: &str) -> HtmlError {
    HtmlError::new(ErrorKind::Limit, format!("scripts stopped: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::{ScrollAlign, ScrollPort};
    use crate::models::NodeId;

    #[test]
    fn alignment_follows_cssom_view() {
        // A 100px scrollport at y = 50, scrolled by 20: an element at y = 300 (content y
        // 270) and 30px tall.
        let at = |align: ScrollAlign, start: f64, size: f64| {
            align.offset(20.0, 50.0, 100.0, start, size)
        };
        assert!((at(ScrollAlign::Start, 300.0, 30.0) - 270.0).abs() < 1e-9);
        assert!((at(ScrollAlign::End, 300.0, 30.0) - 200.0).abs() < 1e-9);
        assert!((at(ScrollAlign::Center, 300.0, 30.0) - 235.0).abs() < 1e-9);
        // Nearest: below the scrollport aligns the end, above aligns the start, inside
        // stays.
        assert!((at(ScrollAlign::Nearest, 300.0, 30.0) - 200.0).abs() < 1e-9);
        assert!((at(ScrollAlign::Nearest, 40.0, 10.0) - 10.0).abs() < 1e-9);
        assert!((at(ScrollAlign::Nearest, 60.0, 10.0) - 20.0).abs() < 1e-9);
        // Taller than the scrollport and covering it: stays; reaching below it only:
        // aligns its start.
        assert!((at(ScrollAlign::Nearest, 0.0, 500.0) - 20.0).abs() < 1e-9);
        assert!((at(ScrollAlign::Nearest, 100.0, 500.0) - 70.0).abs() < 1e-9);
        assert_eq!(ScrollAlign::parse("center"), Some(ScrollAlign::Center));
        assert_eq!(ScrollAlign::parse("sideways"), None);
    }

    #[test]
    fn room_respects_ranges_and_user_axes() {
        let port = ScrollPort {
            node: NodeId(1),
            offset: (0.0, 10.0),
            max: (0.0, 40.0),
            rect: [0.0, 0.0, 80.0, 32.0],
            user: (false, true),
            visible: true,
        };
        assert_eq!(port.room((5.0, 100.0), true), (0.0, 30.0));
        assert_eq!(port.room((0.0, -100.0), true), (0.0, -10.0));
        let hidden = ScrollPort {
            user: (false, false),
            ..port
        };
        assert_eq!(hidden.room((0.0, 5.0), true), (0.0, 0.0));
        assert_eq!(hidden.room((0.0, 5.0), false), (0.0, 5.0));
    }
}
