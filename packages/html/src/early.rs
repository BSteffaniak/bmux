//! Documents whose source still comes.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::assets::AssetLoader;
use crate::models::HtmlError;
use crate::{Document, HtmlEngine};

/// What came of a document's source and its parser did not take yet.
#[derive(Debug, Default)]
pub struct Source {
    state: Mutex<Incoming>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Incoming {
    text: String,
    is_over: bool,
}

/// What a [`Source`] has for the parser.
#[derive(Debug, PartialEq, Eq)]
pub enum Taken {
    /// The next piece.
    Piece(String),
    /// Nothing until more comes.
    NotYet,
    /// Nothing any more.
    End,
}

#[cfg_attr(not(feature = "native"), allow(dead_code))]
impl Source {
    fn lock(&self) -> MutexGuard<'_, Incoming> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, piece: &str) {
        self.lock().text.push_str(piece);
        self.changed.notify_all();
    }

    fn end(&self) {
        self.lock().is_over = true;
        self.changed.notify_all();
    }

    /// Takes all that came since the last call.
    pub fn take(&self) -> Taken {
        let mut state = self.lock();
        if !state.text.is_empty() {
            return Taken::Piece(std::mem::take(&mut state.text));
        }
        if state.is_over {
            Taken::End
        } else {
            Taken::NotYet
        }
    }

    /// Whether [`Self::take`] has anything to tell.
    pub fn has_news(&self) -> bool {
        let state = self.lock();
        state.is_over || !state.text.is_empty()
    }

    /// Waits until all of the source came.
    pub fn wait_for_end(&self) {
        // simulation-safe: blocks only the document's own thread, for what has to have all of
        // the page (printing it), until whoever sends the source is done or gone.
        drop(
            self.changed
                .wait_while(self.lock(), |state| !state.is_over)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

/// A document whose response has begun ([`HtmlEngine::begin_response`]).
///
/// Dropping it gives up what it loads, or ends the source of the document made of it
/// ([`Self::open`]).
pub struct EarlyLoads {
    engine: HtmlEngine,
    assets: AssetLoader,
    #[cfg(feature = "native")]
    scan: Option<crate::native::preload::Scan>,
    source: Arc<Source>,
    is_open: bool,
}

impl std::fmt::Debug for EarlyLoads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EarlyLoads")
            .field("is_open", &self.is_open)
            .finish_non_exhaustive()
    }
}

impl EarlyLoads {
    #[cfg_attr(not(feature = "native"), allow(clippy::missing_const_for_fn))]
    pub(crate) fn new(
        engine: HtmlEngine,
        assets: AssetLoader,
        response: &crate::DocumentResponse,
    ) -> Self {
        #[cfg(feature = "native")]
        let scan = (engine.is_native() && assets.loads_ahead()).then(|| {
            let scripting = HtmlEngine::is_scripting(&assets);
            let mut scan = crate::native::preload::Scan::new(assets.clone(), scripting);
            for (name, value) in &response.headers {
                if name.eq_ignore_ascii_case("link") {
                    scan.link_header(value);
                }
            }
            scan
        });
        #[cfg(not(feature = "native"))]
        let _ = response;
        Self {
            engine,
            assets,
            #[cfg(feature = "native")]
            scan,
            source: Arc::default(),
            is_open: false,
        }
    }

    /// The next `piece` of the source is there: starts to load what it asks for, and goes to
    /// the document if there is one already.
    #[cfg_attr(
        not(feature = "native"),
        allow(clippy::missing_const_for_fn, clippy::needless_pass_by_ref_mut)
    )]
    pub fn source_came(&mut self, piece: &str) {
        #[cfg(feature = "native")]
        if let Some(scan) = &mut self.scan {
            scan.feed(piece);
            self.source.push(piece);
            if self.is_open {
                self.assets.source_came();
            }
        }
        #[cfg(not(feature = "native"))]
        let _ = (piece, &self.assets);
    }

    /// Whether a document made of what came so far ([`Self::open`]) would have something to
    /// show: text or an image in its body.
    #[must_use]
    #[cfg_attr(not(feature = "native"), allow(clippy::missing_const_for_fn))]
    pub fn has_content(&self) -> bool {
        #[cfg(feature = "native")]
        return self
            .scan
            .as_ref()
            .is_some_and(crate::native::preload::Scan::has_content);
        #[cfg(not(feature = "native"))]
        false
    }

    /// The document of what came so far, which goes on with what comes
    /// ([`Self::source_came`]) until `self` is dropped. `None` if it was asked for before, and
    /// for documents that do not load beside their page: those are made of all of their
    /// source ([`Self::load`]).
    #[cfg_attr(
        not(feature = "native"),
        allow(clippy::missing_const_for_fn, clippy::needless_pass_by_ref_mut)
    )]
    #[must_use]
    pub fn open(&mut self) -> Option<OpenDocument> {
        #[cfg(feature = "native")]
        if self.scan.is_some() && !self.is_open {
            self.is_open = true;
            return Some(OpenDocument {
                engine: self.engine.clone(),
                assets: self.assets.clone(),
                source: Arc::clone(&self.source),
            });
        }
        None
    }

    /// The document of `source`, which is all of what came.
    ///
    /// # Errors
    ///
    /// * As [`HtmlEngine::load_response`].
    #[cfg_attr(not(feature = "native"), allow(unused_mut))]
    pub fn load(mut self, source: &str) -> Result<Document, HtmlError> {
        #[cfg(feature = "native")]
        let is_scanned = self
            .scan
            .take()
            .map(crate::native::preload::Scan::end)
            .is_some();
        #[cfg(not(feature = "native"))]
        let is_scanned = false;
        self.engine.load_with(
            Input::Whole(source.to_string()),
            self.assets.clone(),
            is_scanned,
        )
    }
}

impl Drop for EarlyLoads {
    fn drop(&mut self) {
        if !self.is_open {
            return;
        }
        #[cfg(feature = "native")]
        if let Some(scan) = self.scan.take() {
            scan.end();
        }
        self.source.end();
        self.assets.source_came();
    }
}

/// What a document is made of.
pub enum Input {
    /// All of its source.
    #[cfg_attr(not(any(feature = "simulator", feature = "native")), allow(dead_code))]
    Whole(String),
    /// A source that still comes.
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    Coming(Arc<Source>),
}

/// A document to make of a source that still comes ([`EarlyLoads::open`]).
pub struct OpenDocument {
    engine: HtmlEngine,
    assets: AssetLoader,
    source: Arc<Source>,
}

impl std::fmt::Debug for OpenDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenDocument").finish_non_exhaustive()
    }
}

impl OpenDocument {
    /// The document. Its scripts run and its parser goes on as its source comes, when it is
    /// laid out or ticked; until then it is unfinished ([`Document::is_unfinished`]).
    ///
    /// # Errors
    ///
    /// * As [`HtmlEngine::load_response`].
    pub fn load(self) -> Result<Document, HtmlError> {
        self.engine
            .load_with(Input::Coming(self.source), self.assets, true)
    }
}
