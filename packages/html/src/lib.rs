//! HTML and CSS laid out on a terminal cell grid.
//!
//! `bmux_html` is a facade over replaceable engine seams ([`Dom`] with
//! [`StyleEngine`], [`LayoutEngine`], [`Rasterizer`], [`ScriptEngine`]). It
//! exchanges only its own types and those of [`models`], so no backend type
//! appears in any public signature and each seam can be replaced on its own.
//!
//! # Backends
//!
//! Each backend is a module behind a Cargo feature with optional dependencies:
//!
//! * `native` (the default: `HtmlEngine::default()` is `HtmlEngine::native()`):
//!   the owned engine. `bmux_html_parser` into `bmux_dom`, the
//!   `bmux_css` cascade, `bmux_text` and `bmux_layout` in CSS px snapped to
//!   cells, painted by `bmux_paint` into the same snapshot. Scripts see
//!   unsnapped pixel geometry.
//! * `simulator`: a deterministic in-memory backend with fixed-metric block
//!   layout and recorded DOM operations. Consumers test against it.
//!
//! Optional parts, each owned as well:
//!
//! * `quickjs`: runs page scripts through `bmux_web_api` against the seam
//!   traits only, so the same bindings drive any backend. Scripts run when the
//!   page policy allows them. `QuickJS` is the interim JavaScript engine.
//! * `bmux_js`: runs page scripts on the owned `bmux_js` engine instead of
//!   `QuickJS` (the same web platform). Implies `quickjs`.
//! * `svg-raster`: draws inline SVG and SVG images with `bmux_svg` for raster
//!   islands. Implies `native`, the backend that rasterizes them.
//! * `canvas`: draws scripted `<canvas>` elements (Canvas 2D) with
//!   `bmux_canvas`. Implies `quickjs`.
//!
//! Raster images (PNG, JPEG, GIF, BMP, WebP) decode through `bmux_raster`, and
//! every subresource and script `fetch()` goes through `bmux_web_fetch`.
//!
//! # Use
//!
//! ```
//! # #[cfg(feature = "simulator")]
//! # {
//! use bmux_html::{HtmlEngine, models::{PagePolicy, Viewport}};
//!
//! let document = HtmlEngine::simulator()
//!     .load("<h1>Hello</h1><p>World</p>", None, PagePolicy::default())
//!     .unwrap();
//! let snapshot = document.layout(Viewport::new(40, 10));
//! assert!(snapshot.runs.iter().any(|run| run.text.contains("Hello")));
//! # }
//! ```
//!
//! Documents run on their own worker thread; [`Document`] is `Send + Sync`.
//! Panics in a backend are caught and reported as error snapshots; a failing
//! script engine stops running scripts while the document keeps rendering.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub use bmux_html_models as models;

mod ahead;
mod assets;
#[cfg(feature = "native")]
mod beside;
#[cfg(feature = "native")]
mod cell_sheet;
mod console;
mod controls;
mod document;
mod early;
pub mod frames;
#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
mod handed;
mod page_history;
#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
mod page_memory;
mod page_time;
mod raster;
mod script;
mod seams;
pub mod snapshot;
mod storage;
mod streaming;
mod svg_markup;

#[cfg(all(feature = "canvas", any(feature = "bmux_js", feature = "quickjs")))]
mod canvas;
#[cfg(any(
    feature = "native",
    feature = "svg-raster",
    feature = "bmux_js",
    feature = "quickjs"
))]
mod fonts;
#[cfg(feature = "native")]
mod native;
#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
mod quickjs;
#[cfg(feature = "simulator")]
pub mod simulator;
#[cfg(feature = "svg-raster")]
mod svg_raster;
#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
mod text_metrics;

use std::sync::Arc;

