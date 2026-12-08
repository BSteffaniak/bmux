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
//! Panics in a backend are caught and reported as error snapshots.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub use bmux_html_models as models;

mod assets;
mod document;
mod raster;
mod seams;
pub mod snapshot;

#[cfg(feature = "blitz")]
mod blitz;
#[cfg(feature = "simulator")]
pub mod simulator;
#[cfg(feature = "resvg")]
mod svg_raster;

use std::sync::Arc;

pub use assets::{
    AssetLoader, AssetRequest, AssetResolver, DEFAULT_BASE, NoAssets, decode_data_url,
};
pub use document::{Document, Hosted, bound_pixels};
pub use raster::{PixelRasterizer, scale_pixels};
pub use seams::{
    Dom, IslandContent, LayoutEngine, NodeKind, Page, Rasterizer, ScriptEngine, StyleEngine,
};
pub use snapshot::{FindMatch, HitTarget};

use models::{HtmlError, PagePolicy};

#[derive(Debug, Clone)]
enum Backend {
    #[cfg(feature = "simulator")]
    Simulator(simulator::SimulatorOptions),
    #[cfg(feature = "blitz")]
    Blitz,
}

/// Loads documents with one backend.
#[derive(Clone)]
pub struct HtmlEngine {
    backend: Backend,
    resolver: Arc<dyn AssetResolver>,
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
        }
    }

    /// The Blitz backend (html5ever, Stylo, Taffy).
    #[cfg(feature = "blitz")]
    #[must_use]
    pub fn blitz() -> Self {
        Self {
            backend: Backend::Blitz,
            resolver: Arc::new(NoAssets),
        }
    }

    /// Answer asset requests (relative images, stylesheets, fonts, and
    /// policy-permitted network URLs) with `resolver`.
    #[must_use]
    pub fn with_resolver(mut self, resolver: Arc<dyn AssetResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Parse `source` as an HTML document whose relative references resolve
    /// against `base` (or [`DEFAULT_BASE`]).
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
        match &self.backend {
            #[cfg(feature = "simulator")]
            Backend::Simulator(options) => {
                let options = options.clone();
                Document::host("simulator", move || {
                    let page = simulator::SimulatorPage::load(&source, assets.clone(), &options);
                    Ok(document::Hosted {
                        page: Box::new(page),
                        rasterizer: Some(Box::new(simulator::SimulatorRasterizer)),
                        assets,
                        snapshot: None,
                        focus: None,
                    })
                })
            }
            #[cfg(feature = "blitz")]
            Backend::Blitz => Document::host("blitz", move || {
                let page = blitz::BlitzPage::load(&source, assets.clone())?;
                Ok(document::Hosted {
                    page: Box::new(page),
                    rasterizer: Some(raster::default_rasterizer()),
                    assets,
                    snapshot: None,
                    focus: None,
                })
            }),
            #[cfg(not(any(feature = "simulator", feature = "blitz")))]
            _ => {
                let _ = (source, assets);
                unreachable!("no backend is enabled")
            }
        }
    }
}
