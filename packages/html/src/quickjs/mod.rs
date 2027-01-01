//! Page scripts on `QuickJS` through `bmux_web_api`.
//!
//! The web platform (prelude, natives, turns) lives in `bmux_web_api`, written
//! against its engine-neutral `JsRuntime`; this module is its host: a
//! [`WebHost`] over the facade's [`Dom`](crate::Dom),
//! [`StyleEngine`](crate::StyleEngine) and [`LayoutEngine`](crate::LayoutEngine)
//! seams (through [`SharedPage`]), so any DOM or layout backend runs the same
//! scripts. Each document gets its own heap on its own worker thread, with a
//! heap limit, a CPU budget per turn (a script element, a tick's timers and
//! frames, or one event's listeners), and no filesystem, process, or network
//! access beyond what the page policy lets the host's asset resolver answer.

pub mod requests;
pub mod sockets;
mod storage;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use bmux_web_api::{
    BodyRead, FetchAnswer, FrameDocument, LoadedImage, PageRequests, Stopped, StorageEvent,
    StorageKind, TextMetrics, UrlChange, WebHost, WebPlatform,
};

use crate::assets::{AssetLoader, DocumentResponse};
use crate::console::{ConsoleBuffer, bounded};
use crate::models::{
    Activation, CellPoint, ConsoleLevel, ConsoleMessage, Dirty, DispatchFlags, DispatchInit,
    DispatchStep, ErrorKind, EventTargetId, HtmlError, ListenOptions, NodeId, NodeInit, PixelSize,
    QualifiedAttribute, RasterImage, ResourceLimits, ScriptPlace, ScriptProgress, TopLayerKind,
    Viewport,
};
use crate::page_history::PageHistory;
use crate::page_memory::{MemoryShare, PageMemory};
use crate::script::ScriptHooks;
use crate::seams::{
    Boundary, DomEvent, NodeKind, Page, Picture, ScriptEngine, ScriptRequest, ScrollAlign,
    SharedPage, script_stopped,
};

/// The engine page scripts run on: the owned `bmux_js` with the `bmux_js`
/// feature (even when `quickjs` is on too), `QuickJS` with `quickjs` alone.
#[cfg(feature = "bmux_js")]
type Engine = bmux_web_api::bmux_js::BmuxJsEngine;
#[cfg(all(feature = "quickjs", not(feature = "bmux_js")))]
type Engine = bmux_web_api::quickjs::QuickJsEngine;

/// The error of whatever would grow a page past its memory bound (its scripts stop then).
const MEMORY_FULL: &str = "the page exceeded its memory bound";

/// About what a frame takes besides its document.
const FRAME_BYTES: u32 = 512 * 1024;

/// Decoded images scripts load (by URL), with handles canvases draw from.
#[derive(Default)]
pub struct Images {
    by_url: BTreeMap<String, u32>,
    decoded: BTreeMap<u32, RasterImage>,
    bytes: usize,
    next: u32,
}

/// The most decoded image bytes a page keeps.
const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;

impl Images {
    fn insert(&mut self, url: &str, image: RasterImage) -> u32 {
        let size = image.rgba.len();
        while self.bytes + size > MAX_IMAGE_BYTES {
            let Some((&oldest, _)) = self.decoded.iter().next() else {
                break;
            };
            if let Some(old) = self.decoded.remove(&oldest) {
                self.bytes -= old.rgba.len();
            }
            self.by_url.retain(|_, handle| *handle != oldest);
        }
        self.next += 1;
        let handle = self.next;
        self.bytes += size;
        self.decoded.insert(handle, image);
        self.by_url.insert(url.to_string(), handle);
        handle
    }

    /// A decoded image by handle.
    pub fn get(&self, handle: u32) -> Option<&RasterImage> {
        self.decoded.get(&handle)
    }
}

fn decode_image(bytes: &[u8]) -> Option<RasterImage> {
    const MAX_SIDE: u32 = 16_384;
    const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;
    let raster = bmux_raster::decode(bytes, MAX_SIDE, MAX_SIDE, MAX_DECODED_BYTES).ok()?;
    Some(RasterImage {
        size: PixelSize::new(raster.width, raster.height),
        rgba: raster.rgba.into(),
    })
}

/// Makes the page of a frame's document with the same backend as its parent: its HTML
/// source, under `assets`, with at most the bytes of memory given for its document. If its
/// scripts run, the parser waits at the first one; otherwise the document is complete.
pub type FramePages = Rc<dyn Fn(&str, AssetLoader, bool, u64) -> SharedPage>;

impl PageHost {
    /// What a frame shows: its `srcdoc`, or its `src` fetched (and refused when its framing
    /// headers forbid `ancestors`), or an empty `about:blank`.
    fn frame_source(
        &self,
        srcdoc: Option<String>,
        src: Option<String>,
        ancestors: &[String],
        within: &[String],
    ) -> FrameSource {
        if let Some(html) = srcdoc {
            return FrameSource {
                html,
                url: "about:srcdoc".to_string(),
                ..FrameSource::blank()
            };
        }
        let Some(url) = src.map(|src| self.assets.resolve_href(&src)) else {
            return FrameSource::blank();
        };
        let address = url.split('#').next().unwrap_or_default();
        if url == "about:blank" || within.iter().any(|outer| outer == address) {
            return FrameSource::blank();
        }
        // The page learns nothing about why there is no document.
        let refused = |why: String| {
            self.log(ConsoleLevel::Error, why);
            FrameSource {
                refused: true,
                ..FrameSource::blank()
            }
        };
        match self.waits.of(|| self.assets.fetch_frame(&url)) {
            Ok((url, bytes, response)) => match framing_allowed(&url, &response, ancestors) {
                Ok(()) => FrameSource {
                    html: crate::assets::text_of(&bytes).into_owned(),
                    url,
                    inherit: false,
                    refused: false,
                    response,
                },
                Err(why) => refused(format!("refused to display {url} in a frame: {why}")),
            },
            Err(error) => refused(format!("cannot load frame {url}: {}", error.message)),
        }
    }
}

/// Whether a frame with this `sandbox` attribute runs scripts, and whether it has an origin of
/// its own.
fn sandbox_flags(sandbox: Option<&str>) -> (bool, bool) {
    let Some(tokens) = sandbox else {
        return (true, false);
    };
    let allows = |name: &str| {
        tokens
            .split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case(name))
    };
    (allows("allow-scripts"), !allows("allow-same-origin"))
}

/// The document of a frame before it is parsed.
struct FrameSource {
    html: String,
    url: String,
    /// It has its parent's origin and policies.
    inherit: bool,
    /// There is none, or it must not be shown: the parent sees an empty document of another
    /// origin.
    refused: bool,
    response: DocumentResponse,
}

impl FrameSource {
    fn blank() -> Self {
        Self {
            html: String::new(),
            url: "about:blank".to_string(),
            inherit: true,
            refused: false,
            response: DocumentResponse::default(),
        }
    }
}

/// The serialized origin of the document at `url` (`null` when opaque).
fn serialized_origin(url: &str) -> String {
    bmux_web_fetch::Url::parse(url).map_or_else(
        |_| "null".to_string(),
        |url| url.origin().ascii_serialization(),
    )
}

/// Whether the document fetched for a frame at `url` may be shown in it: its CSP
/// `frame-ancestors` (which, when present, overrides `X-Frame-Options`), else its
/// `X-Frame-Options` (`DENY`, or `SAMEORIGIN` with every ancestor same-origin), against the
/// origins of the documents it would be framed in (nearest first).
fn framing_allowed(
    url: &str,
    response: &DocumentResponse,
    ancestors: &[String],
) -> Result<(), &'static str> {
    let Ok(target) = bmux_web_fetch::Url::parse(url) else {
        return Ok(());
    };
    let header = |name: &'static str| {
        response
            .headers
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.to_ascii_lowercase())
    };
    if header("content-security-policy").any(|value| value.contains("frame-ancestors")) {
        let headers: bmux_web_fetch::headers::HeaderList = response
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes().to_vec()))
            .collect();
        let opaque = || {
            bmux_web_fetch::Url::parse("data:,")
                .map(|u| u.origin())
                .expect("a data: URL parses")
        };
        let origins: Vec<bmux_web_fetch::Origin> = ancestors
            .iter()
            .map(|origin| {
                bmux_web_fetch::Url::parse(origin).map_or_else(|_| opaque(), |url| url.origin())
            })
            .collect();
        let csp = bmux_web_fetch::csp::CspList::from_headers(&headers);
        return if csp.check_frame_ancestors(&target, &origins).blocked {
            Err("its Content-Security-Policy frame-ancestors forbids it")
        } else {
            Ok(())
        };
    }
    let Some(options) = header("x-frame-options").next() else {
        return Ok(());
    };
    let target_origin = target.origin().ascii_serialization();
    match options.split(',').next().unwrap_or("").trim() {
        "deny" => Err("its X-Frame-Options is DENY"),
        "sameorigin" if ancestors.iter().any(|origin| *origin != target_origin) => {
            Err("its X-Frame-Options is SAMEORIGIN")
        }
        _ => Ok(()),
    }
}

/// Told how long a script had to wait for the network in one of the host's calls (shared by a
/// page and its frames).
#[derive(Clone, Default)]
pub struct Waits(Rc<RefCell<Option<ExtendTurn>>>);

type ExtendTurn = Rc<dyn Fn(Duration)>;

impl Waits {
    fn of<T>(&self, call: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let result = call();
        let extend = self.0.borrow().clone();
        if let Some(extend) = extend {
            extend(started.elapsed());
        }
        result
    }
}

/// Where a script is in the source of its document. The parser tells where it ends; where it
/// starts is only worked out for a script that logs.
#[derive(Debug, Clone, Copy)]
pub enum ScriptLine {
    EndsOn(u32),
    StartsOn(u32),
}