pub use ahead::{Spawn, Task};
pub use assets::{
    AssetLoader, AssetRequest, AssetResolver, DEFAULT_BASE, DocumentResponse, NetworkHooks,
    NoAssets, ScriptLocation, ScriptResponse,
};
/// Finds the system's fonts, which documents otherwise do when the first of them is laid out.
/// It reads many small files, so a host calls it on a thread of its own when it starts.
#[cfg(any(
    feature = "native",
    feature = "svg-raster",
    feature = "bmux_js",
    feature = "quickjs"
))]
pub fn find_fonts() {
    fonts::page_fonts().prepare();
}

/// The Fetch Standard implementation documents fetch through (`bmux_web_fetch`), for hosts
/// that supply a transport or fetch host ([`NetworkHooks`]).
pub use bmux_web_fetch as fetch;
pub use document::{Document, Hosted, bound_pixels};
pub use early::{EarlyLoads, OpenDocument};
/// The whole-document snapshot request model (`Document::snapshot`).
pub use models::{SnapshotOffsets, SnapshotRequest, SnapshotText};
pub use page_history::{HistoryPlace, PageHistory, SavedState};
pub use raster::{PixelRasterizer, scale_pixels};
pub use script::{BridgeConfig, ConsoleSink, HostBridge, ScriptHooks};
pub use seams::{
    Dom, DomEvent, EventDetail, HTML_NAMESPACE, IslandContent, LayoutEngine, MATHML_NAMESPACE,
    NodeKind, Page, PrintSetup, PrintedPage, Rasterizer, SVG_NAMESPACE, ScriptEngine,
    ScriptRequest, ScrollAlign, ScrollPort, SharedPage, StyleEngine, script_stopped,
};
pub use snapshot::{DocumentMatch, DocumentTarget, FindMatch, FocusStep, HitTarget, ScrollTarget};
pub use storage::{
    StorageArea, StorageChange, StorageHook, StorageUser, StorageWatcher, WebStorage, origin_area,
};
pub use streaming::StreamingDocument;

use models::{HtmlError, PagePolicy};

#[derive(Debug, Clone)]
enum Backend {
    #[cfg(feature = "simulator")]
    Simulator(simulator::SimulatorOptions),
    #[cfg(feature = "native")]
    Native,
}

/// Loads documents with one backend.
#[derive(Clone)]
pub struct HtmlEngine {
    backend: Backend,
    resolver: Arc<dyn AssetResolver>,
    network: NetworkHooks,
    hooks: ScriptHooks,
}

