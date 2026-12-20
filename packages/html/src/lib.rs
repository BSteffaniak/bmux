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
//! * `simulator`: a deterministic in-memory backend with fixed-metric block
//!   layout and recorded DOM operations. Consumers test against it.
//! * `blitz`: html5ever parsing, the Stylo cascade, and Taffy block, flex, grid
//!   and table layout, measured in whole cells by a synthetic font built from
//!   BMUX cell geometry.
//! * `resvg`: draws inline SVG and images (SVG, PNG, JPEG, GIF first frame,
//!   WebP) for raster islands. Implies `blitz`.
//! * `quickjs`: runs page scripts with `QuickJS` through the seam traits only,
//!   so the same bindings drive the simulator, Blitz, or any later backend.
//!   Scripts run when the page policy allows them.
//! * `vello`: draws scripted `<canvas>` elements (Canvas 2D) with `vello_cpu`.
//!   Implies `quickjs`.
//! * `native`: the owned engine. `bmux_html_parser` into `bmux_dom`, the
//!   `bmux_css` cascade, `bmux_text` and `bmux_layout` in CSS px snapped to
//!   cells, painted into the same snapshot. Scripts see unsnapped pixel
//!   geometry.
//! * `svg-raster`: draws SVG islands with resvg for any backend.
//! * `bmux_js`: runs page scripts on the owned `bmux_js` engine instead of
//!   `QuickJS` (the same web platform through `bmux_web_api`). Implies
//!   `quickjs`.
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

mod assets;
#[cfg(any(feature = "blitz", feature = "native"))]
mod cell_sheet;
mod controls;
mod document;
mod raster;
mod script;
mod seams;
pub mod snapshot;
mod streaming;
mod svg_markup;

#[cfg(feature = "blitz")]
mod blitz;
#[cfg(feature = "vello")]
mod canvas;
#[cfg(feature = "native")]
mod native;
#[cfg(feature = "quickjs")]
mod quickjs;
#[cfg(feature = "simulator")]
pub mod simulator;
#[cfg(feature = "svg-raster")]
mod svg_raster;
#[cfg(any(feature = "quickjs", feature = "vello"))]
mod text_metrics;

use std::sync::Arc;

pub use assets::{
    AssetLoader, AssetRequest, AssetResolver, DEFAULT_BASE, NoAssets, decode_data_url,
};
pub use document::{Document, Hosted, bound_pixels};
pub use raster::{PixelRasterizer, scale_pixels};
pub use script::{BridgeConfig, ConsoleSink, HostBridge, ScriptHooks, StorageHook};
pub use seams::{
    Dom, DomEvent, EventDetail, HTML_NAMESPACE, IslandContent, LayoutEngine, MATHML_NAMESPACE,
    NodeKind, Page, Rasterizer, SVG_NAMESPACE, ScriptEngine, ScriptRequest, SharedPage,
    StyleEngine, script_stopped,
};
pub use snapshot::{FindMatch, HitTarget};
pub use streaming::StreamingDocument;

use models::{HtmlError, PagePolicy};

#[derive(Debug, Clone)]
enum Backend {
    #[cfg(feature = "simulator")]
    Simulator(simulator::SimulatorOptions),
    #[cfg(feature = "blitz")]
    Blitz,
    #[cfg(feature = "native")]
    Native,
}

/// Loads documents with one backend.
#[derive(Clone)]
pub struct HtmlEngine {
    backend: Backend,
    resolver: Arc<dyn AssetResolver>,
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
            hooks: ScriptHooks::default(),
        }
    }

    /// The Blitz backend (html5ever, Stylo, Taffy).
    #[cfg(feature = "blitz")]
    #[must_use]
    pub fn blitz() -> Self {
        Self {
            backend: Backend::Blitz,
            resolver: Arc::new(NoAssets),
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

    /// Persist `localStorage` through `hook` (keyed by document base URL).
    #[must_use]
    pub fn with_storage(mut self, hook: Arc<dyn StorageHook>) -> Self {
        self.hooks.storage = Some(hook);
        self
    }

    /// Whether this build can run page scripts.
    #[must_use]
    pub const fn scripts_supported() -> bool {
        cfg!(feature = "quickjs")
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
        let assets = AssetLoader::new(base, policy, Arc::clone(&self.resolver))?;
        let source = source.to_string();
        let hooks = self.hooks.clone();
        match &self.backend {
            #[cfg(feature = "simulator")]
            Backend::Simulator(options) => {
                let options = options.clone();
                Document::host("simulator", move || {
                    let page = simulator::SimulatorPage::load(&source, assets.clone(), &options);
                    let page: SharedPage = std::rc::Rc::new(std::cell::RefCell::new(page));
                    let mut hosted = document::Hosted::new(
                        page,
                        Some(Box::new(simulator::SimulatorRasterizer)),
                        assets,
                    );
                    start_scripts(&mut hosted, hooks);
                    Ok(hosted)
                })
            }
            #[cfg(feature = "blitz")]
            Backend::Blitz => Document::host("blitz", move || {
                let page = blitz::BlitzPage::load(&source, assets.clone())?;
                let page: SharedPage = std::rc::Rc::new(std::cell::RefCell::new(page));
                let mut hosted =
                    document::Hosted::new(page, Some(raster::default_rasterizer()), assets);
                start_scripts(&mut hosted, hooks);
                Ok(hosted)
            }),
            #[cfg(feature = "native")]
            Backend::Native => Document::host("native", move || {
                let scripting =
                    cfg!(feature = "quickjs") && assets.policy().script == models::ScriptPolicy::On;
                let page = native::NativePage::load(&source, assets.clone(), scripting);
                let page: SharedPage = std::rc::Rc::new(std::cell::RefCell::new(page));
                let mut hosted =
                    document::Hosted::new(page, Some(raster::default_rasterizer()), assets);
                start_scripts(&mut hosted, hooks);
                if hosted.script.is_none() {
                    // No engine drives the paused parse: finish it now.
                    while hosted.page.borrow_mut().next_parser_script().is_some() {}
                }
                Ok(hosted)
            }),
            #[cfg(not(any(feature = "simulator", feature = "blitz", feature = "native")))]
            _ => {
                let _ = (source, assets, hooks);
                unreachable!("no backend is enabled")
            }
        }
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
#[cfg_attr(
    not(any(feature = "simulator", feature = "blitz", feature = "native")),
    allow(dead_code)
)]
fn start_scripts(hosted: &mut document::Hosted, hooks: ScriptHooks) {
    hosted.hooks = hooks;
    #[cfg(feature = "quickjs")]
    if hosted.assets.policy().script == models::ScriptPolicy::On {
        match quickjs::QuickJs::new(
            std::rc::Rc::clone(&hosted.page),
            hosted.assets.clone(),
            hosted.hooks.clone(),
        ) {
            Ok(engine) => {
                hosted.script = Some(Box::new(engine));
                hosted.scripts_pending = true;
            }
            Err(error) => hosted.log_error(&error.message),
        }
    }
}