/// The document as the web platform sees it.
pub struct PageHost {
    pub waits: Waits,
    pub page: SharedPage,
    pub assets: AssetLoader,
    pub hooks: ScriptHooks,
    pub limits: ResourceLimits,
    pub viewport: Cell<Viewport>,
    /// The document row at which the host's view starts (`None`: it shows all of the document).
    pub view_row: Cell<Option<u32>>,
    /// Where a script scrolled to: the row, and the height as it measures.
    pub scrolled_to: Cell<Option<(u32, f64)>>,
    /// Console messages, shared with the page's frames.
    pub console: Rc<RefCell<ConsoleBuffer>>,
    /// Pages for `<iframe>` documents (`None`: no frames).
    pub frame_pages: Option<FramePages>,
    /// The document's origin, serialized (`null` when opaque).
    pub origin: String,
    /// The origins of the documents this one is framed in, nearest first (empty for a
    /// top-level document).
    pub ancestors: Vec<String>,
    /// The last frame id given out in this page tree (shared with the page's frames).
    pub frame_ids: Rc<Cell<u16>>,
    /// What the page asked the host for (shared with its frames).
    pub activations: Rc<RefCell<Vec<Activation>>>,
    pub requests: RefCell<Vec<ScriptRequest>>,
    pub storage: storage::PageStorage,
    pub images: RefCell<Images>,
    #[cfg(feature = "canvas")]
    pub canvases: RefCell<BTreeMap<NodeId, crate::canvas::Canvas2d>>,
    pub canvas_sizes: RefCell<BTreeMap<NodeId, PixelSize>>,
    /// What the page and its frames hold, with this document's part.
    pub memory: MemoryShare,
    /// What `canvases` hold.
    pub canvas_bytes: Cell<u64>,
    /// The sizes of the blobs with URLs, by URL.
    pub blobs: RefCell<BTreeMap<String, u64>>,
    /// What `blobs` hold.
    pub blob_bytes: Cell<u64>,
    /// Scripts' requests that go on beside the page.
    pub network: requests::Requests,
    /// What the document of a frame held once loaded, which counts apart (as long as its
    /// page shows the frame).
    pub loaded_bytes: Cell<u64>,
    /// A geometry query laid the changed document out during a turn, so the host's last
    /// layout is stale even though the page no longer needs one.
    pub relaid: Cell<bool>,
    /// The document's entries in the session history; `None` until it goes to another of them.
    pub history: RefCell<Option<PageHistory>>,
    /// The lines of the scripts in the document's source.
    pub script_lines: RefCell<BTreeMap<NodeId, ScriptLine>>,
    /// The parser waits for a script.
    pub is_parsing: Cell<bool>,
    /// What counts the memory of a frame's document as long as its page shows it.
    pub held: Option<Weak<MemoryShare>>,
}

impl PageHost {
    /// The line of the document that the text of the inline script `node` starts on; 1 for one
    /// that is not in its source.
    fn first_line(&self, node: NodeId) -> u32 {
        let mut lines = self.script_lines.borrow_mut();
        let Some(line) = lines.get_mut(&node) else {
            return 1;
        };
        let start = match *line {
            ScriptLine::StartsOn(start) => start,
            ScriptLine::EndsOn(end) => {
                let text = self.page.borrow().text_content(node);
                let breaks = text.bytes().filter(|&byte| byte == b'\n').count();
                let breaks = u32::try_from(breaks).unwrap_or(u32::MAX);
                end.saturating_sub(breaks).max(1)
            }
        };
        *line = ScriptLine::StartsOn(start);
        start
    }

    fn crossorigin(&self, node: NodeId) -> Option<String> {
        self.page.borrow().attribute(node, "crossorigin")
    }

    /// The `srcdoc`, `src` (unless it is blank) and `sandbox` of `element` if it is an `<iframe>`.
    fn frame_attributes(&self, element: NodeId) -> Option<[Option<String>; 3]> {
        let page = self.page.borrow();
        let is_frame =
            (page.tag_name(element)).is_some_and(|tag| tag.eq_ignore_ascii_case("iframe"));
        is_frame.then(|| {
            let src = page.attribute(element, "src");
            [
                page.attribute(element, "srcdoc"),
                src.filter(|src| !src.trim().is_empty()),
                page.attribute(element, "sandbox"),
            ]
        })
    }

    /// Show `page` (a frame's document) in the `<iframe>` `element`, under a new frame id
    /// (past `FrameId::MAX` frames a frame runs but does not show).
    fn show_frame(
        &self,
        element: NodeId,
        page: &SharedPage,
        held: Rc<MemoryShare>,
    ) -> bmux_html_models::FrameId {
        let id = self.frame_ids.get().saturating_add(1);
        if id > bmux_html_models::FrameId::MAX {
            return bmux_html_models::FrameId::TOP;
        }
        self.frame_ids.set(id);
        if let Ok(mut parent) = self.page.try_borrow_mut() {
            parent.attach_frame(
                element,
                crate::frames::Subdocument {
                    id: bmux_html_models::FrameId(id),
                    page: Rc::clone(page),
                    held: Some(held),
                },
            );
        }
        bmux_html_models::FrameId(id)
    }

    fn sweep_canvases(&self) {
        let page = self.page.borrow();
        self.canvas_sizes
            .borrow_mut()
            .retain(|node, _| page.kind(*node).is_some());
        #[cfg(feature = "canvas")]
        {
            let mut bytes = 0;
            self.canvases.borrow_mut().retain(|node, canvas| {
                let kept = page.kind(*node).is_some();
                if kept {
                    bytes += canvas.memory_bytes();
                }
                kept
            });
            self.canvas_bytes.set(bytes);
        }
    }

    /// What this document holds outside the script heap, in bytes.
    fn memory_bytes(&self) -> u64 {
        let requests = self.requests.borrow().len() * size_of::<ScriptRequest>();
        let document = self.page.borrow().memory_bytes();
        document.saturating_sub(self.loaded_bytes.get())
            + self.images.borrow().bytes as u64
            + self.canvas_bytes.get()
            + self.blob_bytes.get()
            + self.network.bytes() as u64
            + requests as u64
    }

    /// Whether the page may grow by `bytes`. Past its bound its scripts are stopped, and
    /// nothing may grow it any more.
    fn may_grow(&self, bytes: usize) -> bool {
        self.memory.admits(self.memory_bytes(), bytes as u64)
    }

    /// Has the host do `activation`, whose strings hold `bytes`.
    fn ask(&self, activation: Activation, bytes: usize) {
        let bytes = bytes + size_of::<Activation>();
        if self.may_grow(bytes) {
            self.memory.page.ask(bytes as u64);
            self.activations.borrow_mut().push(activation);
        }
    }

    /// Runs `body` on the canvas of `node`, if it has one, and counts what it holds then.
    #[cfg(feature = "canvas")]
    fn on_canvas<T>(
        &self,
        node: NodeId,
        body: impl FnOnce(&mut crate::canvas::Canvas2d) -> T,
    ) -> Option<T> {
        if !self.may_grow(0) {
            return None;
        }
        let mut canvases = self.canvases.borrow_mut();
        let canvas = canvases.get_mut(&node)?;
        let before = canvas.memory_bytes();
        let result = body(canvas);
        self.canvas_bytes
            .set(self.canvas_bytes.get() + canvas.memory_bytes() - before);
        drop(canvases);
        Some(result)
    }

    /// Keeps the pixels of the image at `url` for scripts.
    fn keep_image(&self, url: &str, image: RasterImage) -> Result<LoadedImage, String> {
        if !self.may_grow(image.rgba.len()) {
            return Err(MEMORY_FULL.to_string());
        }
        let size = image.size;
        let handle = self.images.borrow_mut().insert(url, image);
        Ok(LoadedImage {
            handle,
            width: size.width,
            height: size.height,
        })
    }

    /// The pixels of an image handle, or of another canvas when `from_canvas`.
    #[cfg(feature = "canvas")]
    fn canvas_source(&self, source: f64, from_canvas: bool) -> Option<RasterImage> {
        if from_canvas {
            node_of(source).and_then(|source| {
                self.canvases
                    .borrow_mut()
                    .get_mut(&source)
                    .and_then(|canvas| canvas.image().ok())
            })
        } else {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Image handles are small positive integers.
            let handle = source.clamp(0.0, f64::from(u32::MAX)) as u32;
            self.images.borrow().get(handle).cloned()
        }
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
// Clamped to u32 first.
fn pixel_size(width: f64, height: f64) -> PixelSize {
    PixelSize::new(
        width.clamp(0.0, f64::from(u32::MAX)) as u32,
        height.clamp(0.0, f64::from(u32::MAX)) as u32,
    )
}

/// A script number as a node id.
#[cfg(feature = "canvas")]
fn node_of(id: f64) -> Option<NodeId> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Checked to be a non-negative integer below 2^53 first.
    (id.is_finite() && id >= 0.0 && id.fract() == 0.0 && id < 9_007_199_254_740_992.0)
        .then_some(NodeId(id as u64))
}

impl PageHost {
    /// Bring what scripts are told of sizes and positions up to date (`None` for a node
    /// that is not connected). The page may still need the layout that is shown.
    /// The height of a row in CSS px.
    fn row_height(&self) -> f64 {
        f64::from(self.viewport.get().cell_px.height.max(1))
    }

    fn prepare_geometry(&self, node: NodeId) -> Option<()> {
        let viewport = self.viewport.get();
        let mut page = self.page.borrow_mut();
        if !page.is_connected(node) {
            return None;
        }
        if page.prepare_geometry(viewport).ok()? {
            self.relaid.set(true);
        }
        Some(())
    }

    /// Lay the document out when it changed so geometry queries see it (`None` for a node
    /// that is not connected).
    fn lay_out_for_geometry(&self, node: NodeId) -> Option<()> {
        let viewport = self.viewport.get();
        let mut page = self.page.borrow_mut();
        if !page.is_connected(node) {
            return None;
        }
        if page.needs_layout() {
            page.layout(viewport).ok()?;
            self.relaid.set(true);
        }
        Some(())
    }
}

impl PageHost {
    /// Set markup that may hold less than its length, or far more, within the memory bound.
    fn set_markup(
        &self,
        set: impl FnOnce(&mut dyn Page) -> Result<(), HtmlError>,
    ) -> Result<(), String> {
        if !self.may_grow(0) {
            return Err(MEMORY_FULL.to_string());
        }
        let result = {
            let mut page = self.page.borrow_mut();
            let limit = page.memory_bytes().saturating_add(self.memory.page.left());
            page.set_memory_limit(limit);
            set(&mut *page)
        };
        self.may_grow(0);
        result.map_err(|error| error.message)
    }
}

impl WebHost for PageHost {
    fn document(&self) -> NodeId {
        self.page.borrow().document()
    }