impl std::fmt::Debug for HtmlEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HtmlEngine")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl HtmlEngine {
    /// The deterministic simulator backend.
    #[cfg(feature = "simulator")]
    #[must_use]
    pub fn simulator() -> Self {
        Self::simulator_with(simulator::SimulatorOptions::default())
    }

    /// The simulator backend with options (for example, a shared operation log).
    #[cfg(feature = "simulator")]
    #[must_use]
    pub fn simulator_with(options: simulator::SimulatorOptions) -> Self {
        Self {
            backend: Backend::Simulator(options),
            resolver: Arc::new(NoAssets),
            network: NetworkHooks::default(),
            hooks: ScriptHooks::default(),
        }
    }

    /// The native backend: the owned parser, DOM, cascade, text and layout engines.
    #[cfg(feature = "native")]
    #[must_use]
    pub fn native() -> Self {
        Self {
            backend: Backend::Native,
            resolver: Arc::new(NoAssets),
            network: NetworkHooks::default(),
            hooks: ScriptHooks::default(),
        }
    }

    /// Answer asset requests (relative images, stylesheets, fonts, and
    /// policy-permitted network URLs) with `resolver`.
    #[must_use]
    pub fn with_resolver(mut self, resolver: Arc<dyn AssetResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Connect documents to the network through `hooks` (a host transport, fetch host or
    /// fetch configuration); without them the resolver answers permitted network requests.
    #[must_use]
    pub fn with_network(mut self, hooks: NetworkHooks) -> Self {
        self.network = hooks;
        self
    }

    /// Install a host bridge object in every page (for example
    /// `window.host.send(value)`).
    #[must_use]
    pub fn with_bridge(mut self, bridge: BridgeConfig) -> Self {
        self.hooks
            .bridges
            .retain(|existing| existing.global != bridge.global);
        self.hooks.bridges.push(bridge);
        self
    }

    /// Forward console output and engine diagnostics to `sink`.
    #[must_use]
    pub fn with_console(mut self, sink: Arc<dyn ConsoleSink>) -> Self {
        self.hooks.console = Some(sink);
        self
    }

    /// Persist `localStorage` through `hook`. The documents of this engine share what is there.
    #[must_use]
    pub fn with_storage(self, hook: Arc<dyn StorageHook>) -> Self {
        self.with_web_storage(Arc::new(WebStorage::kept_by(hook)))
    }

    /// Have documents keep their `localStorage` in `storage`, which engines can share.
    #[must_use]
    pub fn with_web_storage(mut self, storage: Arc<WebStorage>) -> Self {
        self.hooks.storage = Some(storage);
        self
    }

    /// Have documents keep their `sessionStorage` in `storage`: those of a tab share one.
    #[must_use]
    pub fn with_session_storage(mut self, storage: Arc<WebStorage>) -> Self {
        self.hooks.session_storage = Some(storage);
        self
    }

    /// Whether this build can run page scripts.
    #[must_use]
    pub const fn scripts_supported() -> bool {
        cfg!(any(feature = "bmux_js", feature = "quickjs"))
    }

    /// The engine page scripts run on in this build: `"bmux_js"` (with the `bmux_js`
    /// feature, even when `quickjs` is on too), `"quickjs"`, or `None` without scripts.
    #[must_use]
    pub const fn script_engine() -> Option<&'static str> {
        if cfg!(feature = "bmux_js") {
            Some("bmux_js")
        } else if cfg!(feature = "quickjs") {
            Some("quickjs")
        } else {
            None
        }
    }

    /// Bounds the process's cache of compiled page scripts to `bytes`: code, sources, and the
    /// decoded code kept for documents opened later.
    ///
    /// Every document of the process shares the cache; the least recently used entries over
    /// the bound are evicted now. The default is 192 MiB; `0` turns the cache off. Only
    /// `bmux_js` has a settable cache: on `QuickJS`, or without scripts, this does nothing.
    #[cfg(feature = "bmux_js")]
    pub fn set_script_code_cache_limit(bytes: usize) {
        bmux_web_api::bmux_js::set_code_cache_limit(bytes);
    }

    /// Bounds the process's cache of compiled page scripts: this build has no `bmux_js`, so
    /// it does nothing (see the `bmux_js` build's documentation).
    #[cfg(not(feature = "bmux_js"))]
    pub const fn set_script_code_cache_limit(bytes: usize) {
        let _ = bytes;
    }

    /// Parse `source` as an HTML document whose relative references resolve
    /// against `base` (or [`DEFAULT_BASE`]).
    ///
    /// When the policy allows scripts and the `quickjs` feature is enabled,
    /// the document's scripts run (in order, then `DOMContentLoaded` and
    /// `load`) when the document is first laid out, in that viewport (or on
    /// its first other use); a script that throws is reported to the console
    /// and loading continues.
    ///
    /// # Errors
    ///
    /// * `base` is not a URL relative references can resolve against.
    /// * The backend fails or panics while loading.
    pub fn load(
        &self,
        source: &str,
        base: Option<&str>,
        policy: PagePolicy,
    ) -> Result<Document, HtmlError> {
        self.load_response(source, base, policy, &DocumentResponse::default())
    }

    /// [`Self::load`] for a document whose HTTP response carried `response`: its
    /// `Content-Security-Policy` (and report-only) and `Referrer-Policy` headers govern the
    /// document's fetches, together with any `<meta http-equiv="Content-Security-Policy">`.
    ///
    /// # Errors
    ///
    /// * As [`Self::load`].
    pub fn load_response(
        &self,
        source: &str,
        base: Option<&str>,
        policy: PagePolicy,
        response: &DocumentResponse,
    ) -> Result<Document, HtmlError> {
        let assets = self.asset_loader(base, policy, response)?;
        self.load_with(early::Input::Whole(source.to_string()), assets, false)
    }

    /// The document whose response has begun, for a host that gets its source in pieces: what
    /// the pieces ask for loads while the rest comes ([`EarlyLoads::source_came`]),
    /// [`EarlyLoads::open`] makes the document as soon as there is something to show, and
    /// [`EarlyLoads::load`] once all of it is there. Only documents that
    /// load beside their page ([`NetworkHooks::spawn`]) load anything early.
    ///
    /// # Errors
    ///
    /// * `base` is not a URL relative references can resolve against.
    // (Without a backend there is no engine to call it on.)
    #[cfg_attr(
        not(any(feature = "simulator", feature = "native")),
        allow(unreachable_code, unused_variables)
    )]
    pub fn begin_response(
        &self,
        base: Option<&str>,
        policy: PagePolicy,
        response: &DocumentResponse,
    ) -> Result<EarlyLoads, HtmlError> {
        let assets = self.asset_loader(base, policy, response)?;
        Ok(EarlyLoads::new(self.clone(), assets, response))
    }

    fn asset_loader(
        &self,
        base: Option<&str>,
        policy: PagePolicy,
        response: &DocumentResponse,
    ) -> Result<AssetLoader, HtmlError> {
        AssetLoader::with_network(
            base,
            policy,
            Arc::clone(&self.resolver),
            &self.network,
            response,
        )
    }

    /// Whether the native engine loads the documents.
    #[cfg(feature = "native")]
    const fn is_native(&self) -> bool {
        matches!(self.backend, Backend::Native)
    }

    /// Whether the scripts of a document with `assets` run.
    #[cfg(feature = "native")]
    fn is_scripting(assets: &AssetLoader) -> bool {
        cfg!(any(feature = "bmux_js", feature = "quickjs")) && assets.runs_scripts()
    }

    /// The document of `source`, whose loads were started already if it `is_scanned`.
    #[cfg_attr(not(feature = "native"), allow(unused_variables))]
    fn load_with(
        &self,
        input: early::Input,
        assets: AssetLoader,
        is_scanned: bool,
    ) -> Result<Document, HtmlError> {
        let hooks = self.hooks.clone();
        match &self.backend {
            #[cfg(feature = "simulator")]
            Backend::Simulator(options) => {
                let options = options.clone();
                let early::Input::Whole(source) = input else {
                    unreachable!("only the native engine opens documents early")
                };
                Document::host("simulator", move || {
                    let page =
                        simulator::SimulatorPage::load_pausing(&source, assets.clone(), &options);
                    let page: SharedPage = std::rc::Rc::new(std::cell::RefCell::new(page));
                    let mut hosted = document::Hosted::new(
                        page,
                        Some(Box::new(simulator::SimulatorRasterizer)),
                        assets,
                    );
                    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
                    let frames: Option<quickjs::FramePages> = Some(std::rc::Rc::new(
                        move |source: &str, assets: AssetLoader, scripting: bool, _: u64| {
                            let load = if scripting {
                                simulator::SimulatorPage::load_pausing
                            } else {
                                simulator::SimulatorPage::load
                            };
                            let page = load(source, assets.clone(), &options);
                            apply_frame_metadata(&page, &assets, scripting);
                            let page: SharedPage = std::rc::Rc::new(std::cell::RefCell::new(page));
                            page
                        },
                    ));
                    #[cfg(not(any(feature = "bmux_js", feature = "quickjs")))]
                    let frames = None;
                    start_scripts(&mut hosted, hooks, frames);
                    finish_parsing(&mut hosted);
                    Ok(hosted)
                })
            }
            #[cfg(feature = "native")]
            Backend::Native => Document::host("native", move || {
                let scripting = Self::is_scripting(&assets);
                let page = match input {
                    early::Input::Whole(source) => {
                        if assets.loads_ahead() && !is_scanned {
                            native::preload::scan(&source, &assets, scripting);
                        }
                        native::NativePage::load(&source, assets.clone(), scripting)
                    }
                    early::Input::Coming(source) => {
                        native::NativePage::load_coming(source, assets.clone(), scripting)
                    }
                };
                let page: SharedPage = std::rc::Rc::new(std::cell::RefCell::new(page));
                let mut hosted =
                    document::Hosted::new(page, Some(raster::default_rasterizer()), assets);
                #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
                let frames: Option<quickjs::FramePages> = Some(std::rc::Rc::new(
                    |source: &str, assets: AssetLoader, scripting: bool, memory: u64| {
                        if assets.loads_ahead() {
                            native::preload::scan(source, &assets, scripting);
                        }
                        let page = native::NativePage::load_within(
                            source,
                            assets.clone(),
                            scripting,
                            memory,
                        );
                        apply_frame_metadata(&page, &assets, scripting);
                        let page: SharedPage = std::rc::Rc::new(std::cell::RefCell::new(page));
                        page
                    },
                ));
                #[cfg(not(any(feature = "bmux_js", feature = "quickjs")))]
                let frames = None;
                start_scripts(&mut hosted, hooks, frames);
                finish_parsing(&mut hosted);
                Ok(hosted)
            }),
            #[cfg(not(any(feature = "simulator", feature = "native")))]
            _ => {
                let _ = (input, assets, hooks);
                unreachable!("no backend is enabled")
            }
        }
    }
}

