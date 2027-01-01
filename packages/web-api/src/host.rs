//! What the web platform needs from the document that hosts it.
//!
//! A [`WebHost`] is the page as the bindings see it: a DOM addressed by
//! [`NodeId`], layout geometry, the network and storage under the page's
//! policy, and the host's side effects (navigation, focus, activation, bridge
//! calls). Hosts implement it over their own engine seams; nothing here names
//! a DOM, layout, or JavaScript engine type.

use std::rc::Rc;

use bmux_html_models::{
    ConsoleLevel, DispatchFlags, DispatchInit, DispatchStep, EventTargetId, ListenOptions, NodeId,
    NodeInit, QualifiedAttribute, TopLayerKind, Viewport,
};

/// The DOM `nodeType` of an element.
/// The document of an `<iframe>`'s browsing context (see [`WebHost::open_frame`]).
pub struct FrameDocument {
    /// The frame's document, as the web platform sees it.
    pub host: std::rc::Rc<dyn WebHost>,
    /// The document's URL (`about:srcdoc`, `about:blank`, or the fetched `src`).
    pub url: String,
    /// It has its parent's origin (`srcdoc`, `about:blank`); otherwise its URL's.
    pub inherits_origin: bool,
    /// Its origin is a new opaque one whatever its URL (`sandbox` without
    /// `allow-same-origin`).
    pub opaque_origin: bool,
    /// Whether scripts may run in it (`sandbox` without `allow-scripts`: no).
    pub scripts: bool,
    /// The frame's id in the page's layout ([`FrameId::TOP`] when it is not shown): the
    /// host's events at its nodes carry it ([`NodeId::frame`]).
    pub frame: bmux_html_models::FrameId,
}

impl std::fmt::Debug for FrameDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameDocument")
            .field("url", &self.url)
            .field("inherits_origin", &self.inherits_origin)
            .field("opaque_origin", &self.opaque_origin)
            .field("scripts", &self.scripts)
            .finish_non_exhaustive()
    }
}

pub const ELEMENT_NODE: u16 = 1;
/// The DOM `nodeType` of a text node.
pub const TEXT_NODE: u16 = 3;
/// The DOM `nodeType` of a CDATA section.
pub const CDATA_SECTION_NODE: u16 = 4;
/// The DOM `nodeType` of a comment.
pub const COMMENT_NODE: u16 = 8;
/// The DOM `nodeType` of a document.
pub const DOCUMENT_NODE: u16 = 9;
/// The DOM `nodeType` of a processing instruction.
pub const PROCESSING_INSTRUCTION_NODE: u16 = 7;
/// The DOM `nodeType` of a document type.
pub const DOCUMENT_TYPE_NODE: u16 = 10;
/// The DOM `nodeType` of a document fragment.
pub const DOCUMENT_FRAGMENT_NODE: u16 = 11;

/// A decoded image scripts can draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadedImage {
    /// The host's handle for it.
    pub handle: u32,
    /// Its width in pixels.
    pub width: u32,
    /// Its height in pixels.
    pub height: u32,
}

/// A script's `fetch()` / `XMLHttpRequest` request, as `new Request(input, init)` resolved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    /// The method (upper-cased for the standard methods).
    pub method: String,
    /// The URL, resolved against the document.
    pub url: String,
    /// Header pairs in the order the script gave them.
    pub headers: Vec<(String, String)>,
    /// The body, when there is one.
    pub body: Option<Vec<u8>>,
    /// `mode`: `cors`, `no-cors`, `same-origin` or `navigate`.
    pub mode: String,
    /// `credentials`: `omit`, `same-origin` or `include`.
    pub credentials: String,
    /// `integrity` metadata.
    pub integrity: String,
}

/// What a script's `fetch()` / `XMLHttpRequest` receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResponse {
    /// `Response.type` (`basic`, `cors`, `opaque`, ...).
    pub response_type: String,
    /// `Response.url` (empty for opaque responses).
    pub url: String,
    /// `Response.redirected`.
    pub redirected: bool,
    /// `Response.status`.
    pub status: u16,
    /// `Response.statusText`.
    pub status_text: String,
    /// The headers scripts may see, in `Headers` iteration order.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

/// Text metrics in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextMetrics {
    /// The advance width.
    pub width: f64,
    /// The ascent above the baseline.
    pub ascent: f64,
    /// The descent below the baseline.
    pub descent: f64,
}

/// Which storage of a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StorageKind {
    /// `localStorage`.
    Local,
    /// `sessionStorage`.
    Session,
}

/// A change of storage by another document, as its `storage` event tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageEvent {
    /// Which storage changed.
    pub kind: StorageKind,
    /// The key; `None`: it was cleared.
    pub key: Option<String>,
    /// What it had.
    pub old: Option<String>,
    /// What it has now.
    pub new: Option<String>,
    /// The URL of the document that changed it.
    pub url: String,
}