    fn node_type(&self, node: NodeId) -> Option<u16> {
        self.page.borrow().kind(node).map(|kind| match kind {
            NodeKind::Element => bmux_web_api::ELEMENT_NODE,
            NodeKind::Text => bmux_web_api::TEXT_NODE,
            NodeKind::CData => bmux_web_api::CDATA_SECTION_NODE,
            NodeKind::Comment => bmux_web_api::COMMENT_NODE,
            NodeKind::Document => bmux_web_api::DOCUMENT_NODE,
            NodeKind::Fragment => bmux_web_api::DOCUMENT_FRAGMENT_NODE,
            NodeKind::Doctype => bmux_web_api::DOCUMENT_TYPE_NODE,
            NodeKind::ProcessingInstruction => bmux_web_api::PROCESSING_INSTRUCTION_NODE,
            NodeKind::Other => 0,
        })
    }

    fn tag_name(&self, node: NodeId) -> Option<String> {
        self.page.borrow().tag_name(node)
    }

    fn namespace(&self, node: NodeId) -> Option<String> {
        self.page.borrow().namespace(node)
    }

    fn parent(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().parent(node)
    }

    fn children(&self, node: NodeId) -> Vec<NodeId> {
        self.page.borrow().children(node)
    }

    fn hyphenated(&self, root: NodeId) -> Vec<NodeId> {
        self.page.borrow().hyphenated(root)
    }

    fn first_child(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().first_child(node)
    }

    fn last_child(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().last_child(node)
    }

    fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().next_sibling(node)
    }

    fn previous_sibling(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().previous_sibling(node)
    }

    fn node_iterator_at(&self, iterator: u64) -> Option<(NodeId, bool)> {
        self.page.borrow().node_iterator_at(iterator)
    }

    fn node_iterator(&self, root: NodeId) -> u64 {
        self.page.borrow_mut().node_iterator(root)
    }

    fn move_node_iterator(&self, iterator: u64, node: NodeId, before: bool) {
        self.page
            .borrow_mut()
            .move_node_iterator(iterator, node, before);
    }

    fn drop_node_iterator(&self, iterator: u64) {
        self.page.borrow_mut().drop_node_iterator(iterator);
    }

    fn create_range(&self, node: NodeId) -> u64 {
        self.page.borrow_mut().create_range(node)
    }

    fn range(&self, range: u64) -> Option<(Boundary, Boundary)> {
        self.page.borrow().range(range)
    }

    fn set_range(&self, range: u64, start: Boundary, end: Boundary) {
        self.page.borrow_mut().set_range(range, start, end);
    }

    fn drop_range(&self, range: u64) {
        self.page.borrow_mut().drop_range(range);
    }

    fn replace_data(&self, node: NodeId, offset: usize, count: usize, data: &str) {
        if self.may_grow(data.len()) {
            self.page
                .borrow_mut()
                .replace_data(node, offset, count, data);
        }
    }

    fn split_text(&self, node: NodeId, offset: usize) -> Option<NodeId> {
        self.may_grow(0);
        self.page.borrow_mut().split_text(node, offset)
    }

    fn normalize(&self, node: NodeId) {
        self.page.borrow_mut().normalize(node);
    }

    fn template_contents(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().template_contents(node)
    }

    fn template_host(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().template_host(node)
    }

    fn take_inserted_frames(&self) -> Vec<NodeId> {
        self.page.borrow_mut().take_inserted_frames()
    }

    fn is_connected(&self, node: NodeId) -> bool {
        self.page.borrow().is_connected(node)
    }

    fn is_in_document(&self, node: NodeId) -> bool {
        self.page.borrow().is_in_document(node)
    }

    fn node_document(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().node_document(node)
    }

    fn create_document(&self, html: bool) -> NodeId {
        self.may_grow(0);
        self.page.borrow_mut().create_document(html)
    }

    fn parse_document(&self, html: &str, shadow_roots: bool) -> Option<NodeId> {
        if !self.may_grow(0) {
            return None;
        }
        let document = {
            let mut page = self.page.borrow_mut();
            let limit = page.memory_bytes().saturating_add(self.memory.page.left());
            page.set_memory_limit(limit);
            page.parse_document(html, shadow_roots)
        };
        // (Markup may hold less than its length, or far more.)
        self.may_grow(0);
        Some(document)
    }

    fn adopt(&self, node: NodeId, document: NodeId) {
        self.page.borrow_mut().adopt(node, document);
    }

    fn create_node(&self, document: NodeId, init: NodeInit<'_>) -> Option<NodeId> {
        let bytes = match init {
            NodeInit::Doctype {
                name,
                public_id,
                system_id,
            } => name.len() + public_id.len() + system_id.len(),
            NodeInit::ProcessingInstruction { target, data } => target.len() + data.len(),
            NodeInit::CData(data) => data.len(),
        };
        if !self.may_grow(bytes) {
            return None;
        }
        self.page.borrow_mut().create_node(document, init)
    }

    fn names(&self, node: NodeId) -> Vec<String> {
        self.page.borrow().names(node)
    }

    fn attributes(&self, node: NodeId) -> Vec<QualifiedAttribute> {
        self.page.borrow().attributes(node)
    }

    fn set_attribute_ns(
        &self,
        node: NodeId,
        namespace: &str,
        name: &str,
        value: &str,
    ) -> Result<(), String> {
        if !self.may_grow(namespace.len() + name.len() + value.len()) {
            return Err(MEMORY_FULL.to_string());
        }
        self.page
            .borrow_mut()
            .set_attribute_ns(node, namespace, name, value)
            .map_err(|error| error.message)
    }

    fn create_element(&self, tag: &str) -> NodeId {
        // (Past the bound the scripts are being stopped; an ordinary name costs nothing.)
        let tag = if self.may_grow(0) || tag.len() < 32 {
            tag
        } else {
            "span"
        };
        self.page.borrow_mut().create_element(tag)
    }

    fn create_element_ns(&self, namespace: &str, tag: &str) -> NodeId {
        if !self.may_grow(0) {
            return self.create_element(tag);
        }
        self.page.borrow_mut().create_element_ns(namespace, tag)
    }

    fn create_text(&self, text: &str) -> NodeId {
        let text = if self.may_grow(text.len()) { text } else { "" };
        self.page.borrow_mut().create_text(text)
    }

    fn create_comment(&self, text: &str) -> NodeId {
        let text = if self.may_grow(text.len()) { text } else { "" };
        self.page.borrow_mut().create_comment(text)
    }

    fn insert_before(
        &self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), String> {
        // (Changes are held until the next style flush.)
        self.may_grow(0);
        self.page
            .borrow_mut()
            .insert_before(parent, child, before)
            .map_err(|error| error.message)
    }

    fn remove(&self, node: NodeId) {
        let _ = self.page.borrow_mut().remove(node);
    }

    fn release(&self, node: NodeId) {
        self.page.borrow_mut().release(node);
        self.sweep_canvases();
    }

    fn attribute(&self, node: NodeId, name: &str) -> Option<String> {
        self.page.borrow().attribute(node, name)
    }

    fn set_attribute(&self, node: NodeId, name: &str, value: &str) -> Result<(), String> {
        if !self.may_grow(name.len() + value.len()) {
            return Err(MEMORY_FULL.to_string());
        }
        self.page
            .borrow_mut()
            .set_attribute(node, name, value)
            .map_err(|error| error.message)
    }

    fn remove_attribute(&self, node: NodeId, name: &str) {
        let _ = self.page.borrow_mut().remove_attribute(node, name);
    }

    fn attribute_names(&self, node: NodeId) -> Vec<String> {
        self.page.borrow().attribute_names(node)
    }

    fn text_content(&self, node: NodeId) -> String {
        self.page.borrow().text_content(node)
    }

    fn set_text_content(&self, node: NodeId, text: &str) {
        if self.may_grow(text.len()) {
            let _ = self.page.borrow_mut().set_text_content(node, text);
        }
    }

    fn set_inner_html(&self, node: NodeId, html: &str) -> Result<(), String> {
        self.set_markup(|page| page.set_inner_html(node, html))
    }

    fn set_html_unsafe(&self, node: NodeId, html: &str) -> Result<(), String> {
        self.set_markup(|page| page.set_html_unsafe(node, html))
    }

    fn element_by_id(&self, id: &str) -> Option<NodeId> {
        self.page.borrow().element_by_id(id)
    }

    fn named_elements(&self, name: &str) -> Vec<NodeId> {
        self.page.borrow().named_elements(name)
    }

    fn query_selector_all(&self, root: NodeId, selector: &str) -> Result<Vec<NodeId>, String> {
        self.page
            .borrow()
            .query_selector_all_in(root, selector)
            .map_err(|error| error.message)
    }

    fn query_selector(&self, root: NodeId, selector: &str) -> Result<Option<NodeId>, String> {
        self.page
            .borrow()
            .query_selector_in(root, selector)
            .map_err(|error| error.message)
    }

    fn matches(&self, node: NodeId, selector: &str) -> Result<bool, String> {
        self.page
            .borrow()
            .matches(node, selector)
            .map_err(|error| error.message)
    }

    fn hosts_events(&self) -> bool {
        self.page.borrow().hosts_events()
    }

    fn listen(
        &self,
        target: EventTargetId,
        event_type: &str,
        callback: u64,
        options: ListenOptions,
    ) -> bool {
        if !self.may_grow(event_type.len()) {
            return false;
        }
        self.page
            .borrow_mut()
            .listen(target, event_type, callback, options)
    }