/// The native engine, the backend to use outside consumer tests.
#[cfg(feature = "native")]
impl Default for HtmlEngine {
    fn default() -> Self {
        Self::native()
    }
}

impl HtmlEngine {
    /// An empty document to stream a source into ([`StreamingDocument::update`]), whose
    /// relative references resolve against `base` (or [`DEFAULT_BASE`]).
    ///
    /// Scripts never run in it, whatever `policy` says; its network policy and limits apply
    /// as for [`Self::load`].
    ///
    /// # Errors
    ///
    /// * As [`Self::load`].
    pub fn load_streaming(
        &self,
        base: Option<&str>,
        policy: PagePolicy,
    ) -> Result<StreamingDocument, HtmlError> {
        let policy = PagePolicy {
            script: models::ScriptPolicy::Off,
            ..policy
        };
        self.load("", base, policy).map(StreamingDocument::new)
    }
}

/// Start the page's script engine and run its scripts, when the build and
/// the policy allow scripts. A failure to start is reported to the console;
/// the page then renders without scripts.
#[cfg_attr(not(any(feature = "simulator", feature = "native")), allow(dead_code))]
fn start_scripts(
    hosted: &mut document::Hosted,
    hooks: ScriptHooks,
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))] frames: Option<quickjs::FramePages>,
    #[cfg(not(any(feature = "bmux_js", feature = "quickjs")))] _frames: Option<()>,
) {
    apply_document_metadata(
        &*hosted.page.borrow(),
        &hosted.assets,
        MetadataUntil::FirstScript,
    );
    hosted.hooks = hooks;
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    if hosted.assets.runs_scripts() {
        match quickjs::QuickJs::new(
            std::rc::Rc::clone(&hosted.page),
            hosted.assets.clone(),
            hosted.hooks.clone(),
            frames,
        ) {
            Ok(engine) => {
                hosted.script = Some(Box::new(engine));
                hosted.scripts_pending = true;
            }
            Err(error) => hosted.log_error(&error.message),
        }
    }
}