/// How a same-document URL change happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UrlChange {
    /// `history.pushState` or a fragment navigation added an entry.
    Push,
    /// `history.replaceState` (or `location.replace` of a fragment) replaced
    /// the current entry.
    Replace,
    /// History traversal (`history.back()` and similar) moved to the document's entry of this
    /// index.
    Traverse(usize),
}

/// The document a web platform instance runs in.
///
/// Every method takes `&self`: hosts keep their mutable state behind interior
/// mutability, and no method is called while another is running. Methods
/// given a node that no longer exists return `None`, an empty value, or an
/// error.
pub trait WebHost {
    // ---- memory ----

    /// Has the host call `stop` once when the page exceeds its memory bound
    /// ([`bmux_html_models::ResourceLimits::page_memory_bytes`]): it interrupts scripts.
    fn watch_memory(&self, stop: Rc<dyn Fn()>) {
        let _ = stop;
    }
    /// Whether the page exceeded its memory bound (it stays so).
    fn memory_over(&self) -> bool {
        false
    }
    /// Whether the page holds so much that it is worth collecting the script heap, whose
    /// garbage may be all that refers to much of it.
    fn wants_collection(&self) -> bool {
        false
    }
    /// Notes that garbage was collected and what it held released.
    fn collected(&self) {}

    // ---- tree ----

