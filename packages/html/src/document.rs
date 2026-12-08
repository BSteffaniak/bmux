//! The document handle: a page hosted on its own worker thread.
//!
//! Backends need not be `Send` (Blitz's document is not), so each document is
//! created on, and only touched from, a dedicated thread driven by messages.
//! The handle is `Send + Sync`. A panic inside the backend is caught on the
//! worker: the call reports an error, later layouts return an error snapshot,
//! and the document stops running.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::assets::AssetLoader;
use crate::models::{
    Activation, CellPoint, CellRect, Dirty, DispatchOutcome, ErrorKind, HtmlError, InputEvent,
    IslandId, LayoutSnapshot, NodeId, PixelSize, RasterImage, Viewport,
};
use crate::seams::{Page, Rasterizer};
use crate::snapshot::{self, FindMatch, HitTarget};

/// Everything the worker thread owns for one document.
pub struct Hosted {
    /// The page.
    pub page: Box<dyn Page>,
    /// Draws island pixels, when a rasterizer is enabled.
    pub rasterizer: Option<Box<dyn Rasterizer>>,
    /// Resolves references under the page policy.
    pub assets: AssetLoader,
    /// The latest successful layout.
    pub snapshot: Option<Arc<LayoutSnapshot>>,
    /// The focused node.
    pub focus: Option<NodeId>,
}

type Job = Box<dyn FnOnce(&mut Hosted) + Send>;
type Factory = Box<dyn FnOnce() -> Result<Hosted, HtmlError> + Send>;

/// A loaded HTML document.
pub struct Document {
    jobs: Mutex<Sender<Job>>,
    crash: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document")
            .field("crashed", &self.crash_message())
            .finish_non_exhaustive()
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(ToString::to_string)
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "the HTML engine panicked".to_string())
}

impl Document {
    /// Host a page built by `factory` on a new worker thread named after
    /// `name`.
    ///
    /// [`crate::HtmlEngine`] uses this for its backends; hosts can use it to run
    /// their own [`Page`] implementations behind the same handle.
    ///
    /// # Errors
    ///
    /// * The worker thread cannot start.
    /// * `factory` fails or panics.
    pub fn host(
        name: &str,
        factory: impl FnOnce() -> Result<Hosted, HtmlError> + Send + 'static,
    ) -> Result<Self, HtmlError> {
        let factory: Factory = Box::new(factory);
        let (jobs, receiver) = channel::<Job>();
        let (ready, loaded) = sync_channel::<Result<(), HtmlError>>(1);
        let crash = Arc::new(Mutex::new(None));
        let worker_crash = Arc::clone(&crash);
        std::thread::Builder::new()
            .name(format!("bmux-html-{name}"))
            .spawn(move || run_worker(factory, &receiver, &ready, &worker_crash))
            .map_err(|error| {
                HtmlError::new(ErrorKind::Load, format!("cannot start worker: {error}"))
            })?;
        match loaded.recv() {
            Ok(Ok(())) => Ok(Self {
                jobs: Mutex::new(jobs),
                crash,
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(HtmlError::new(
                ErrorKind::Crashed,
                "the HTML engine stopped while loading",
            )),
        }
    }

    fn crash_message(&self) -> Option<String> {
        self.crash
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Run `job` on the worker thread with the hosted page and wait for its
    /// result.
    ///
    /// This is the generic entry point to every seam: it gives the closure the
    /// page's [`crate::Dom`], [`crate::StyleEngine`], and
    /// [`crate::LayoutEngine`] on the thread that owns them.
    ///
    /// # Errors
    ///
    /// * The engine has crashed, or panics while running `job`.
    pub fn with_page<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Hosted) -> R + Send + 'static,
    ) -> Result<R, HtmlError> {
        let (reply, result) = sync_channel(1);
        let job: Job = Box::new(move |hosted| {
            let _ = reply.send(job(hosted));
        });
        let sent = self
            .jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(job);
        if sent.is_ok()
            && let Ok(value) = result.recv()
        {
            return Ok(value);
        }
        Err(HtmlError::new(
            ErrorKind::Crashed,
            self.crash_message()
                .unwrap_or_else(|| "the HTML engine stopped".to_string()),
        ))
    }

    /// Whether the engine has crashed.
    #[must_use]
    pub fn crashed(&self) -> bool {
        self.crash_message().is_some()
    }

    /// Lay the document out for `viewport`.
    ///
    /// Failures, including engine panics, produce a snapshot whose `error` is
    /// set and which draws nothing else.
    #[must_use]
    pub fn layout(&self, viewport: Viewport) -> Arc<LayoutSnapshot> {
        let result = self.with_page(move |hosted| {
            let snapshot = Arc::new(hosted.page.layout(viewport)?);
            hosted.snapshot = Some(Arc::clone(&snapshot));
            Ok::<_, HtmlError>(snapshot)
        });
        match result {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) | Err(error) => Arc::new(LayoutSnapshot::from_error(error)),
        }
    }