    fn unlisten(&self, target: EventTargetId, event_type: &str, callback: u64, capture: bool) {
        self.page
            .borrow_mut()
            .unlisten(target, event_type, callback, capture);
    }

    fn dispatch_begin(
        &self,
        target: EventTargetId,
        init: &DispatchInit,
    ) -> Option<(u64, Vec<EventTargetId>)> {
        self.page.borrow_mut().dispatch_begin(target, init)
    }

    fn dispatch_next(&self, handle: u64, flags: DispatchFlags) -> Option<DispatchStep> {
        self.page.borrow_mut().dispatch_next(handle, flags)
    }

    fn dispatch_finish(&self, handle: u64, flags: DispatchFlags) -> bool {
        self.page.borrow_mut().dispatch_finish(handle, flags)
    }

    fn attach_shadow(&self, host: NodeId, mode: &str, manual: bool) -> Result<NodeId, String> {
        if !self.may_grow(0) {
            return Err("NotSupportedError".to_string());
        }
        self.page
            .borrow_mut()
            .attach_shadow(host, mode != "closed", manual)
            .map_err(|error| error.message)
    }

    fn assign_slot(&self, slot: NodeId, nodes: &[NodeId]) {
        self.page.borrow_mut().assign_slot(slot, nodes);
    }

    fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        self.page.borrow().shadow_root(host)
    }

    fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        self.page.borrow().assigned_nodes(slot, flatten)
    }

    fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().assigned_slot(node)
    }

    fn take_slot_changes(&self) -> Vec<NodeId> {
        self.page.borrow_mut().take_slot_changes()
    }

    fn set_adopted_style_sheets(&self, root: NodeId, sheets: Vec<String>) {
        if self.may_grow(sheets.iter().map(String::len).sum()) {
            self.page
                .borrow_mut()
                .set_adopted_style_sheets(root, sheets);
        }
    }

    fn node_rect(&self, node: NodeId) -> Option<[f64; 4]> {
        self.prepare_geometry(node)?;
        let viewport = self.viewport.get();
        let page = self.page.borrow();
        // Backends laying out in CSS px report unsnapped geometry.
        if let Some(rect) = page.node_rect_px(node) {
            return Some(rect);
        }
        if page.needs_layout() {
            // It has no box now; the cells are from before the change.
            return None;
        }
        let rect = page.node_rect(node)?;
        let (cw, ch) = (
            f64::from(viewport.cell_px.width),
            f64::from(viewport.cell_px.height),
        );
        Some([
            f64::from(rect.col) * cw,
            f64::from(rect.row) * ch,
            f64::from(rect.width) * cw,
            f64::from(rect.height) * ch,
        ])
    }

    fn seen_rect(&self, node: NodeId, root: Option<NodeId>) -> Option<Vec<f64>> {
        let [x, y, width, height] = self.node_rect(node)?;
        let (mut left, mut top, mut right, mut bottom) = (x, y, x + width, y + height);
        let page = self.page.borrow();
        let mut is_in_root = root.is_none();
        for ancestor in page.scroll_ancestors(node).unwrap_or_default() {
            if root == Some(ancestor) {
                is_in_root = true;
                break;
            }
            if let Some([x, y, width, height]) = page.node_rect_px(ancestor) {
                (left, top) = (left.max(x), top.max(y));
                (right, bottom) = (right.min(x + width), bottom.min(y + height));
            }
        }
        drop(page);
        let mut seen = vec![x, y, width, height, left, top, right, bottom];
        if let Some(root) = root {
            // (A root that does not scroll is around what it holds in the document.)
            let mut around = if is_in_root { root } else { node };
            while around != root {
                around = self.parent(around)?;
            }
            seen.extend(self.node_rect(root)?);
        }
        Some(seen)
    }

    fn scroll_view(&self, top: f64) -> Option<[f64; 2]> {
        let viewport = self.viewport.get();
        // (What is shown has to be there, to be scrolled.)
        if self.page.borrow().needs_layout() {
            self.page.borrow_mut().layout(viewport).ok()?;
            self.relaid.set(true);
        }
        let page = self.page.borrow();
        let (shown, measured) = page.document_heights()?;
        let (rows, height) = (f64::from(viewport.rows), self.row_height());
        let last = (shown / height).ceil() - rows;
        let end = rows.mul_add(-height, measured).max(0.0);
        let top = top.clamp(0.0, end).round();
        let row = if top + 1.0 > end {
            last
        } else {
            (page.map_y(top, false) / height).round().min(last)
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // (Rows are far below u32::MAX.)
        let row = row.max(0.0) as u32;
        self.view_row.set(Some(row));
        self.scrolled_to.set(Some((row, top)));
        (self.requests.borrow_mut()).push(ScriptRequest::ScrollView(row));
        Some([f64::from(row) * height, top])
    }

    fn view_span(&self) -> [f64; 2] {
        let viewport = self.viewport.get();
        let _ = self.page.borrow_mut().prepare_geometry(viewport);
        let page = self.page.borrow();
        let (at, height) = (self.view_row.get().unwrap_or(0), self.row_height());
        let row = f64::from(at);
        let (rows, end_row) = (f64::from(viewport.rows), row + f64::from(viewport.rows));
        let mut top = page.map_y(row * height, true).round();
        let mut bottom = page.map_y(end_row * height, true);
        if let Some((shown, measured)) = page.document_heights()
            && end_row * height >= shown
        {
            // The end is the end.
            bottom = measured;
            top = top.max(rows.mul_add(-height, measured)).round();
        }
        // (Where a script scrolled to, a row starts somewhere near.)
        if let Some((to, asked)) = self.scrolled_to.get()
            && to == at
            && (asked - top).abs() <= height
        {
            top = asked;
        }
        if at == 0 {
            top = 0.0;
        }
        [top, bottom.max(rows.mul_add(height, top))]
    }

    fn shown_y(&self, y: f64) -> f64 {
        let _ = (self.page.borrow_mut()).prepare_geometry(self.viewport.get());
        self.page.borrow().map_y(y, false)
    }

    fn hit_test(&self, col: u32, row: u32) -> Option<NodeId> {
        // What is there now, also right after a change.
        let mut page = self.page.borrow_mut();
        if page.needs_layout() {
            page.layout(self.viewport.get()).ok()?;
            self.relaid.set(true);
        }
        page.hit_test(CellPoint::new(col, row))
    }

    fn scroll_metrics(&self, node: NodeId) -> Option<[f64; 4]> {
        self.prepare_geometry(node)?;
        self.page.borrow().scroll_metrics_px(node)
    }

    fn client_metrics(&self, node: NodeId) -> Option<[f64; 4]> {
        self.prepare_geometry(node)?;
        self.page.borrow().client_metrics_px(node)
    }

    fn set_scroll(&self, node: NodeId, left: f64, top: f64) {
        if self.lay_out_for_geometry(node).is_none() {
            return;
        }
        let mut page = self.page.borrow_mut();
        let current = page.scroll_port(node).map(|port| port.offset);
        if let Some((x, y)) = current {
            let left = if left.is_nan() { x } else { left };
            let top = if top.is_nan() { y } else { top };
            page.set_scroll_offset(node, left, top);
        }
    }

    fn scroll_into_view(&self, node: NodeId, block: &str, inline: &str) {
        if self.lay_out_for_geometry(node).is_none() {
            return;
        }
        let align = |value: &str, default| ScrollAlign::parse(value).unwrap_or(default);
        self.page.borrow_mut().scroll_into_view(
            node,
            align(block, ScrollAlign::Start),
            align(inline, ScrollAlign::Nearest),
        );
        self.requests.borrow_mut().push(ScriptRequest::Reveal(node));
    }

    fn computed_property(&self, node: NodeId, property: &str) -> Option<String> {
        self.page.borrow_mut().computed_property(node, property)
    }

    fn viewport(&self) -> Viewport {
        self.viewport.get()
    }

    fn matches_media(&self, query: &str) -> Option<bool> {
        self.page.borrow().matches_media(query, self.viewport.get())
    }

    fn supports_css(&self, property: Option<&str>, value: &str) -> bool {
        self.page.borrow().supports_css(property, value)
    }

    fn log(&self, level: ConsoleLevel, text: String) {
        self.log_at(level, text, None);
    }

    fn script_place(&self, name: &str, line: u32) -> (String, u32) {
        let Some((url, node)) = name.rsplit_once("#inline-") else {
            return (name.to_string(), line);
        };
        let start = (node.parse().ok()).map_or(1, |node| self.first_line(NodeId(node)));
        (
            url.to_string(),
            start.saturating_add(line.saturating_sub(1)),
        )
    }

    fn log_at(&self, level: ConsoleLevel, text: String, place: Option<(String, u32)>) {
        let source = place.map(|(name, line)| {
            let (url, line) = self.script_place(&name, line);
            ScriptPlace { url, line }
        });
        let message = bounded(ConsoleMessage {
            level,
            text,
            source,
        });
        if let Some(sink) = &self.hooks.console {
            sink.message(self.assets.base(), &message);
        }
        self.console.borrow_mut().push(message);
    }

    fn open_window(&self, href: &str, target: &str, noopener: bool, handle: u64) -> bool {
        let activation = Activation::OpenWindow {
            href: if href.is_empty() {
                String::new()
            } else {
                self.assets.resolve_href(href)
            },
            target: target.to_string(),
            noopener,
            handle,
        };
        self.ask(activation, href.len() + target.len());
        true
    }

    fn post_to_window(&self, handle: u64, data: &str, target_origin: &str) {
        let activation = Activation::PostMessage {
            handle,
            data: data.to_string(),
            target_origin: target_origin.to_string(),
        };
        self.ask(activation, data.len() + target_origin.len());
    }

    fn close_window(&self, handle: u64) {
        self.ask(Activation::CloseWindow { handle }, 0);
    }

    fn open_frame(&self, element: NodeId, within: &[String]) -> Option<FrameDocument> {
        let pages = self.frame_pages.as_ref()?;
        let [srcdoc, src, sandbox] = self.frame_attributes(element)?;
        let (scripts, opaque) = sandbox_flags(sandbox.as_deref());
        // `srcdoc` wins over `src`; a frame with neither (or `about:blank`) is an empty
        // document. Both inherit the parent's origin and policies.
        let mut ancestors = vec![self.origin.clone()];
        ancestors.extend(self.ancestors.iter().cloned());
        let FrameSource {
            html: source,
            url,
            inherit,
            refused,
            response,
        } = self.frame_source(srcdoc, src, &ancestors, within);
        let opaque = opaque || refused;
        let base = if inherit { self.assets.base() } else { &url };
        let assets = match self.assets.frame(base, inherit, &response) {
            Ok(assets) => assets,
            Err(error) => {
                self.log(
                    ConsoleLevel::Error,
                    format!("cannot load frame {url}: {}", error.message),
                );
                return None;
            }
        };
        if !self.may_grow(FRAME_BYTES as usize) {
            return None;
        }
        let page = pages(
            &source,
            assets.clone(),
            scripts && assets.runs_scripts(),
            self.memory.page.left(),
        );
        // The document as it loads counts while the page shows it, with scripts or without;
        // what it grows by, while its scripts are there.
        let loaded = page.borrow().memory_bytes();
        let held = Rc::new(MemoryShare::new(Rc::clone(&self.memory.page)));
        held.count(u64::from(FRAME_BYTES) + loaded);
        let frame = self.show_frame(element, &page, Rc::clone(&held));
        let network = requests::Requests::new(
            self.limits.max_asset_bytes,
            assets.wake_host(),
            Rc::clone(self.network.crowded()),
        );
        let host = Rc::new(Self {
            waits: self.waits.clone(),
            page,
            assets,
            hooks: self.hooks.clone(),
            limits: self.limits,
            viewport: Cell::new(self.viewport.get()),
            view_row: Cell::default(),
            scrolled_to: Cell::default(),
            console: Rc::clone(&self.console),
            frame_pages: Some(Rc::clone(pages)),
            origin: if opaque {
                "null".to_string()
            } else if inherit {
                self.origin.clone()
            } else {
                serialized_origin(&url)
            },
            ancestors,
            frame_ids: Rc::clone(&self.frame_ids),
            activations: Rc::clone(&self.activations),
            requests: RefCell::new(Vec::new()),
            storage: storage::PageStorage::default(),
            images: RefCell::new(Images::default()),
            memory: MemoryShare::new(Rc::clone(&self.memory.page)),
            canvas_bytes: Cell::new(0),
            blobs: RefCell::new(BTreeMap::new()),
            blob_bytes: Cell::new(0),
            network,
            loaded_bytes: Cell::new(loaded),
            #[cfg(feature = "canvas")]
            canvases: RefCell::new(BTreeMap::new()),
            canvas_sizes: RefCell::new(BTreeMap::new()),
            relaid: Cell::new(false),
            history: RefCell::new(None),
            script_lines: RefCell::new(BTreeMap::new()),
            is_parsing: Cell::new(false),
            held: Some(Rc::downgrade(&held)),
        });
        Some(FrameDocument {
            host,
            url,
            inherits_origin: inherit && !opaque,
            opaque_origin: opaque,
            frame,
            scripts,
        })
    }

    fn close_frame(&self, element: NodeId) {
        self.page.borrow_mut().detach_frame(element);
    }

    fn base_url(&self) -> String {
        self.assets.base().to_string()
    }

    fn resolve(&self, href: &str) -> String {
        self.assets.resolve_href(href)
    }

    fn navigate(&self, href: &str, replace: bool) {
        let href = self.assets.resolve_href(href);
        let bytes = href.len();
        self.ask(Activation::Navigate { href, replace }, bytes);
    }

    fn traverse(&self, delta: i32) {
        self.ask(Activation::Traverse { delta }, 0);
    }

    fn url_changed(&self, href: &str, change: UrlChange) {
        let mut history = self.history.borrow_mut();
        let history =
            history.get_or_insert_with(|| PageHistory::new(self.assets.base().to_string()));
        match change {
            UrlChange::Push => history.push(href),
            UrlChange::Replace => history.replace(href),
            UrlChange::Traverse(index) => history.go_to(index),
        }
    }

    fn focus(&self, node: Option<NodeId>) {
        self.requests.borrow_mut().push(ScriptRequest::Focus(node));
    }

    fn popover_kind(&self, node: NodeId) -> Option<TopLayerKind> {
        self.page.borrow().popover_kind(node)
    }

    fn top_layer_kind(&self, node: NodeId) -> Option<TopLayerKind> {
        let shown = self.page.borrow().top_layer();
        (shown.iter()).find_map(|&(shown, kind)| (shown == node).then_some(kind))
    }

    fn enter_top_layer(
        &self,
        node: NodeId,
        kind: TopLayerKind,
        from: Option<NodeId>,
        focused: Option<NodeId>,
    ) {
        (self.page.borrow_mut()).enter_top_layer(node, kind, from, focused);
    }

    fn leave_top_layer(&self, node: NodeId) -> Option<Option<NodeId>> {
        self.page.borrow_mut().leave_top_layer(node)
    }

    fn popovers_to_close(&self, opening: Option<NodeId>, from: Option<NodeId>) -> Vec<NodeId> {
        self.page.borrow().popovers_to_close(opening, from)
    }

    fn popovers_over(&self, node: NodeId) -> Vec<NodeId> {
        self.page.borrow().popovers_over(node)
    }

    fn top_layer_focus(&self, node: NodeId) -> Option<NodeId> {
        self.page.borrow().top_layer_focus(node)
    }

    fn dialog_value(&self, dialog: NodeId) -> String {
        self.page.borrow().dialog_value(dialog)
    }

    fn set_dialog_value(&self, dialog: NodeId, value: &str) {
        self.page.borrow_mut().set_dialog_value(dialog, value);
    }

    fn activate(&self, node: NodeId, toggled: bool) {
        self.requests
            .borrow_mut()
            .push(ScriptRequest::Activate { node, toggled });
    }

    fn submit(&self, form: NodeId, submitter: Option<NodeId>) {
        match crate::controls::submission(&*self.page.borrow(), &self.assets, form, submitter) {
            Some(activation) => {
                // (About what the form's controls hold.)
                let bytes = format!("{activation:?}").len();
                self.ask(activation, bytes);
            }
            None => self.log(
                ConsoleLevel::Error,
                "refused to submit a form: its action violates the page's Content Security \
                 Policy (form-action)"
                    .to_string(),
            ),
        }
    }

    fn bridges(&self) -> Vec<(String, Vec<String>)> {
        self.hooks
            .bridges
            .iter()
            .map(|bridge| (bridge.global.clone(), bridge.methods.clone()))
            .collect()
    }

    fn bridge_call(&self, global: &str, method: &str, payload: &str) -> Option<String> {
        let bridge = self.hooks.bridges.iter().find(|b| b.global == global)?;
        let activation = Activation::HostMessage {
            bridge: global.to_string(),
            method: method.to_string(),
            payload: payload.to_string(),
        };
        self.ask(activation, global.len() + method.len() + payload.len());
        bridge
            .handler
            .as_ref()
            .and_then(|handler| handler.call(global, method, payload))
    }

    fn watch_memory(&self, stop: Rc<dyn Fn()>) {
        self.memory.page.on_stop(stop);
    }

    fn memory_over(&self) -> bool {
        !self.may_grow(0)
    }

    fn wants_collection(&self) -> bool {
        self.memory.count(self.memory_bytes());
        self.memory.page.wants_collection()
    }

    fn collected(&self) {
        self.sweep_canvases();
        self.memory.count(self.memory_bytes());
        self.memory.page.collected();
    }

    fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
        self.waits
            .of(|| {
                self.assets
                    .fetch_for(url, bmux_web_fetch::Destination::Script)
            })
            .map_err(|error| error.message)
    }

    fn load_script_ahead(&self, node: Option<NodeId>, url: &str, is_module: bool) -> bool {
        let crossorigin = node.and_then(|node| self.crossorigin(node));
        let wish = node.and_then(|node| self.page.borrow().attribute(node, "fetchpriority"));
        // (A scan of the source found those that the parser waits for: the others were
        // inserted by scripts, and nothing waits for them.)
        let is_async = node.is_some() && !is_module;
        let how = crate::assets::How {
            is_module,
            priority: crate::assets::script_priority(wish.as_deref(), is_async),
        };
        self.assets
            .load_script_ahead(url, crossorigin.as_deref(), how)
    }

    fn imports_ahead(&self, node: Option<NodeId>, url: &str) -> Option<std::sync::Arc<[String]>> {
        let crossorigin = node.and_then(|node| self.crossorigin(node));
        self.assets.module_imports(url, crossorigin.as_deref())
    }

    fn holds_scripts(&self) -> bool {
        self.assets.outstanding(bmux_web_fetch::Destination::Style) > 0
    }

    fn wait_for_styles(&self) {
        while self.holds_scripts() {
            let seen = self.assets.arrivals();
            // (One can have come in between.)
            if self.holds_scripts() {
                let limit = Duration::from_secs(1);
                let _ = self.waits.of(|| self.assets.wait_for_arrival(seen, limit));
            }
        }
    }

    fn arrivals(&self) -> u64 {
        self.assets.arrivals()
    }

    fn watch_waits(&self, extend: Rc<dyn Fn(Duration)>) {
        *self.waits.0.borrow_mut() = Some(extend);
    }

    fn allows_inline_script(&self, node: NodeId, source: &str) -> bool {
        let nonce = self
            .page
            .borrow()
            .attribute(node, "nonce")
            .unwrap_or_default();
        self.assets.allows_inline_in(
            Some(node.0),
            bmux_web_fetch::csp::InlineType::Script,
            &nonce,
            source,
        )
    }

    fn allows_inline_handler(&self, node: NodeId, source: &str) -> bool {
        self.assets.allows_inline_in(
            Some(node.0),
            bmux_web_fetch::csp::InlineType::ScriptAttribute,
            "",
            source,
        )
    }

    fn allows_eval(&self, report: bool) -> bool {
        if report {
            self.assets.allows_eval()
        } else {
            !self.assets.csp_list().check_eval().blocked
        }
    }

    fn allows_eval_at(&self, location: Option<(&str, u32, u32)>) -> bool {
        self.assets
            .allows_eval_at(location.map(|(file, line, column)| crate::ScriptLocation {
                file: file.to_string(),
                line,
                column,
            }))
    }

    fn eval_violates(&self) -> bool {
        !self.assets.csp_list().check_eval().violations.is_empty()
    }

    fn has_csp(&self) -> bool {
        self.assets.has_csp()
    }

    fn trusted_types_required(&self) -> bool {
        self.assets.trusted_types_required()
    }

    fn create_trusted_types_policy(&self, name: &str) -> bool {
        self.assets.create_trusted_types_policy(name)
    }

    fn trusted_types_sink(&self, sink: &str, sample: &str) -> bool {
        self.assets.trusted_types_sink_blocked(sink, sample)
    }

    fn cssom_style(&self, node: NodeId, text: &str) {
        self.assets.allow_cssom_style(node.0, text);
    }

    fn next_parser_script(&self) -> Option<NodeId> {
        if self.held.is_some() {
            let mut page = self.page.borrow_mut();
            let limit = page.memory_bytes().saturating_add(self.memory.page.left());
            page.set_memory_limit(limit);
        }
        let next = self.page.borrow_mut().next_parser_script();
        let is_parsing = next.is_some() || self.page.borrow().awaits_source();
        let was_parsing = self.is_parsing.replace(is_parsing);
        if let Some(script) = next
            && let Some(line) = self.page.borrow_mut().parser_line()
        {
            let end = ScriptLine::EndsOn(line);
            self.script_lines.borrow_mut().insert(script, end);
        }
        if next.is_some() || was_parsing {
            // What the parser put in up to here applies from now on.
            crate::apply_document_metadata(
                &*self.page.borrow(),
                &self.assets,
                crate::MetadataUntil::End,
            );
            if let Some(held) = self.held.as_ref().and_then(Weak::upgrade) {
                let loaded = self.page.borrow().memory_bytes();
                self.loaded_bytes.set(loaded);
                held.count(u64::from(FRAME_BYTES) + loaded);
                self.memory.count(self.memory_bytes());
            }
        }
        next
    }

    fn awaits_source(&self) -> bool {
        self.page.borrow().awaits_source()
    }

    fn parser_write(&self, markup: &str) {
        if self.may_grow(markup.len()) {
            self.page.borrow_mut().parser_write(markup);
        }
    }

    fn script_starting(&self, node: NodeId) {
        if self.is_parsing.get() {
            // `next_parser_script` applied it.
            return;
        }
        crate::apply_document_metadata(
            &*self.page.borrow(),
            &self.assets,
            crate::MetadataUntil::Node(node),
        );
    }

    fn fetch_script_element(&self, node: NodeId, url: &str) -> Result<Vec<u8>, String> {
        let crossorigin = self.crossorigin(node);
        self.waits
            .of(|| {
                self.assets.fetch_element(
                    url,
                    bmux_web_fetch::Destination::Script,
                    crossorigin.as_deref(),
                )
            })
            .map_err(|error| error.message)
    }

    fn live_time(&self) -> Option<Duration> {
        let time = self.assets.time();
        time.is_live().then(|| time.now())
    }

    fn requests(&self) -> Option<&dyn PageRequests> {
        Some(self)
    }

    fn fetch_request(
        &self,
        request: &bmux_web_api::FetchRequest,
    ) -> Result<bmux_web_api::FetchResponse, String> {
        let response = self
            .waits
            .of(|| self.assets.fetch_script(&script_request(request)))?;
        Ok(bmux_web_api::FetchResponse {
            response_type: response.response_type.to_string(),
            url: response.url,
            redirected: response.redirected,
            status: response.status,
            status_text: response.status_text,
            headers: response.headers,
            body: response.body,
        })
    }

    fn register_blob(&self, url: &str, bytes: Vec<u8>, content_type: &str) {
        let size = bytes.len() + url.len();
        if !self.may_grow(size) {
            return;
        }
        let size = size as u64;
        let old = self.blobs.borrow_mut().insert(url.to_string(), size);
        self.blob_bytes
            .set(self.blob_bytes.get() + size - old.unwrap_or(0));
        self.assets.register_blob(url, bytes, content_type);
    }

    fn revoke_blob(&self, url: &str) {
        if let Some(size) = self.blobs.borrow_mut().remove(url) {
            self.blob_bytes.set(self.blob_bytes.get() - size);
        }
        self.assets.revoke_blob(url);
    }

    fn tree_version(&self, structure: bool) -> Option<u64> {
        self.page.borrow().tree_version(structure)
    }

    fn has_storage(&self) -> bool {
        // (The host's own documents may have none of the usual origins.)
        self.origin != "null" || self.ancestors.is_empty()
    }

    fn storage_get(&self, kind: StorageKind, key: &str) -> Option<String> {
        self.storage_area(kind).get(key)
    }

    fn storage_set(&self, kind: StorageKind, key: &str, value: &str) -> bool {
        let max_bytes = self.limits.storage_bytes;
        (self.storage_area(kind)).set(key, value, max_bytes, self.storage_user(kind))
    }

    fn storage_remove(&self, kind: StorageKind, key: &str) {
        self.storage_area(kind).remove(key, self.storage_user(kind));
    }

    fn storage_clear(&self, kind: StorageKind) {
        self.storage_area(kind).clear(self.storage_user(kind));
    }

    fn storage_keys(&self, kind: StorageKind) -> Vec<String> {
        self.storage_area(kind).keys()
    }

    fn storage_len(&self, kind: StorageKind) -> usize {
        self.storage_area(kind).len()
    }

    fn watch_storage(&self) {
        if self.has_storage() {
            for kind in [StorageKind::Local, StorageKind::Session] {
                (self.storage_area(kind)).watch(self.storage_user(kind).watcher);
            }
        }
    }

    fn has_storage_events(&self) -> bool {
        self.storage.has_events()
    }

    fn take_storage_events(&self) -> Vec<StorageEvent> {
        self.storage.take_events()
    }

    fn measure_text(&self, font: &str, text: &str) -> TextMetrics {
        let metrics = crate::text_metrics::measure(font, text);
        TextMetrics {
            width: f64::from(metrics.width),
            ascent: f64::from(metrics.ascent),
            descent: f64::from(metrics.descent),
        }
    }

    fn load_image_ahead(&self, url: &str) -> bool {
        self.images.borrow().by_url.contains_key(url)
            || self.page.borrow().has_picture(url)
            || self
                .assets
                .load_ahead(url, bmux_web_fetch::Destination::Image, None)
    }

    fn load_image(&self, url: &str) -> Result<LoadedImage, String> {
        const BROKEN: &str = "the image cannot be decoded";
        if let Some(&handle) = self.images.borrow().by_url.get(url)
            && let Some(image) = self.images.borrow().get(handle)
        {
            return Ok(LoadedImage {
                handle,
                width: image.size.width,
                height: image.size.height,
            });
        }
        let shared = (self.waits).of(|| self.page.borrow_mut().picture(url));
        let image = match shared {
            Some(Picture::Pixels(image)) => return self.keep_image(url, image),
            Some(Picture::Drawing(size)) => {
                return Ok(LoadedImage {
                    handle: 0,
                    width: size.width,
                    height: size.height,
                });
            }
            Some(Picture::Failed) => return Err(BROKEN.to_string()),
            None => {
                let bytes = (self.waits)
                    .of(|| (self.assets).fetch_for(url, bmux_web_fetch::Destination::Image))
                    .map_err(|error| error.message)?;
                decode_image(&bytes)
            }
        };
        image.map_or_else(
            || Err(BROKEN.to_string()),
            |image| self.keep_image(url, image),
        )
    }

    fn has_image(&self, url: &str) -> bool {
        self.images.borrow().by_url.contains_key(url) || self.page.borrow().has_picture(url)
    }

    fn image_source(&self, node: NodeId) -> Option<(String, f64)> {
        self.page.borrow().image_source(node)
    }

    #[cfg(feature = "canvas")]
    fn canvas_resize(&self, node: NodeId, width: f64, height: f64, reset: bool) {
        use crate::canvas::Canvas2d;

        let size = pixel_size(width, height);
        let max_pixels = self.limits.island_max_px.saturating_mul(4);
        let old = self
            .canvases
            .borrow()
            .get(&node)
            .map(|canvas| (canvas.size(), canvas.memory_bytes()));
        if reset || old.is_none_or(|(old, _)| old != size) {
            let bytes = if size.area() > max_pixels {
                0
            } else {
                size.area() * 4
            };
            let old = old.map_or(0, |(_, bytes)| bytes);
            if bytes > old && !self.may_grow(usize::try_from(bytes - old).unwrap_or(usize::MAX)) {
                return;
            }
            let canvas = Canvas2d::new(size, max_pixels);
            if canvas.size() != size {
                self.log(
                    ConsoleLevel::Warn,
                    format!(
                        "a {}x{} canvas exceeds the page's pixel bound; it stays empty",
                        size.width, size.height
                    ),
                );
            }
            self.canvas_bytes
                .set(self.canvas_bytes.get() + canvas.memory_bytes() - old);
            self.canvases.borrow_mut().insert(node, canvas);
        }
        self.canvas_sizes.borrow_mut().insert(node, size);
    }

    /// Without a canvas rasterizer, canvases record their size but draw nothing.
    #[cfg(not(feature = "canvas"))]
    fn canvas_resize(&self, node: NodeId, width: f64, height: f64, _reset: bool) {
        self.canvas_sizes
            .borrow_mut()
            .insert(node, pixel_size(width, height));
    }

    fn canvas_call(
        &self,
        node: NodeId,
        method: &str,
        args: &[f64],
        text: Option<&str>,
    ) -> Option<Vec<f64>> {
        #[cfg(feature = "canvas")]
        {
            self.on_canvas(node, |canvas| canvas.call(method, args, text))?
        }
        #[cfg(not(feature = "canvas"))]
        {
            let _ = (node, method, args, text);
            None
        }
    }

    fn canvas_set(&self, node: NodeId, property: &str, value: &str, gradient: f64) {
        #[cfg(feature = "canvas")]
        if let Some(canvas) = self.canvases.borrow_mut().get_mut(&node) {
            use crate::canvas::StyleValue;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // A gradient index returned by `canvasGradient`.
            let value = if gradient >= 0.0 {
                StyleValue::Paint(gradient as usize)
            } else {
                StyleValue::Text(value)
            };
            canvas.set(property, value);
        }
        #[cfg(not(feature = "canvas"))]
        let _ = (node, property, value, gradient);
    }

    fn canvas_gradient(
        &self,
        node: NodeId,
        kind: &str,
        args: &[f64],
        stops: &[(f64, String)],
    ) -> f64 {
        #[cfg(feature = "canvas")]
        {
            let stops: Vec<(f64, &str)> = stops
                .iter()
                .map(|(offset, color)| (*offset, color.as_str()))
                .collect();
            self.canvases
                .borrow_mut()
                .get_mut(&node)
                .map_or(-1.0, |canvas| {
                    #[allow(clippy::cast_precision_loss)]
                    // Gradient indexes are bounded (see `create_gradient`).
                    let index = canvas.create_gradient(kind, args, &stops) as f64;
                    index
                })
        }
        #[cfg(not(feature = "canvas"))]
        {
            let _ = (node, kind, args, stops);
            -1.0
        }
    }

    fn canvas_pattern(
        &self,
        node: NodeId,
        source: f64,
        from_canvas: bool,
        repetition: &str,
        transform: [f64; 6],
    ) -> f64 {
        #[cfg(feature = "canvas")]
        {
            let image = self.canvas_source(source, from_canvas);
            #[allow(clippy::cast_precision_loss)]
            // Paint indexes are bounded (see `create_pattern`).
            let index = image.and_then(|image| {
                self.on_canvas(node, |canvas| {
                    canvas.create_pattern(&image, repetition, transform)
                })?
                .map(|index| index as f64)
            });
            index.unwrap_or(-1.0)
        }
        #[cfg(not(feature = "canvas"))]
        {
            let _ = (node, source, from_canvas, repetition, transform);
            -1.0
        }
    }

    fn canvas_data_url(&self, node: NodeId, mime: &str, quality: Option<f64>) -> String {
        // PNG is the one encoding offered; other types fall back to it, as the HTML
        // Standard allows.
        let _ = (mime, quality);
        #[cfg(feature = "canvas")]
        {
            self.canvases
                .borrow()
                .get(&node)
                .map_or_else(|| "data:,".to_owned(), crate::canvas::Canvas2d::data_url)
        }
        #[cfg(not(feature = "canvas"))]
        {
            let _ = node;
            "data:,".to_owned()
        }
    }

    fn canvas_draw_image(&self, node: NodeId, source: f64, from_canvas: bool, rect: [f64; 8]) {
        #[cfg(feature = "canvas")]
        {
            let image = self.canvas_source(source, from_canvas);
            if let Some(image) = image {
                self.on_canvas(node, |canvas| canvas.draw_image(&image, rect));
            }
        }
        #[cfg(not(feature = "canvas"))]
        let _ = (node, source, from_canvas, rect);
    }

    fn canvas_read(&self, node: NodeId, x: f64, y: f64, width: f64, height: f64) -> Vec<u8> {
        #[cfg(feature = "canvas")]
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Clamped to the canvas bound first.
            let (x, y, w, h) = (
                x.clamp(-1e9, 1e9) as i64,
                y.clamp(-1e9, 1e9) as i64,
                width.clamp(0.0, 65_535.0) as u32,
                height.clamp(0.0, 65_535.0) as u32,
            );
            let max_pixels = self.limits.island_max_px.saturating_mul(4);
            if u64::from(w) * u64::from(h) > max_pixels {
                return Vec::new();
            }
            self.canvases
                .borrow_mut()
                .get_mut(&node)
                .map_or_default(|canvas| canvas.read(x, y, w, h))
        }
        #[cfg(not(feature = "canvas"))]
        {
            let _ = (node, x, y, width, height);
            Vec::new()
        }
    }

    fn canvas_write(&self, node: NodeId, data: &[u8], width: f64, height: f64, x: f64, y: f64) {
        #[cfg(feature = "canvas")]
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Clamped first.
            let (w, h, x, y) = (
                width.clamp(0.0, 65_535.0) as u32,
                height.clamp(0.0, 65_535.0) as u32,
                x.clamp(-1e9, 1e9) as i64,
                y.clamp(-1e9, 1e9) as i64,
            );
            if let Some(canvas) = self.canvases.borrow_mut().get_mut(&node) {
                canvas.write(data, w, h, x, y);
            }
        }
        #[cfg(not(feature = "canvas"))]
        let _ = (node, data, width, height, x, y);
    }
}