    /// The document node.
    fn document(&self) -> NodeId;
    /// A node's DOM `nodeType` (`0` for internal nodes); `None` when it does
    /// not exist.
    fn node_type(&self, node: NodeId) -> Option<u16>;
    /// An element's lower-case local name.
    fn tag_name(&self, node: NodeId) -> Option<String>;
    /// An element's namespace URI.
    fn namespace(&self, node: NodeId) -> Option<String>;
    /// A node's parent.
    fn parent(&self, node: NodeId) -> Option<NodeId>;
    /// A node's children in tree order.
    fn children(&self, node: NodeId) -> Vec<NodeId>;
    /// The HTML elements at and below `root` whose name has a hyphen, as the names of all custom
    /// elements do, in tree order; what is in a shadow tree comes before its host's children.
    fn hyphenated(&self, root: NodeId) -> Vec<NodeId>;
    /// The number of a new range before the first child of `node`. The host moves the two ends
    /// of a range as the DOM standard says when the tree or a text changes.
    fn create_range(&self, node: NodeId) -> u64;
    /// The two ends of a range, each a node and an offset; `None` when the nodes are gone.
    fn range(&self, range: u64) -> Option<((NodeId, usize), (NodeId, usize))>;
    /// Move a range.
    fn set_range(&self, range: u64, start: (NodeId, usize), end: (NodeId, usize));
    /// Forget a range.
    fn drop_range(&self, range: u64);
    /// Replace `count` UTF-16 units from `offset` on in the data of a text, a comment or a
    /// processing instruction.
    fn replace_data(&self, node: NodeId, offset: usize, count: usize, data: &str);
    /// Split a text at the UTF-16 offset `offset`: the new text after it.
    fn split_text(&self, node: NodeId, offset: usize) -> Option<NodeId>;
    /// Join the texts below `node` that are next to each other, and remove empty ones.
    fn normalize(&self, node: NodeId);
    /// The fragment that holds the contents of a `template` element (its `nodeType` is
    /// [`crate::DOCUMENT_FRAGMENT_NODE`]); they are not its children. Or the inert document
    /// that the contents of the templates of a document belong to, once there is one.
    fn template_contents(&self, node: NodeId) -> Option<NodeId>;
    /// The `template` element whose contents the fragment `node` holds, or the document whose
    /// templates' contents belong to the document `node`.
    fn template_host(&self, node: NodeId) -> Option<NodeId>;
    /// All that goes when `node` is released: its children and its template contents.
    fn owned(&self, node: NodeId) -> Vec<NodeId> {
        let mut nodes = self.children(node);
        nodes.extend(self.template_contents(node));
        nodes
    }
    /// What `node` is in: its parent, or its template when it holds the contents of one.
    fn owner(&self, node: NodeId) -> Option<NodeId> {
        self.parent(node).or_else(|| self.template_host(node))
    }
    /// A node's first child.
    fn first_child(&self, node: NodeId) -> Option<NodeId>;
    /// A node's last child.
    fn last_child(&self, node: NodeId) -> Option<NodeId>;
    /// The sibling after a node.
    fn next_sibling(&self, node: NodeId) -> Option<NodeId>;
    /// The sibling before a node.
    fn previous_sibling(&self, node: NodeId) -> Option<NodeId>;
    /// A place for a `NodeIterator` below `root`, at first before it. It moves as the DOM
    /// standard says when nodes are removed.
    fn node_iterator(&self, root: NodeId) -> u64;
    /// The node a place is at, and whether it is before it; `None` when it is gone.
    fn node_iterator_at(&self, iterator: u64) -> Option<(NodeId, bool)>;
    /// Move a place.
    fn move_node_iterator(&self, iterator: u64, node: NodeId, before: bool);
    /// Forget a place.
    fn drop_node_iterator(&self, iterator: u64);
    /// The `<iframe>`s put into the document since the last call, in that order. One may have
    /// left it again, or be there twice.
    fn take_inserted_frames(&self) -> Vec<NodeId>;
    /// Whether a node is in the document (this one, not an inert one).
    fn is_connected(&self, node: NodeId) -> bool;
    /// Whether a node is in a document, this one or an inert one.
    fn is_in_document(&self, node: NodeId) -> bool;
    /// The document a node belongs to (a document belongs to itself).
    fn node_document(&self, node: NodeId) -> Option<NodeId>;
    /// A new empty document, for HTML or for XML. It is inert: nothing in it is shown, runs
    /// or loads.
    fn create_document(&self, html: bool) -> NodeId;
    /// A new inert document of `html`, whose templates may declare shadow roots when
    /// `shadow_roots`; `None` when the page's memory is full.
    fn parse_document(&self, html: &str, shadow_roots: bool) -> Option<NodeId>;
    /// Move a node, with what is in it, from its parent and its document to `document`.
    fn adopt(&self, node: NodeId, document: NodeId);
    /// A new detached node of `document`; `None` when its name or data is not valid.
    fn create_node(&self, document: NodeId, init: NodeInit<'_>) -> Option<NodeId>;
    /// The names of a node: the prefix and the local name of an element (in their case), the
    /// name, the public and the system identifier of a document type, the target of a
    /// processing instruction.
    fn names(&self, node: NodeId) -> Vec<String>;
    /// A new detached HTML element.
    fn create_element(&self, tag: &str) -> NodeId;
    /// A new detached element in `namespace`.
    fn create_element_ns(&self, namespace: &str, tag: &str) -> NodeId;
    /// A new detached text node.
    fn create_text(&self, text: &str) -> NodeId;
    /// A new detached comment.
    fn create_comment(&self, text: &str) -> NodeId;
    /// Insert `child` into `parent` before `before` (at the end without one),
    /// moving it from where it was.
    ///
    /// # Errors
    ///
    /// * A node does not exist or the insertion is not allowed.
    fn insert_before(
        &self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), String>;
    /// Detach a node from its parent.
    fn remove(&self, node: NodeId);
    /// Free a detached subtree nothing refers to any more.
    fn release(&self, node: NodeId);

    // ---- attributes and text ----

    /// An attribute's value.
    fn attribute(&self, node: NodeId, name: &str) -> Option<String>;
    /// Set an attribute.
    ///
    /// # Errors
    ///
    /// * The node does not exist.
    fn set_attribute(&self, node: NodeId, name: &str, value: &str) -> Result<(), String>;
    /// The attributes of an element with their namespaces.
    fn attributes(&self, node: NodeId) -> Vec<QualifiedAttribute>;
    /// Set the attribute with a namespace and the local part of a name, which may have a
    /// prefix.
    ///
    /// # Errors
    ///
    /// * The node is no element, or the name does not go with the namespace (the name of the
    ///   `DOMException`).
    fn set_attribute_ns(
        &self,
        node: NodeId,
        namespace: &str,
        name: &str,
        value: &str,
    ) -> Result<(), String>;
    /// Remove an attribute.
    fn remove_attribute(&self, node: NodeId, name: &str);
    /// An element's attribute names in order.
    fn attribute_names(&self, node: NodeId) -> Vec<String>;
    /// A node's text content.
    fn text_content(&self, node: NodeId) -> String;
    /// Replace a node's text (its children, for an element).
    fn set_text_content(&self, node: NodeId, text: &str);
    /// Replace an element's children with parsed HTML.
    ///
    /// # Errors
    ///
    /// * The backend cannot parse fragments.
    fn set_inner_html(&self, node: NodeId, html: &str) -> Result<(), String>;

    /// As [`Self::set_inner_html`], but the templates in `html` may declare shadow roots.
    ///
    /// # Errors
    ///
    /// * The backend cannot parse fragments.
    fn set_html_unsafe(&self, node: NodeId, html: &str) -> Result<(), String>;

    // ---- queries ----

    /// The element with an `id`.
    fn element_by_id(&self, id: &str) -> Option<NodeId>;
    /// The elements that `name` stands for as a global of the page, in document order: those
    /// with that `id`, and the forms, images, frames, embeds and objects with that `name`.
    fn named_elements(&self, name: &str) -> Vec<NodeId>;
    /// Descendants of `root` matching `selector`, in tree order.
    ///
    /// # Errors
    ///
    /// * The selector is invalid.
    fn query_selector_all(&self, root: NodeId, selector: &str) -> Result<Vec<NodeId>, String>;
    /// The first of [`Self::query_selector_all`].
    ///
    /// # Errors
    ///
    /// * The selector is invalid.
    fn query_selector(&self, root: NodeId, selector: &str) -> Result<Option<NodeId>, String> {
        Ok(self.query_selector_all(root, selector)?.into_iter().next())
    }
    /// Whether an element matches `selector`.
    ///
    /// # Errors
    ///
    /// * The selector is invalid.
    fn matches(&self, node: NodeId, selector: &str) -> Result<bool, String>;

    // ---- events ----

    /// Whether the document keeps listener lists and dispatches events itself (the
    /// prelude then registers node and window listeners with [`Self::listen`] and
    /// dispatches through [`Self::dispatch_begin`]); otherwise the prelude keeps its own
    /// lists (the default).
    fn hosts_events(&self) -> bool {
        false
    }

    /// Register a listener; `callback` is the prelude's handle for it.
    fn listen(
        &self,
        target: EventTargetId,
        event_type: &str,
        callback: u64,
        options: ListenOptions,
    ) -> bool {
        let _ = (target, event_type, callback, options);
        false
    }

    /// Remove a listener.
    fn unlisten(&self, target: EventTargetId, event_type: &str, callback: u64, capture: bool) {
        let _ = (target, event_type, callback, capture);
    }

    /// Start a dispatch: a handle and the event path.
    fn dispatch_begin(
        &self,
        target: EventTargetId,
        init: &DispatchInit,
    ) -> Option<(u64, Vec<EventTargetId>)> {
        let _ = (target, init);
        None
    }

    /// The next listener call of a dispatch.
    fn dispatch_next(&self, handle: u64, flags: DispatchFlags) -> Option<DispatchStep> {
        let _ = (handle, flags);
        None
    }

    /// End a dispatch; whether its default action should run.
    fn dispatch_finish(&self, handle: u64, flags: DispatchFlags) -> bool {
        let _ = handle;
        !flags.canceled
    }

    // ---- shadow DOM ----

    /// Attach a shadow root to `host` (`attachShadow({ mode })`, `mode` being `open` or
    /// `closed`). The error is a `DOMException` name: `NotSupportedError` when the element
    /// cannot host one (or the host has no shadow DOM, the default), `InvalidStateError` when
    /// it already has one.
    ///
    /// # Errors
    ///
    /// * The element cannot host a shadow root.
    fn attach_shadow(&self, host: NodeId, mode: &str, manual: bool) -> Result<NodeId, String> {
        let _ = (host, mode, manual);
        Err("NotSupportedError".into())
    }

    /// Has `slot`, of a shadow tree whose slots are assigned by hand (`manual`), show `nodes`.
    fn assign_slot(&self, slot: NodeId, nodes: &[NodeId]) {
        let _ = (slot, nodes);
    }

    /// The shadow root of `host`, open or closed (scripts expose only open ones).
    fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        let _ = host;
        None
    }