    /// Deliver an input event (document coordinates) and report its effects.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn dispatch(&self, event: InputEvent) -> Result<DispatchOutcome, HtmlError> {
        self.with_page(move |hosted| dispatch(hosted, &event))
    }

    /// Process completed resource loads and other pending work due at `now`.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn tick(&self, now: Duration) -> Result<Dirty, HtmlError> {
        self.with_page(move |hosted| hosted.page.tick(now))
    }

    /// What the latest layout paints at `point`.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn hit_test(&self, point: CellPoint) -> Result<HitTarget, HtmlError> {
        self.with_page(move |hosted| {
            let mut target = hosted
                .snapshot
                .as_deref()
                .map(|snapshot| snapshot::hit_test(snapshot, point))
                .unwrap_or_default();
            if let Some(node) = hosted.page.hit_test(point) {
                target.node = Some(node);
            }
            target
        })
    }

    /// Find `query` (ASCII case-insensitive) in the latest layout's text.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn find(&self, query: &str) -> Result<Vec<FindMatch>, HtmlError> {
        let query = query.to_string();
        self.with_page(move |hosted| {
            hosted
                .snapshot
                .as_deref()
                .map(|snapshot| snapshot::find(snapshot, &query))
                .unwrap_or_default()
        })
    }

    /// The border box of the element a fragment (`#name` or `name`) names in
    /// the latest layout, for scrolling it into view.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn scroll_to_anchor(&self, fragment: &str) -> Result<Option<CellRect>, HtmlError> {
        let fragment = fragment.to_string();
        self.with_page(move |hosted| {
            hosted
                .snapshot
                .as_deref()
                .and_then(|snapshot| snapshot::anchor_rect(snapshot, &fragment))
        })
    }

    /// Draw an island of the latest layout at `size` pixels, scaled down to
    /// the page's island pixel bound when larger.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    /// * The island does not exist or has no content.
    /// * No rasterizer is enabled, or it cannot draw the content.
    pub fn rasterize(&self, island: IslandId, size: PixelSize) -> Result<RasterImage, HtmlError> {
        self.with_page(move |hosted| {
            let content = hosted.page.island_content(island)?;
            let size = bound_pixels(size, hosted.assets.policy().limits.island_max_px);
            let rasterizer = hosted
                .rasterizer
                .as_mut()
                .ok_or_else(|| HtmlError::new(ErrorKind::Raster, "no rasterizer is enabled"))?;
            rasterizer.rasterize(&content, size)
        })?
    }
}

