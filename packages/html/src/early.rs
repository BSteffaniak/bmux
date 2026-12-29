//! Loads for a document whose source still comes.

use crate::assets::AssetLoader;
use crate::models::HtmlError;
use crate::{Document, HtmlEngine};

/// A document whose response has begun ([`HtmlEngine::begin_response`]).
///
/// Dropping it gives up what it loads.
pub struct EarlyLoads {
    engine: HtmlEngine,
    assets: AssetLoader,
    #[cfg(feature = "native")]
    scan: Option<crate::native::preload::Scan>,
}

impl std::fmt::Debug for EarlyLoads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EarlyLoads").finish_non_exhaustive()
    }
}

impl EarlyLoads {
    #[cfg_attr(not(feature = "native"), allow(clippy::missing_const_for_fn))]
    pub(crate) fn new(engine: HtmlEngine, assets: AssetLoader) -> Self {
        #[cfg(feature = "native")]
        let scan = (engine.is_native() && assets.loads_ahead()).then(|| {
            let scripting = HtmlEngine::is_scripting(&assets);
            crate::native::preload::Scan::new(assets.clone(), scripting)
        });
        Self {
            engine,
            assets,
            #[cfg(feature = "native")]
            scan,
        }
    }

    /// The next `piece` of the source is there: starts to load what it asks for.
    #[cfg_attr(
        not(feature = "native"),
        allow(
            unused_variables,
            clippy::missing_const_for_fn,
            clippy::needless_pass_by_ref_mut
        )
    )]
    pub fn source_came(&mut self, piece: &str) {
        #[cfg(feature = "native")]
        if let Some(scan) = &mut self.scan {
            scan.feed(piece);
        }
    }

    /// The document of `source`, which is all of what came.
    ///
    /// # Errors
    ///
    /// * As [`HtmlEngine::load_response`].
    pub fn load(self, source: &str) -> Result<Document, HtmlError> {
        #[cfg(feature = "native")]
        let is_scanned = self.scan.is_some();
        #[cfg(not(feature = "native"))]
        let is_scanned = false;
        self.engine.load_with(source, self.assets, is_scanned)
    }
}