    /// The nodes that `slot` shows, or with `flatten` what is shown in the end: those of slots
    /// among them, and its own children where it has none. None without shadow DOM (the
    /// default).
    fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        let _ = (slot, flatten);
        Vec::new()
    }

    /// The slot of an open shadow tree that `node` is shown in.
    fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        let _ = node;
        None
    }

    /// The slots that got or lost nodes since the last time, for their `slotchange` events.
    fn take_slot_changes(&self) -> Vec<NodeId> {
        Vec::new()
    }

    /// Replace the adopted stylesheets (`adoptedStyleSheets`) of a shadow root with these
    /// CSS texts. The default ignores them.
    fn set_adopted_style_sheets(&self, root: NodeId, sheets: Vec<String>) {
        let _ = (root, sheets);
    }

    // ---- style and layout ----

    /// A connected element's border box in CSS pixels (`[x, y, width,
    /// height]`), laying the document out first when it changed.
    fn node_rect(&self, node: NodeId) -> Option<[f64; 4]>;
    /// The border box of `node` (`[x, y, width, height]` in document px), then what the scroll
    /// containers around it show of it, up to `root` if that is given (`[left, top, right,
    /// bottom]`; the right is left of the left, or the bottom above the top, if that is nothing),
    /// and then the scrollport of `root`. `None` if it has no box, or is not in `root`.
    fn seen_rect(&self, node: NodeId, root: Option<NodeId>) -> Option<Vec<f64>> {
        let [x, y, width, height] = self.node_rect(node)?;
        let mut seen = vec![x, y, width, height, x, y, x + width, y + height];
        if let Some(root) = root {
            seen.extend(self.node_rect(root)?);
        }
        Some(seen)
    }
    /// A script scrolls the document so that `top` (document px) is at the top of the view, as far
    /// as it goes. Where that is, in the document as it is shown and as scripts measure it;
    /// `None` if it cannot be scrolled.
    fn scroll_view(&self, top: f64) -> Option<[f64; 2]> {
        let _ = top;
        None
    }
    /// Where the view of the document starts and ends, in document px as scripts measure it.
    fn view_span(&self) -> [f64; 2] {
        let viewport = self.viewport();
        [
            0.0,
            f64::from(viewport.rows) * f64::from(viewport.cell_px.height),
        ]
    }
    /// Where `y`, in document px as scripts measure it, is in the document as it is shown.
    fn shown_y(&self, y: f64) -> f64 {
        y
    }
    /// The element at a cell of the latest layout.
    fn hit_test(&self, col: u32, row: u32) -> Option<NodeId>;
    /// An element's CSSOM scroll metrics in CSS pixels (`[scrollLeft, scrollTop,
    /// scrollWidth, scrollHeight]`). The default reports none (scripts fall back to the
    /// border box, unscrolled).
    fn scroll_metrics(&self, node: NodeId) -> Option<[f64; 4]> {
        let _ = node;
        None
    }
    /// An element's CSSOM client metrics in CSS pixels (`[clientLeft, clientTop,
    /// clientWidth, clientHeight]`). The default reports none (scripts fall back to the
    /// border box).
    fn client_metrics(&self, node: NodeId) -> Option<[f64; 4]> {
        let _ = node;
        None
    }
    /// Scroll a scroll container to `(left, top)` CSS pixels (`NaN` keeps an axis), clamped
    /// to its scroll range (`scrollTop = …`, `scrollTo`, `scrollBy`). The default ignores
    /// it.
    fn set_scroll(&self, node: NodeId, left: f64, top: f64) {
        let _ = (node, left, top);
    }
    /// Scroll an element into view (`scrollIntoView`): its scroll containers scroll so it
    /// shows where `block` / `inline` (`start`, `center`, `end`, `nearest`) say, and the
    /// host is asked to show the rest. The default ignores it.
    fn scroll_into_view(&self, node: NodeId, block: &str, inline: &str) {
        let _ = (node, block, inline);
    }
    /// A computed CSS property value.
    fn computed_property(&self, node: NodeId, property: &str) -> Option<String>;
    /// The viewport the document was last laid out in.
    fn viewport(&self) -> Viewport;
    /// Whether the media query list `query` matches ([`Self::viewport`]). `None` (the default):
    /// the few features that need no CSS engine are looked at.
    fn matches_media(&self, query: &str) -> Option<bool> {
        let _ = query;
        None
    }
    /// Whether stylesheets support `property` with `value`, or without a `property` the
    /// `@supports` condition `value`. By default nothing is.
    fn supports_css(&self, property: Option<&str>, value: &str) -> bool {
        let _ = (property, value);
        false
    }

    // ---- window ----

    /// Log a console message.
    fn log(&self, level: ConsoleLevel, text: String);
    /// [`Self::log`] of something from the script `name` at `line`, as stack traces have them.
    fn log_at(&self, level: ConsoleLevel, text: String, place: Option<(String, u32)>) {
        let _ = place;
        self.log(level, text);
    }
    /// The address and line people know for `line` of the script `name` in stack traces: for a
    /// script in the document's source, those of the document.
    fn script_place(&self, name: &str, line: u32) -> (String, u32) {
        (name.to_string(), line)
    }
    /// The document's base URL.
    fn base_url(&self) -> String;
    /// Resolve `href` against the document base.
    fn resolve(&self, href: &str) -> String;
    /// A script asked to navigate to another document, which takes the place of this one in the
    /// session history if `replace`.
    fn navigate(&self, href: &str, replace: bool);
    /// A script asked to go `delta` entries in the session history, which is further than the
    /// document's own entries go.
    fn traverse(&self, delta: i32) {
        let _ = delta;
    }
    /// A script asked for a new top-level browsing context (`window.open` with a target no
    /// frame of the page has): `href` (empty for `about:blank`) under the name `target`
    /// (`_blank` for none), with no `opener` when `noopener`. Returns whether the host
    /// opened one; the default navigates this document instead, as before.
    fn open_window(&self, href: &str, target: &str, noopener: bool, handle: u64) -> bool {
        let _ = (target, noopener, handle);
        if !href.is_empty() {
            self.navigate(href, false);
        }
        false
    }
    /// A script posted `data` (serialized) to the window `handle` of another top-level
    /// context (0: this page's opener), for a page with origin `target_origin` (or `*`).
    /// The default drops it.
    fn post_to_window(&self, handle: u64, data: &str, target_origin: &str) {
        let _ = (handle, data, target_origin);
    }
    /// A script closed the window `handle` it opened. The default ignores it.
    fn close_window(&self, handle: u64) {
        let _ = handle;
    }
    /// The document of the browsing context `element` (an `<iframe>`) hosts: its `srcdoc`,
    /// or its `src` fetched under the page policy, or `about:blank`. `within` are the URLs of
    /// the documents it would be in: one of them loads as an empty document, as it would never
    /// end. Called once per frame, when a script first reaches it or it is its turn to load.
    /// `None` when the host has no frames (the default) or the element has no browsing context.
    fn open_frame(&self, element: NodeId, within: &[String]) -> Option<FrameDocument> {
        let _ = (element, within);
        None
    }
    /// The browsing context of the `<iframe>` `element` ended (it left the document, or gets
    /// another document): its document no longer shows.
    fn close_frame(&self, element: NodeId) {
        let _ = element;
    }
    /// The document URL changed without loading another document (history
    /// API or fragment navigation).
    fn url_changed(&self, href: &str, change: UrlChange) {
        let _ = (href, change);
    }
    /// A script moved focus (it already fired the focus events).
    fn focus(&self, node: Option<NodeId>);
    /// How a node shows as a popover (`None`: it is none).
    fn popover_kind(&self, node: NodeId) -> Option<TopLayerKind> {
        let _ = node;
        None
    }
    /// How a node shows over the page now, if it does.
    fn top_layer_kind(&self, node: NodeId) -> Option<TopLayerKind> {
        let _ = node;
        None
    }
    /// Show a node over the page, opened by `from`, when `focused` has the focus.
    fn enter_top_layer(
        &self,
        node: NodeId,
        kind: TopLayerKind,
        from: Option<NodeId>,
        focused: Option<NodeId>,
    ) {
        let _ = (node, kind, from, focused);
    }
    /// Take a node out of the top layer. Returns what had the focus when it entered, or `None`
    /// when it was not there.
    fn leave_top_layer(&self, node: NodeId) -> Option<Option<NodeId>> {
        let _ = node;
        None
    }
    /// The popovers to close, the topmost first, when `opening` opens from `from`.
    fn popovers_to_close(&self, opening: Option<NodeId>, from: Option<NodeId>) -> Vec<NodeId> {
        let _ = (opening, from);
        Vec::new()
    }
    /// The popovers that close when `node` does, the topmost first.
    fn popovers_over(&self, node: NodeId) -> Vec<NodeId> {
        let _ = node;
        Vec::new()
    }
    /// What gets the focus in a dialog or popover that opens, if anything does.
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
    fn set_dialog_value(&self, dialog: NodeId, value: &str) {
        let _ = (dialog, value);
    }
    /// Run an element's activation behavior after a script-dispatched click.
    fn activate(&self, node: NodeId, toggled: bool);
    /// Submit a form (`form.submit()`, `requestSubmit()`).
    fn submit(&self, form: NodeId, submitter: Option<NodeId>);
    /// The host bridge objects: each global name with its methods.
    fn bridges(&self) -> Vec<(String, Vec<String>)>;
    /// Call a bridge method with a JSON payload; the JSON reply, if any.
    fn bridge_call(&self, global: &str, method: &str, payload: &str) -> Option<String>;

    // ---- network and storage ----

    /// Load the script at `url` (already resolved) under the page's network policy.
    ///
    /// # Errors
    ///
    /// * The policy denies it or the resource cannot be loaded.
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String>;
    /// Whether the page's Content Security Policy lets the inline `<script>` element `node`
    /// with text `source` run. The default allows every inline script.
    fn allows_inline_script(&self, node: NodeId, source: &str) -> bool {
        let _ = (node, source);
        true
    }
    /// Parses on to the next script of a document that is parsed as its scripts run, and
    /// applies what the elements up to there declare. `None` at the end, and for a document
    /// parsed before.
    fn next_parser_script(&self) -> Option<NodeId> {
        None
    }
    /// Whether [`Self::next_parser_script`] was `None` only because the document's source did
    /// not come any further: it is to be asked again after an arrival ([`Self::arrivals`]).
    fn awaits_source(&self) -> bool {
        false
    }
    /// Puts `markup` (`document.write`) in front of what is still to be parsed.
    fn parser_write(&self, markup: &str) {
        let _ = markup;
    }
    /// The document script pass is about to run the script element `node`: the host applies
    /// what the document declared before it (`<meta>` CSP, `<base>`). The default does
    /// nothing.
    fn script_starting(&self, node: NodeId) {
        let _ = node;
    }
    /// Whether the CSP lets the event handler attribute `source` on `node` compile
    /// (`script-src-attr`, hashes only with `'unsafe-hashes'`). The default allows it.
    fn allows_inline_handler(&self, node: NodeId, source: &str) -> bool {
        let _ = (node, source);
        true
    }
    /// Whether the CSP lets scripts compile strings (`eval`, `new Function`, string timers),
    /// reporting the violation when `report`. The default allows it.
    fn allows_eval(&self, report: bool) -> bool {
        let _ = report;
        true
    }
    /// [`Self::allows_eval`] reporting a violation (enforced or report-only) with the
    /// position of the script that compiles the string (`file`, 1-based `line` and
    /// `column`), when known. The default is [`Self::allows_eval`].
    fn allows_eval_at(&self, location: Option<(&str, u32, u32)>) -> bool {
        let _ = location;
        self.allows_eval(true)
    }
    /// Whether compiling strings now would be a CSP violation (enforced or report-only),
    /// without reporting it: the page asks before it works out where the script runs.
    /// The default: never.
    fn eval_violates(&self) -> bool {
        false
    }
    /// Whether the document has any CSP policy (the page skips its checks otherwise).
    /// The default: none.
    fn has_csp(&self) -> bool {
        false
    }
    /// Whether the CSP requires Trusted Types for script sinks (`require-trusted-types-for
    /// 'script'`, enforced or report-only). The default does not.
    fn trusted_types_required(&self) -> bool {
        false
    }
    /// Whether the CSP's `trusted-types` lets a Trusted Types policy named `name` be created
    /// (after the ones this document created), reporting a violation otherwise. The
    /// default allows it.
    fn create_trusted_types_policy(&self, name: &str) -> bool {
        let _ = name;
        true
    }
    /// A plain string `sample` reached the Trusted Types sink `sink` with no policy to turn
    /// it into a trusted value: report the violation, and answer whether an enforced
    /// policy blocks it. The default does not.
    fn trusted_types_sink(&self, sink: &str, sample: &str) -> bool {
        let _ = (sink, sample);
        false
    }
    /// A script wrote `node`'s style attribute through the CSSOM (`element.style`), as
    /// `text`: CSP `style-src` does not govern it.
    fn cssom_style(&self, node: NodeId, text: &str) {
        let _ = (node, text);
    }
    /// Fetch the script of the `<script src>` element `node` (with its `crossorigin`
    /// attribute's CORS mode). The default is [`Self::fetch`].
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch`].
    fn fetch_script_element(&self, node: NodeId, url: &str) -> Result<Vec<u8>, String> {
        let _ = node;
        self.fetch(url)
    }
    /// Starts to load a script beside the page, unless it did already: that of the
    /// `<script src>` element `node`, or a module another one imports (`None`). `is_module`: with
    /// what it imports. Whether [`Self::fetch_script_element`] or [`Self::fetch`] gives it
    /// without waiting for the network. The default loads nothing ahead, so scripts wait for
    /// each other's downloads.
    fn load_script_ahead(&self, node: Option<NodeId>, url: &str, is_module: bool) -> bool {
        let _ = (node, url, is_module);
        true
    }
    /// The specifiers that a module which went ahead imports statically, once it is there.
    fn imports_ahead(&self, node: Option<NodeId>, url: &str) -> Option<std::sync::Arc<[String]>> {
        let _ = (node, url);
        None
    }
    /// Whether scripts have to wait for something else of the document: its stylesheets, whose
    /// styles they may read. The default has none that load beside the page.
    fn holds_scripts(&self) -> bool {
        false
    }
    /// Waits until [`Self::holds_scripts`] is over, for documents whose scripts run in one go
    /// (those of frames).
    fn wait_for_styles(&self) {}
    /// What time it is in the document, if that goes on while scripts run. By default it is
    /// that of the last tick.
    fn live_time(&self) -> Option<std::time::Duration> {
        None
    }
    /// How many loads beside the page have ended so far.
    fn arrivals(&self) -> u64 {
        0
    }
    /// Has the host call `extend` with the time a script had to wait for the network in one of
    /// its calls, which does not count as the script's.
    fn watch_waits(&self, extend: Rc<dyn Fn(std::time::Duration)>) {
        let _ = extend;
    }
    /// Run a script's `fetch()` / `XMLHttpRequest` request (Fetch Standard semantics: the
    /// request header guard, CORS, CSP `connect-src`, mixed content and the page policy).
    ///
    /// The default answers `GET` and `HEAD` through [`Self::fetch`] as a same-origin
    /// response; hosts with a fetch implementation override it.
    ///
    /// # Errors
    ///
    /// * A network error, which scripts see as `TypeError: Failed to fetch`.
    fn fetch_request(&self, request: &FetchRequest) -> Result<FetchResponse, String> {
        if !matches!(request.method.as_str(), "GET" | "HEAD") {
            return Err(format!("{} requests are not supported", request.method));
        }
        let body = self.fetch(&request.url)?;
        Ok(FetchResponse {
            response_type: "basic".to_string(),
            url: request.url.clone(),
            redirected: false,
            status: 200,
            status_text: "OK".to_string(),
            headers: vec![(
                "content-type".to_string(),
                crate::content_type(&request.url).to_string(),
            )],
            body,
        })
    }
    /// The document's requests that go on beside the page. `None` (the default): scripts wait in
    /// [`Self::fetch_request`] for each whole response.
    fn requests(&self) -> Option<&dyn crate::PageRequests> {
        None
    }
    /// `URL.createObjectURL` added a blob URL (`blob:<origin>/<uuid>`) to the document's
    /// blob URL store, for the document's own loads of it (images, styles, scripts). Script
    /// `fetch()` and `XMLHttpRequest` read blob URLs from the bindings' own store, so the
    /// default, which ignores it, only leaves those loads failing.
    fn register_blob(&self, url: &str, bytes: Vec<u8>, content_type: &str) {
        let _ = (url, bytes, content_type);
    }
    /// `URL.revokeObjectURL` removed a blob URL from the store.
    fn revoke_blob(&self, url: &str) {
        let _ = url;
    }
    /// Whether the document may have storage: not one of an origin that is like no other.
    fn has_storage(&self) -> bool;
    /// A number that is another one once the tree changed (or, unless `structure`, an attribute);
    /// `None` if the document does not count that.
    fn tree_version(&self, structure: bool) -> Option<u64> {
        let _ = structure;
        None
    }
    /// A value in storage.
    fn storage_get(&self, kind: StorageKind, key: &str) -> Option<String>;
    /// Set a value in storage; `false` when it exceeds the quota.
    fn storage_set(&self, kind: StorageKind, key: &str, value: &str) -> bool;
    /// Remove a value from storage.
    fn storage_remove(&self, kind: StorageKind, key: &str);
    /// Clear storage.
    fn storage_clear(&self, kind: StorageKind);
    /// The keys in storage, in order.
    fn storage_keys(&self, kind: StorageKind) -> Vec<String>;
    /// How many values there are in storage.
    fn storage_len(&self, kind: StorageKind) -> usize {
        self.storage_keys(kind).len()
    }
    /// The document listens for `storage` events.
    fn watch_storage(&self) {}
    /// Whether other documents changed what this one watches. [`crate::WebPlatform::next_wake`]
    /// is due then.
    fn has_storage_events(&self) -> bool {
        false
    }
    /// Those changes, in order.
    fn take_storage_events(&self) -> Vec<StorageEvent> {
        Vec::new()
    }

    // ---- text, images and canvas ----

    /// Measure `text` in a CSS `font`.
    fn measure_text(&self, font: &str, text: &str) -> TextMetrics;
    /// Starts to load an image beside the page, unless it did already. Whether
    /// [`Self::load_image`] gives it without waiting for the network. The default loads nothing
    /// ahead, so scripts wait for their images.
    fn load_image_ahead(&self, url: &str) -> bool {
        let _ = url;
        true
    }
    /// Load and decode an image (`url` resolved against the base). One that cannot be drawn on
    /// a canvas (an SVG document) has the handle 0.
    ///
    /// # Errors
    ///
    /// * It cannot be fetched or decoded.
    fn load_image(&self, url: &str) -> Result<LoadedImage, String>;
    /// Whether the document has the image at `url` already, or knows that there is none.
    fn has_image(&self, url: &str) -> bool {
        let _ = url;
        false
    }
    /// The URL of the image that an `<img>` shows, as the document has it, and how many of its
    /// pixels are a CSS pixel; `None` if it names none.
    fn image_source(&self, node: NodeId) -> Option<(String, f64)> {
        let url = self.attribute(node, "src")?;
        (!url.trim().is_empty()).then_some((url, 1.0))
    }
    /// Size (and with `reset`, clear) a canvas's bitmap.
    fn canvas_resize(&self, node: NodeId, width: f64, height: f64, reset: bool);
    /// Call a Canvas 2D method; numeric results (for `measureText` and
    /// `isPointInPath`).
    fn canvas_call(
        &self,
        node: NodeId,
        method: &str,
        args: &[f64],
        text: Option<&str>,
    ) -> Option<Vec<f64>>;
    /// Set a Canvas 2D property (`gradient` is a gradient index or `-1`).
    fn canvas_set(&self, node: NodeId, property: &str, value: &str, gradient: f64);
    /// Create a gradient; its index, or `-1`.
    fn canvas_gradient(
        &self,
        node: NodeId,
        kind: &str,
        args: &[f64],
        stops: &[(f64, String)],
    ) -> f64;
    /// Create a pattern of an image handle (or another canvas, when `from_canvas`) for a
    /// canvas, repeated as `repetition` says with the pattern matrix `transform`; its index
    /// (usable wherever a gradient index is), or `-1` (an empty image, or no canvas).
    fn canvas_pattern(
        &self,
        node: NodeId,
        source: f64,
        from_canvas: bool,
        repetition: &str,
        transform: [f64; 6],
    ) -> f64 {
        let _ = (node, source, from_canvas, repetition, transform);
        -1.0
    }
    /// A canvas bitmap as a `data:` URL in `mime` (hosts may answer PNG for any type;
    /// `data:,` for an empty canvas).
    fn canvas_data_url(&self, node: NodeId, mime: &str, quality: Option<f64>) -> String {
        let _ = (node, mime, quality);
        "data:,".to_owned()
    }
    /// Draw an image handle (or another canvas) into a canvas.
    fn canvas_draw_image(&self, node: NodeId, source: f64, from_canvas: bool, rect: [f64; 8]);
    /// Read RGBA pixels from a canvas.
    fn canvas_read(&self, node: NodeId, x: f64, y: f64, width: f64, height: f64) -> Vec<u8>;
    /// Write RGBA pixels into a canvas.
    fn canvas_write(&self, node: NodeId, data: &[u8], width: f64, height: f64, x: f64, y: f64);
}