/// Scale `size` down, preserving aspect ratio, so it holds at most `max_px`
/// pixels.
#[must_use]
pub fn bound_pixels(size: PixelSize, max_px: u64) -> PixelSize {
    let area = size.area();
    if area <= max_px || area == 0 {
        return size;
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    // A ratio of two bounded pixel counts; the result is clamped to the input.
    {
        let scale = (max_px as f64 / area as f64).sqrt();
        let width = (f64::from(size.width) * scale).floor().max(1.0) as u32;
        let height = (f64::from(size.height) * scale).floor().max(1.0) as u32;
        PixelSize::new(width.min(size.width), height.min(size.height))
    }
}

fn run_worker(
    factory: Factory,
    jobs: &Receiver<Job>,
    ready: &std::sync::mpsc::SyncSender<Result<(), HtmlError>>,
    crash: &Mutex<Option<String>>,
) {
    let mut hosted = match catch_unwind(AssertUnwindSafe(factory)) {
        Ok(Ok(hosted)) => {
            let _ = ready.send(Ok(()));
            Some(hosted)
        }
        Ok(Err(error)) => {
            let _ = ready.send(Err(error));
            return;
        }
        Err(payload) => {
            let _ = ready.send(Err(HtmlError::new(
                ErrorKind::Crashed,
                panic_message(payload.as_ref()),
            )));
            return;
        }
    };
    while let Ok(job) = jobs.recv() {
        let Some(page) = hosted.as_mut() else {
            // Crashed: dropping the job drops its reply channel, so the caller
            // reads the recorded crash.
            drop(job);
            continue;
        };
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| job(page))) {
            *crash.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(panic_message(payload.as_ref()));
            // The page may be in an inconsistent state; dropping it may panic too.
            let broken = hosted.take();
            let _ = catch_unwind(AssertUnwindSafe(move || drop(broken)));
        }
    }
}

fn dispatch(hosted: &mut Hosted, event: &InputEvent) -> DispatchOutcome {
    let snapshot = hosted.snapshot.clone();
    let target = match event {
        InputEvent::Focus { node } => {
            let dirty = if hosted.focus == *node {
                Dirty::CLEAN
            } else {
                Dirty::PAINT
            };
            hosted.focus = *node;
            return DispatchOutcome {
                activation: None,
                focus: hosted.focus,
                dirty,
            };
        }
        InputEvent::Click { point } => {
            let hit = snapshot
                .as_deref()
                .map(|snapshot| snapshot::hit_test(snapshot, *point))
                .unwrap_or_default();
            if let (Some(link), Some(snapshot)) = (hit.link, snapshot.as_deref())
                && let Some(region) = snapshot.links.get(link as usize)
            {
                hosted.focus = Some(region.node);
                return DispatchOutcome {
                    activation: Some(Activation::Link {
                        node: region.node,
                        href: region.href.clone(),
                    }),
                    focus: hosted.focus,
                    dirty: Dirty::PAINT,
                };
            }
            hosted.page.hit_test(*point).or(hit.node)
        }
        InputEvent::Activate { node } => Some(*node),
    };
    let mut outcome = DispatchOutcome {
        activation: None,
        focus: hosted.focus,
        dirty: Dirty::CLEAN,
    };
    let mut current = target;
    while let Some(node) = current {
        let tag = hosted.page.tag_name(node);
        match tag.as_deref() {
            Some("a") => {
                if let Some(href) = hosted.page.attribute(node, "href") {
                    outcome.activation = Some(Activation::Link {
                        node,
                        href: hosted.assets.resolve_href(&href),
                    });
                    outcome.focus = Some(node);
                    break;
                }
            }
            Some("summary") => {
                if let Some(details) = hosted.page.parent(node)
                    && hosted.page.tag_name(details).as_deref() == Some("details")
                {
                    let open = hosted.page.attribute(details, "open").is_none();
                    let toggled = if open {
                        hosted.page.set_attribute(details, "open", "")
                    } else {
                        hosted.page.remove_attribute(details, "open")
                    };
                    if toggled.is_ok() {
                        outcome.activation = Some(Activation::Toggled {
                            node: details,
                            open,
                        });
                        outcome.dirty = Dirty::LAYOUT;
                    }
                    outcome.focus = Some(node);
                    break;
                }
            }
            _ => {}
        }
        if snapshot.as_deref().is_some_and(|snapshot| {
            snapshot
                .focusables
                .iter()
                .any(|focusable| focusable.node == node)
        }) {
            outcome.focus = Some(node);
            break;
        }
        current = hosted.page.parent(node);
    }
    if outcome.focus != hosted.focus {
        outcome.dirty = outcome.dirty.union(Dirty::PAINT);
    }
    hosted.focus = outcome.focus;
    outcome
}