/// A `QuickJS` web platform bound to one page.
pub struct QuickJs {
    platform: WebPlatform<Engine>,
    host: Rc<PageHost>,
    laid_out: Option<Viewport>,
    painted_revision: u64,
}

impl std::fmt::Debug for QuickJs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuickJs")
            .field("stopped", &self.platform.stopped())
            .finish_non_exhaustive()
    }
}

fn script_request(request: &bmux_web_api::FetchRequest) -> bmux_web_fetch::page::ScriptRequest {
    crate::assets::script_request(
        &request.method,
        &request.url,
        request.headers.clone(),
        request.body.clone(),
        &request.mode,
        &request.credentials,
        &request.integrity,
    )
}

impl PageRequests for PageHost {
    fn open(&self, request: &bmux_web_api::FetchRequest) -> Option<u32> {
        let opening = self.assets.open_script(&script_request(request))?;
        let fields = request
            .headers
            .iter()
            .map(|(name, value)| name.len() + value.len());
        let body = request.body.as_ref().map_or(0, Vec::len);
        let sent = request.url.len() + fields.sum::<usize>() + body;
        let id = self.network.open(opening, sent);
        if !self.may_grow(0) {
            self.network.close_all();
        }
        Some(id)
    }

    fn send(&self, request: &bmux_web_api::FetchRequest) -> bool {
        self.assets.send_script(&script_request(request))
    }