/// [`apply_document_metadata`] for a frame, whose parser waits at the first script if
/// `scripting`.
#[cfg(all(
    any(feature = "simulator", feature = "native"),
    any(feature = "bmux_js", feature = "quickjs")
))]
fn apply_frame_metadata(page: &dyn seams::Page, assets: &AssetLoader, scripting: bool) {
    let until = if scripting {
        MetadataUntil::FirstScript
    } else {
        MetadataUntil::End
    };
    apply_document_metadata(page, assets, until);
}

/// Finish the parse that waits for scripts if no engine is there to drive it on.
#[cfg_attr(not(any(feature = "simulator", feature = "native")), allow(dead_code))]
fn finish_parsing(hosted: &mut document::Hosted) {
    if hosted.script.is_some() {
        return;
    }
    while hosted.page.borrow_mut().next_parser_script().is_some() {}
    apply_document_metadata(&*hosted.page.borrow(), &hosted.assets, MetadataUntil::End);
    if hosted.page.borrow().memory_full() && !hosted.page.borrow().awaits_source() {
        let bound = hosted.assets.policy().limits.page_memory_bytes;
        hosted.log(
            models::ConsoleLevel::Error,
            format!("the page is cut off at its {bound} byte page memory bound"),
        );
    }
}

/// How far [`apply_document_metadata`] reads the document, in tree order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(all(feature = "native", any(feature = "bmux_js", feature = "quickjs"))),
    allow(dead_code)
)]
pub(crate) enum MetadataUntil {
    /// Everything parsed (or inserted) so far.
    End,
    /// Up to the first `<script>` element: what precedes the first script that runs.
    FirstScript,
    /// Up to this element (a script about to run).
    Node(models::NodeId),
}

