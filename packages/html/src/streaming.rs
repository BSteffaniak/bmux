//! Documents that build up while their source is still being written.

use std::sync::Arc;

use crate::document::Document;
use crate::models::{
    CellPoint, HtmlError, IslandId, LayoutSnapshot, PixelSize, RasterImage, Viewport,
};
use crate::snapshot::HitTarget;

/// A document whose source is still arriving ([`crate::HtmlEngine::load_streaming`]).
///
/// Every [`Self::update`] parses the whole new source and reconciles the document with it:
/// nodes whose tag, namespace and attributes are unchanged are kept, changed text is updated
/// in place and only mismatching subtrees are replaced, so styling and layout only revisit
/// what changed. A streaming document never runs scripts, and its snapshots are marked
/// [`LayoutSnapshot::streaming`]. When the source is complete, hosts load it as an ordinary
/// document instead of upgrading this one.
#[derive(Debug)]
pub struct StreamingDocument {
    document: Document,
}

impl StreamingDocument {
    pub(crate) const fn new(document: Document) -> Self {
        Self { document }
    }

    /// Replace the source with `source`, the whole document written so far.
    ///
    /// # Errors
    ///
    /// * The engine has crashed, or panics while reconciling.
    /// * The backend cannot replace its source.
    pub fn update(&self, source: &str) -> Result<(), HtmlError> {
        let source = source.to_owned();
        self.document
            .with_page(move |hosted| hosted.page.borrow_mut().replace_source(&source))?
    }

    /// Lay the document out for `viewport`.
    ///
    /// Failures, including engine panics, produce a snapshot whose `error` is set and which
    /// draws nothing else.
    #[must_use]
    pub fn layout(&self, viewport: Viewport) -> Arc<LayoutSnapshot> {
        let result = self.document.with_page(move |hosted| {
            let mut snapshot = hosted.page.borrow_mut().layout(viewport)?;
            snapshot.streaming = true;
            let snapshot = Arc::new(snapshot);
            hosted.snapshot = Some(Arc::clone(&snapshot));
            Ok::<_, HtmlError>(snapshot)
        });
        match result {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) | Err(error) => {
                let mut snapshot = LayoutSnapshot::from_error(error);
                snapshot.streaming = true;
                Arc::new(snapshot)
            }
        }
    }

    /// What is at `point` in the latest layout (links report their targets).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn hit_test(&self, point: CellPoint) -> Result<HitTarget, HtmlError> {
        self.document.hit_test(point)
    }

    /// Draw an island of the latest layout at `size`.
    ///
    /// # Errors
    ///
    /// * As [`Document::rasterize`].
    pub fn rasterize(&self, island: IslandId, size: PixelSize) -> Result<RasterImage, HtmlError> {
        self.document.rasterize(island, size)
    }

    /// Whether the engine has crashed.
    #[must_use]
    pub fn crashed(&self) -> bool {
        self.document.crashed()
    }
}