    fn open_events(&self, request: &bmux_web_api::EventsRequest) -> Result<u32, String> {
        self.network.admit_events()?;
        let opening = self.assets.open_events(request)?;
        let sent = request.url.len() + request.last_event_id.len();
        let id = (self.network).open_events(opening, sent, &request.last_event_id);
        if !self.may_grow(0) {
            self.network.close_all();
        }
        Ok(id)
    }

    fn open_socket(&self, request: &bmux_web_api::SocketRequest) -> Result<u32, String> {
        self.network.admit_socket()?;
        let opening = self.assets.open_socket(request.clone())?;
        let id = self.network.open_socket(opening);
        if !self.may_grow(0) {
            self.network.close_all();
        }
        Ok(id)
    }

    fn send_message(&self, id: u32, message: bmux_web_api::SocketMessage) {
        self.network.send_message(id, message);
        if !self.may_grow(0) {
            self.network.close_all();
        }
    }

    fn close_socket(&self, id: u32, reason: Option<(u16, String)>) {
        self.network.close_socket(id, reason);
    }

    fn unsent(&self, id: u32) -> usize {
        self.network.unsent(id)
    }

    fn read(&self, id: u32, how: BodyRead) {
        self.network.read(id, how);
    }

    fn close(&self, id: u32) {
        self.network.close(id);
    }

    fn close_all(&self) {
        self.network.close_all();
    }

    fn poll(&self) -> bool {
        let before = self.network.bytes();
        let has_answer = self.network.poll();
        if self.network.bytes() > before && !self.may_grow(0) {
            // The page's next turn stops it.
            self.network.close_all();
            return true;
        }
        has_answer
    }

    fn take(&self) -> Option<(u32, FetchAnswer)> {
        self.network.take()
    }

    fn is_due(&self) -> bool {
        self.network.is_due()
    }

    fn is_loading(&self) -> bool {
        self.network.is_loading()
    }

    fn is_receiving(&self) -> bool {
        self.network.is_receiving()
    }

    fn is_connected(&self) -> bool {
        self.network.is_connected()
    }
}

fn stopped(error: &Stopped) -> HtmlError {
    script_stopped(&error.0)
}

impl QuickJs {
    /// Start a runtime for `page`, install the web platform, and load
    /// persisted `localStorage`.
    ///
    /// # Errors
    ///
    /// * The runtime cannot be created or the prelude fails to install.
    pub fn new(
        page: SharedPage,
        assets: AssetLoader,
        mut hooks: ScriptHooks,
        frame_pages: Option<FramePages>,
    ) -> Result<Self, HtmlError> {
        // (The page shares it with its frames.)
        (hooks.storage).get_or_insert_with(|| std::sync::Arc::new(crate::WebStorage::in_memory()));
        (hooks.session_storage)
            .get_or_insert_with(|| std::sync::Arc::new(crate::WebStorage::in_memory()));
        let limits = assets.policy().limits;
        let origin = serialized_origin(assets.base());
        let network =
            requests::Requests::new(limits.max_asset_bytes, assets.wake_host(), Rc::default());
        let host = Rc::new(PageHost {
            waits: Waits::default(),
            page,
            assets,
            hooks,
            limits,
            viewport: Cell::new(Viewport::new(80, 24)),
            view_row: Cell::default(),
            scrolled_to: Cell::default(),
            console: Rc::default(),
            frame_pages,
            origin,
            ancestors: Vec::new(),
            frame_ids: Rc::new(Cell::new(0)),
            activations: Rc::new(RefCell::new(Vec::new())),
            requests: RefCell::new(Vec::new()),
            storage: storage::PageStorage::default(),
            images: RefCell::new(Images::default()),
            memory: MemoryShare::new(PageMemory::new(limits.page_memory_bytes)),
            canvas_bytes: Cell::new(0),
            blobs: RefCell::new(BTreeMap::new()),
            blob_bytes: Cell::new(0),
            network,
            loaded_bytes: Cell::new(0),
            #[cfg(feature = "canvas")]
            canvases: RefCell::new(BTreeMap::new()),
            canvas_sizes: RefCell::new(BTreeMap::new()),
            relaid: Cell::new(false),
            history: RefCell::new(None),
            script_lines: RefCell::new(BTreeMap::new()),
            is_parsing: Cell::new(false),
            held: None,
        });
        let platform =
            WebPlatform::new(Rc::clone(&host) as Rc<dyn WebHost>, limits).map_err(|message| {
                HtmlError::new(ErrorKind::Load, format!("cannot start scripts: {message}"))
            })?;
        Ok(Self {
            platform,
            host,
            laid_out: None,
            painted_revision: 0,
        })
    }