/// Apply what the document's elements say about it: each
/// `<meta http-equiv="Content-Security-Policy">` in `<head>` from the moment it is there
/// (browsers ignore such elements elsewhere), and the first `<base href>` in tree order as
/// the frozen base URL (subject to `base-uri`). Only elements before `until` count, so a
/// policy applies to what comes after it. Safe to call repeatedly: each policy is added
/// once, and a document that did not change since all of its metadata was applied is not read
/// again.
#[cfg_attr(not(any(feature = "simulator", feature = "native")), allow(dead_code))]
pub(crate) fn apply_document_metadata(
    page: &dyn seams::Page,
    assets: &AssetLoader,
    until: MetadataUntil,
) {
    let version = page.metadata_version();
    if version.is_some() && version == assets.metadata_version() {
        return;
    }
    let is = |node, tag: &str| {
        page.tag_name(node)
            .is_some_and(|name| name.eq_ignore_ascii_case(tag))
    };
    let mut base = None;
    let mut stack = page.children(page.document());
    stack.reverse();
    let mut ended = false;
    while let Some(node) = stack.pop() {
        if match until {
            MetadataUntil::End => false,
            MetadataUntil::FirstScript => is(node, "script"),
            MetadataUntil::Node(stop) => node == stop,
        } {
            ended = true;
            break;
        }
        if base.is_none() && is(node, "base") {
            base = page.attribute(node, "href");
        }
        if is(node, "meta")
            && page
                .attribute(node, "http-equiv")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("content-security-policy"))
            && in_head(page, node)
            && let Some(content) = page.attribute(node, "content")
        {
            assets.add_meta_csp_element(node.0, &content);
        }
        if is(node, "meta")
            && page
                .attribute(node, "name")
                .is_some_and(|value| value.eq_ignore_ascii_case("referrer"))
            && let Some(content) = page.attribute(node, "content")
        {
            assets.add_meta_referrer_element(node.0, &content);
        }
        let mut children = page.children(node);
        children.reverse();
        stack.extend(children);
    }
    // After the policies before it, so a `<meta>` `base-uri` ahead of `<base>` governs it.
    if base.is_some() || !ended {
        assets.set_base_href(base.as_deref());
    }
    if !ended {
        assets.note_metadata(version);
    }
}

/// Whether `node` is inside the document's `<head>` (the `head` child of the `html` root).
fn in_head(page: &dyn seams::Page, node: models::NodeId) -> bool {
    let is = |node, tag: &str| {
        page.tag_name(node)
            .is_some_and(|name| name.eq_ignore_ascii_case(tag))
    };
    let mut at = page.parent(node);
    while let Some(parent) = at {
        if is(parent, "head") {
            return page.parent(parent).is_some_and(|html| {
                is(html, "html") && page.parent(html) == Some(page.document())
            });
        }
        at = page.parent(parent);
    }
    false
}