    #[cfg(feature = "canvas")]
    fn canvas_revision(&self) -> u64 {
        self.host
            .canvases
            .borrow()
            .values()
            .map(crate::canvas::Canvas2d::revision)
            .sum::<u64>()
            + self.host.canvases.borrow().len() as u64
    }

    #[cfg(not(feature = "canvas"))]
    #[allow(clippy::unused_self)]
    const fn canvas_revision(&self) -> u64 {
        0
    }

    /// What changed in a turn: layout when the DOM changed, paint when a
    /// canvas was drawn on.
    fn dirty_since(&self, canvas_revision: u64) -> Dirty {
        let layout = self.host.page.borrow().needs_layout() | self.host.relaid.replace(false);
        let painted = self.pending_paint() || self.canvas_revision() != canvas_revision;
        match (layout, painted) {
            (true, _) => Dirty::LAYOUT,
            (false, true) => Dirty::PAINT,
            (false, false) => Dirty::CLEAN,
        }
    }

    #[cfg(feature = "canvas")]
    fn pending_paint(&self) -> bool {
        self.host
            .canvases
            .borrow()
            .values()
            .any(crate::canvas::Canvas2d::has_pending)
    }

    #[cfg(not(feature = "canvas"))]
    #[allow(clippy::unused_self)]
    const fn pending_paint(&self) -> bool {
        false
    }
}

impl QuickJs {
    /// What follows a pass over the document's scripts, however far it came.
    fn after_scripts(
        &mut self,
        progress: Result<ScriptProgress, Stopped>,
    ) -> Result<ScriptProgress, HtmlError> {
        crate::apply_document_metadata(
            &*self.host.page.borrow(),
            &self.host.assets,
            crate::MetadataUntil::End,
        );
        let progress = progress.map_err(|error| stopped(&error))?;
        // The document is shown as far as it is while its parser waits.
        let is_parsing = self.host.is_parsing.get();
        self.host.page.borrow_mut().hold_parser(is_parsing);
        if progress == ScriptProgress::Done {
            self.evaluate_quietly("__bmux.refreshEvalGuard()")?;
        }
        Ok(progress)
    }

    fn evaluate_quietly(&mut self, source: &str) -> Result<String, HtmlError> {
        Ok(self
            .platform
            .evaluate(source)
            .map_err(|error| stopped(&error))?
            .unwrap_or_default())
    }
}

impl ScriptEngine for QuickJs {
    fn run_document_scripts(&mut self) -> Result<Dirty, HtmlError> {
        let result = self.platform.run_document_scripts();
        self.after_scripts(result.map(|()| ScriptProgress::Done))?;
        Ok(Dirty::LAYOUT)
    }

    fn continue_document_scripts(
        &mut self,
        until: Option<Instant>,
    ) -> Result<ScriptProgress, HtmlError> {
        self.host.page.borrow_mut().hold_parser(false);
        let result = self.platform.continue_document_scripts(until);
        self.after_scripts(result)
    }

    fn evaluate(&mut self, source: &str) -> Result<String, HtmlError> {
        self.platform
            .evaluate(source)
            .map_err(|error| stopped(&error))?
            .map_err(|message| HtmlError::new(ErrorKind::Load, message))
    }

    fn tick(&mut self, now: Duration) -> Result<Dirty, HtmlError> {
        let before = self.canvas_revision();
        // Responses that scripts forgot may be in the way of others.
        if self.host.network.crowded().replace(false) {
            self.collect_garbage();
        }
        self.platform.tick(now).map_err(|error| stopped(&error))?;
        Ok(self.dirty_since(before))
    }

    fn dispatch_event(&mut self, event: &DomEvent) -> Result<bool, HtmlError> {
        self.platform
            .dispatch_event(event)
            .map_err(|error| stopped(&error))
    }

    fn set_script_profile(&mut self, on: bool) {
        self.platform.set_script_profile(on);
    }

    fn take_script_profile(&mut self) -> Vec<(String, u64)> {
        self.platform.take_script_profile()
    }

    fn set_hidden(&mut self, hidden: bool) -> Result<(), HtmlError> {
        self.platform
            .set_visibility(hidden)
            .map_err(|error| stopped(&error))
    }

    fn view_moved(&mut self, row: Option<u32>) -> Result<(), HtmlError> {
        let before = self.host.view_row.replace(row).unwrap_or(0);
        let top = row.map(|row| f64::from(row) * self.host.row_height());
        let moved = before != row.unwrap_or(before);
        (self.platform.view_moved(top, moved)).map_err(|error| stopped(&error))
    }

    fn leave(&mut self, keep: bool) -> Result<bool, HtmlError> {
        (self.platform.leave(keep)).map_err(|error| stopped(&error))
    }

    fn saved_states(&mut self) -> Result<Vec<crate::SavedState>, HtmlError> {
        let states = (self.platform.saved_states()).map_err(|error| stopped(&error))?;
        Ok(states
            .into_iter()
            .map(|(state, restores_scroll)| crate::SavedState {
                state,
                restores_scroll,
            })
            .collect())
    }

    fn set_history(&mut self, place: &crate::HistoryPlace) -> Result<(), HtmlError> {
        let saved = (place.saved.state.as_deref(), place.saved.restores_scroll);
        (self.platform.set_history(place.before, place.after, saved))
            .map_err(|error| stopped(&error))
    }

    fn come_back(&mut self) -> Result<(), HtmlError> {
        (self.platform.come_back()).map_err(|error| stopped(&error))
    }

    fn traverse(&mut self, delta: i32) -> Result<(), HtmlError> {
        (self.platform.traverse(delta)).map_err(|error| stopped(&error))
    }

    fn navigate_frame(
        &mut self,
        frame: crate::models::FrameId,
        href: &str,
    ) -> Result<(), HtmlError> {
        self.platform
            .navigate_frame(frame, href)
            .map_err(|error| stopped(&error))
    }

    fn link_window(&mut self, href: &str) -> Result<u64, HtmlError> {
        self.platform
            .link_window(href)
            .map_err(|error| stopped(&error))
    }

    fn window_event(&mut self, event: &crate::models::WindowEvent) -> Result<(), HtmlError> {
        let result = match event {
            crate::models::WindowEvent::Opened => self.platform.opened(),
            crate::models::WindowEvent::Message {
                handle,
                data,
                origin,
                target_origin,
            } => self
                .platform
                .window_message(*handle, data, origin, target_origin),
            crate::models::WindowEvent::Closed { handle } => self.platform.window_closed(*handle),
        };
        result.map_err(|error| stopped(&error))
    }

    fn laid_out(&mut self, viewport: Viewport) -> Result<Dirty, HtmlError> {
        if let Some(reason) = self.platform.stopped() {
            return Err(script_stopped(reason));
        }
        let resized = self.laid_out.is_some_and(|last| last != viewport);
        self.laid_out = Some(viewport);
        self.host.viewport.set(viewport);
        let before = self.canvas_revision();
        self.platform
            .laid_out(resized)
            .map_err(|error| stopped(&error))?;
        Ok(self.dirty_since(before))
    }

    fn canvas_size(&self, node: NodeId) -> Option<PixelSize> {
        self.host.canvas_sizes.borrow().get(&node).copied()
    }

    fn canvas_pixels(&mut self, node: NodeId) -> Option<RasterImage> {
        #[cfg(feature = "canvas")]
        {
            self.host
                .canvases
                .borrow_mut()
                .get_mut(&node)
                .and_then(|canvas| canvas.image().ok())
        }
        #[cfg(not(feature = "canvas"))]
        {
            let _ = node;
            None
        }
    }

    fn take_activations(&mut self) -> Vec<Activation> {
        self.host.memory.page.answered();
        std::mem::take(&mut *self.host.activations.borrow_mut())
    }

    fn take_requests(&mut self) -> Vec<ScriptRequest> {
        std::mem::take(&mut *self.host.requests.borrow_mut())
    }

    fn take_console(&mut self) -> Vec<ConsoleMessage> {
        self.host.console.borrow_mut().take()
    }

    fn peak_page_memory(&self) -> u64 {
        self.host.memory.count(self.host.memory_bytes());
        self.host.memory.page.peak()
    }

    fn take_relaid(&mut self) -> bool {
        self.host.relaid.replace(false)
    }

    fn take_painted(&mut self) -> bool {
        let revision = self.canvas_revision();
        let painted = self.pending_paint() || revision != self.painted_revision;
        self.painted_revision = revision;
        painted
    }

    fn next_wake(&self) -> Option<Duration> {
        self.platform.next_wake()
    }

    fn is_loading(&self) -> bool {
        self.platform.is_loading()
    }

    fn is_receiving(&self) -> bool {
        self.platform.is_receiving()
    }

    fn history_since(&self, changes: u64) -> Option<PageHistory> {
        let history = self.host.history.borrow();
        history
            .as_ref()
            .filter(|history| history.changes > changes)
            .cloned()
    }

    fn location(&self) -> Option<String> {
        let history = self.host.history.borrow();
        history
            .as_ref()
            .and_then(|history| history.urls.get(history.index).cloned())
    }

    fn collect_garbage(&mut self) {
        self.platform.collect_garbage();
        self.host.sweep_canvases();
    }

    fn offer_code(&mut self) -> bool {
        self.platform.offer_code()
    }
}
