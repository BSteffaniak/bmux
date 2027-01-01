//! The document handle: a page hosted on its own worker thread.
//!
//! Backends need not be `Send` (the native page shares `Rc` state), so each document is
//! created on, and only touched from, a dedicated thread driven by messages.
//! The handle is `Send + Sync`. A panic inside the backend is caught on the
//! worker: the call reports an error, later layouts return an error snapshot,
//! and the document stops running.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bmux_web_fetch::Destination;

mod top_layer;

use crate::assets::AssetLoader;
use crate::console::{ConsoleBuffer, bounded};
use crate::controls;
use crate::models::{
    Activation, CellPoint, CellRect, ConsoleLevel, ConsoleMessage, Dirty, DispatchOutcome,
    ErrorKind, Focusable, FrameId, HtmlError, InputEvent, IslandId, IslandKind, IslandSource,
    LayoutSnapshot, LinkRegion, Modifiers, NodeId, PixelSize, PointerAction, PointerButton,
    RasterImage, ScriptProgress, ScrollGranularity, ScrollRequest, SnapshotOffsets,
    SnapshotRequest, Viewport, WindowEvent,
};
use crate::page_history::{HistoryPlace, PageHistory, SavedState};
use crate::script::ScriptHooks;
use crate::seams::{
    DomEvent, EventDetail, IslandContent, PrintSetup, PrintedPage, Rasterizer, ScriptEngine,
    ScriptRequest, ScrollAlign, ScrollPort, SharedPage,
};
use crate::snapshot::{self, DocumentMatch, DocumentTarget, FindMatch, FocusStep, HitTarget};

/// Layout passes per [`Document::layout`] while resize observers change the
/// document.
const LAYOUT_PASSES: usize = 4;
/// Script requests (focus, activation) carried out per operation.
const MAX_REQUESTS: usize = 256;
/// The worker thread's stack: room for deep layout trees and script
/// recursion.
const WORKER_STACK_BYTES: usize = 32 * 1024 * 1024;
/// How much of it a script may use (as much as `QuickJS` gets): a page that nests deeply keeps
/// the stack it touched for as long as it is open.
#[cfg(feature = "bmux_js")]
const SCRIPT_STACK_BYTES: usize = 8 * 1024 * 1024;
/// The free memory each heap of the allocator may keep.
#[cfg(any(feature = "native", feature = "scripts"))]
const FREE_MEMORY_BYTES: usize = 4 * 1024 * 1024;
/// How long the first layout waits for stylesheets that load beside the page: without them it
/// would show what they hide, and all of it would move.
const STYLE_WAIT: Duration = Duration::from_millis(1500);
/// How long it then waits for scripts, so that a page whose scripts are there is not shown
/// before and after them. Not longer than a frame or so: browsers show a page before scripts
/// that still come.
const SCRIPT_WAIT: Duration = Duration::from_millis(20);
/// How long a tick goes on with the document's own scripts, before the host can show what they
/// did (a script that takes longer goes on to its end).
const SCRIPT_SLICE: Duration = Duration::from_millis(150);
/// How long images far from the view wait at most for what else the page loads, which may never
/// end.
const IMAGES_WAIT: Duration = Duration::from_secs(5);
/// Rounds of script requests and `scroll` events per operation (listeners may scroll
/// again).
const SCROLL_EVENT_ROUNDS: usize = 8;

/// How far a document is whose scripts, stylesheets and images load beside its page.
#[derive(Debug, Default)]
pub struct Loading {
    /// Whether some of the document's scripts still wait for their turn, while the document is
    /// shown already.
    pub scripts_unfinished: bool,
    /// The loads that had ended when the next of them had to wait for one; `None` if it can run.
    pub scripts_wait_since: Option<u64>,
    /// Whether the document was ready to be shown once.
    pub has_started: bool,
    /// The loads beside the page that had ended at the last tick.
    pub seen_arrivals: u64,
    /// How many of the host's calls wait for the document's thread.
    pub calls: Arc<AtomicUsize>,
}

/// Everything the worker thread owns for one document.
pub struct Hosted {
    /// The page, shared with its script engine.
    pub page: SharedPage,
    /// Draws island pixels, when a rasterizer is enabled.
    pub rasterizer: Option<Box<dyn Rasterizer>>,
    /// Resolves references under the page policy.
    pub assets: AssetLoader,
    /// The latest successful layout.
    pub snapshot: Option<Arc<LayoutSnapshot>>,
    /// The focused node.
    pub focus: Option<NodeId>,
    /// The page's script engine, while scripts run.
    pub script: Option<Box<dyn ScriptEngine>>,
    /// Host hooks (the console sink receives engine diagnostics).
    pub hooks: ScriptHooks,
    /// Activations not yet reported.
    pub activations: Vec<Activation>,
    /// The most the page held outside its script heap, once its scripts are gone.
    pub peak_page_memory: u64,
    /// Console messages not yet taken.
    pub console: ConsoleBuffer,
    /// Script requests not yet carried out.
    pub requests: Vec<ScriptRequest>,
    /// The element a pointer button went down on.
    pub pressed: Option<NodeId>,
    /// The range input a primary press is dragging, with its value at the press.
    pub dragging: Option<(NodeId, String)>,
    /// The element under the pointer.
    pub hovered: Option<NodeId>,
    /// Whether the document's scripts still have to run (they run when the
    /// document is first laid out, or first used).
    pub scripts_pending: bool,
    /// How far a document that loads beside its page is.
    pub loading: Loading,
    /// A document rectangle to show that the host has not been told about yet (see
    /// [`DispatchOutcome::reveal`]).
    pub reveal: Option<CellRect>,
    /// The document row at which the host's view starts; `None`: it shows all of the document.
    pub view_row: Option<u32>,
    /// What the document's scripts know of it: `None` if that is not so, as a script scrolled
    /// since.
    pub told_view_row: Option<Option<u32>>,
    /// Whether a script scrolled the view, and the host was not told yet.
    pub is_view_asked: bool,
    /// Whether the document repainted its latest snapshot (after scrolling) since the host
    /// last laid it out: the host's copy is stale.
    pub repainted: bool,
    /// The frame document input is being handled in ([`in_frame`]): `page` is the frame's,
    /// node ids are its own, and events go to it.
    pub frame_scope: Option<FrameId>,
}

impl Hosted {
    /// A hosted page without scripts.
    #[must_use]
    pub fn new(
        page: SharedPage,
        rasterizer: Option<Box<dyn Rasterizer>>,
        assets: AssetLoader,
    ) -> Self {
        Self {
            page,
            rasterizer,
            assets,
            snapshot: None,
            focus: None,
            script: None,
            hooks: ScriptHooks::default(),
            activations: Vec::new(),
            peak_page_memory: 0,
            console: ConsoleBuffer::default(),
            requests: Vec::new(),
            pressed: None,
            dragging: None,
            hovered: None,
            scripts_pending: false,
            loading: Loading::default(),
            reveal: None,
            view_row: None,
            told_view_row: Some(None),
            is_view_asked: false,
            repainted: false,
            frame_scope: None,
        }
    }

    /// Run the document's scripts if they have not run yet, after telling
    /// the engine the viewport the document is about to be laid out for.
    pub fn start_scripts(&mut self, viewport: Option<Viewport>) {
        if !std::mem::take(&mut self.scripts_pending) {
            return;
        }
        #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
        let _scripts = bmux_web_api::probe::phase(bmux_web_api::probe::Phase::Scripts);
        if let Some(viewport) = viewport {
            self.script(|engine| engine.laid_out(viewport));
            tell_view(self);
        }
        if self.assets.loads_ahead() {
            self.loading.scripts_unfinished = true;
            self.start(viewport);
            return;
        }
        self.script(|engine| engine.run_document_scripts());
        // Scripts that were stopped do not keep the rest of the document away.
        crate::finish_parsing(self);
        process_requests(self);
    }

    /// Gives what loads beside the page a moment to come before the document is first shown,
    /// and runs its scripts as they do.
    fn start(&mut self, viewport: Option<Viewport>) {
        if std::mem::replace(&mut self.loading.has_started, true) || !self.assets.loads_ahead() {
            return;
        }
        // simulation-safe: bounds how long the document's own thread waits for its host.
        let mut until = Instant::now() + STYLE_WAIT;
        let mut has_styles = false;
        loop {
            let seen = self.assets.arrivals();
            if !has_styles && self.assets.outstanding(Destination::Style) == 0 {
                has_styles = true;
                until = Instant::now() + SCRIPT_WAIT;
            }
            self.go_on_with_scripts(until, false);
            if has_styles && !self.loading.scripts_unfinished && !self.awaits_source() {
                return;
            }
            // What will be done when it is shown is done while it waits.
            if let Some(viewport) = viewport {
                let mut page = self.page.borrow_mut();
                if !has_styles {
                    page.prepare_styles(viewport);
                } else if page.needs_layout() {
                    // (The layout that shows it says what went wrong.)
                    let _ = page.layout(viewport);
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || !self.assets.wait_for_arrival(seen, left) {
                return;
            }
        }
    }

    /// Runs the document's scripts that can run, until `until`. If it `yields`, then also not
    /// after the one that runs while the host calls: it wants to show the document, or to say
    /// what the user did.
    fn go_on_with_scripts(&mut self, until: Instant, yields: bool) {
        if self.script.is_none() && self.awaits_source() {
            crate::finish_parsing(self);
        }
        if !self.scripts_can_go_on() {
            return;
        }
        let seen = self.assets.arrivals();
        let calls = Arc::clone(&self.loading.calls);
        let is_over = || {
            // simulation-safe: bounds how long the document's own thread runs scripts at once.
            Instant::now() >= until || yields && calls.load(Ordering::Acquire) > 0
        };
        let progress = loop {
            // (One script at a time.)
            let now = Instant::now();
            let progress = self.script(|engine| engine.continue_document_scripts(Some(now)));
            if progress != Some(ScriptProgress::More) || is_over() {
                break progress;
            }
        };
        self.loading.scripts_unfinished = !matches!(progress, None | Some(ScriptProgress::Done));
        self.loading.scripts_wait_since =
            (progress == Some(ScriptProgress::Waiting)).then_some(seen);
        // Scripts that were stopped do not keep the rest of the document away.
        crate::finish_parsing(self);
        process_requests(self);
    }

    fn is_unfinished(&self) -> bool {
        self.loading.scripts_unfinished
            || self.awaits_source()
            || self.assets.outstanding(Destination::Style) > 0
    }

    fn is_loading(&self) -> bool {
        self.is_unfinished()
            || self.script.as_ref().is_some_and(|engine| {
                catch_unwind(AssertUnwindSafe(|| engine.is_loading())).unwrap_or(false)
            })
    }

    fn has_later_images(&self) -> bool {
        self.page.borrow().has_later_images()
    }

    /// Whether images that can wait load now, as nothing else does.
    fn is_due_for_images(&self) -> bool {
        self.has_later_images() && !self.is_loading()
    }

    /// Whether more of the document's source is on its way.
    fn awaits_source(&self) -> bool {
        self.page.borrow().awaits_source()
    }

    fn scripts_can_go_on(&self) -> bool {
        self.loading.scripts_unfinished
            && self
                .loading
                .scripts_wait_since
                .is_none_or(|seen| seen != self.assets.arrivals())
    }

    /// Report an engine diagnostic to the console.
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    pub(crate) fn log_error(&mut self, text: &str) {
        self.log(ConsoleLevel::Error, text.to_string());
    }

    pub(crate) fn log(&mut self, level: ConsoleLevel, text: String) {
        let message = bounded(ConsoleMessage {
            level,
            text,
            source: None,
        });
        if let Some(sink) = &self.hooks.console {
            sink.message(self.assets.base(), &message);
        }
        self.console.push(message);
    }

    fn collect_script_effects(&mut self) {
        let Some(engine) = self.script.as_mut() else {
            return;
        };
        let effects = catch_unwind(AssertUnwindSafe(|| {
            (
                engine.take_console(),
                engine.take_activations(),
                engine.take_requests(),
            )
        }));
        if let Ok((console, activations, requests)) = effects {
            for message in console {
                self.console.push(message);
            }
            self.activations.extend(activations);
            self.requests.extend(requests);
        }
    }

    /// Run `call` on the script engine. Engine failures and panics stop
    /// scripts (the document keeps rendering what it has); `None` then.
    pub fn script<R>(
        &mut self,
        call: impl FnOnce(&mut dyn ScriptEngine) -> Result<R, HtmlError>,
    ) -> Option<R> {
        let engine = self.script.as_mut()?;
        let outcome = catch_unwind(AssertUnwindSafe(|| call(engine.as_mut())));
        self.collect_script_effects();
        match outcome {
            Ok(Ok(value)) => Some(value),
            Ok(Err(_)) => {
                // The engine logged why it stopped.
                self.drop_script();
                None
            }
            Err(payload) => {
                let message = panic_message(payload.as_ref());
                self.log(
                    ConsoleLevel::Error,
                    format!("scripts stopped: the script engine panicked: {message}"),
                );
                self.drop_script();
                None
            }
        }
    }

    fn drop_script(&mut self) {
        self.loading.scripts_unfinished = false;
        // (The rest of the document is there without them.)
        self.page.borrow_mut().hold_parser(false);
        let engine = self.script.take();
        if let Some(engine) = &engine {
            self.peak_page_memory = engine.peak_page_memory();
        }
        let _ = catch_unwind(AssertUnwindSafe(move || drop(engine)));
        // Most often the page filled its memory bound: do not keep that much for the process.
        #[cfg(any(feature = "native", feature = "scripts"))]
        bmux_vmem::release_free_memory();
    }

    /// Fire a DOM event; returns whether its default action should run. In a frame scope the
    /// event is at the frame document's node (the engine routes it to the frame's realm).
    fn fire(&mut self, event: &DomEvent) -> bool {
        if self.script.is_none() {
            return true;
        }
        let Some(frame) = self.frame_scope else {
            return self
                .script(|engine| engine.dispatch_event(event))
                .unwrap_or(true);
        };
        let mut event = event.clone();
        event.target = event.target.in_frame(frame);
        if let EventDetail::Focus { related } = &mut event.detail {
            *related = related.map(|node| node.in_frame(frame));
        }
        self.script(|engine| engine.dispatch_event(&event))
            .unwrap_or(true)
    }

    fn viewport(&self) -> Viewport {
        self.snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.viewport)
            .unwrap_or_else(|| Viewport::new(80, 24))
    }
}

type Job = Box<dyn FnOnce(&mut Hosted) + Send>;
type Factory = Box<dyn FnOnce() -> Result<Hosted, HtmlError> + Send>;

/// A loaded HTML document.
pub struct Document {
    jobs: Mutex<Sender<Job>>,
    /// How many of them wait.
    calls: Arc<AtomicUsize>,
    crash: Arc<Mutex<Option<String>>>,
    /// The worker thread (detached when the document is dropped, joined by
    /// [`Document::close`]).
    worker: Option<std::thread::JoinHandle<()>>,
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
        let calls = Arc::<AtomicUsize>::default();
        let worker_calls = Arc::clone(&calls);
        let worker = std::thread::Builder::new()
            .name(format!("bmux-html-{name}"))
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || run_worker(factory, &receiver, &worker_calls, &ready, &worker_crash))
            .map_err(|error| {
                HtmlError::new(ErrorKind::Load, format!("cannot start worker: {error}"))
            })?;
        match loaded.recv() {
            Ok(Ok(())) => Ok(Self {
                jobs: Mutex::new(jobs),
                calls,
                crash,
                worker: Some(worker),
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(HtmlError::new(
                ErrorKind::Crashed,
                "the HTML engine stopped while loading",
            )),
        }
    }

    /// Close the document and wait until its page is torn down: its scripts' engine
    /// released and its compiled code offered to the process's code cache. Dropping a
    /// document tears it down in the background instead; a host that opens another document
    /// of the same scripts right after (or measures) closes it first.
    ///
    /// # Errors
    ///
    /// * The page panicked while being torn down.
    pub fn close(mut self) -> Result<(), HtmlError> {
        let worker = self.worker.take();
        // Dropping the job channel ends the worker's loop, which drops the page.
        drop(self);
        match worker.map(std::thread::JoinHandle::join) {
            Some(Err(payload)) => Err(HtmlError::new(
                ErrorKind::Crashed,
                panic_message(payload.as_ref()),
            )),
            _ => Ok(()),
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
        self.run(None, job)
    }

    /// Run `job` after the document's scripts have started (laid out for
    /// `viewport` when given).
    fn run<R: Send + 'static>(
        &self,
        viewport: Option<Viewport>,
        job: impl FnOnce(&mut Hosted) -> R + Send + 'static,
    ) -> Result<R, HtmlError> {
        self.run_as_it_is(move |hosted| {
            hosted.start_scripts(viewport);
            job(hosted)
        })
    }

    /// Run `job` whether the document's scripts have started or not.
    fn run_as_it_is<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Hosted) -> R + Send + 'static,
    ) -> Result<R, HtmlError> {
        let (reply, result) = sync_channel(1);
        let job: Job = Box::new(move |hosted| {
            let _ = reply.send(job(hosted));
        });
        self.calls.fetch_add(1, Ordering::AcqRel);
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
        let result = self.run(Some(viewport), move |hosted| layout(hosted, viewport));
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
        self.with_page(move |hosted| {
            #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
            let _tick = bmux_web_api::probe::phase(bmux_web_api::probe::Phase::Tick);
            hosted.loading.seen_arrivals = hosted.assets.arrivals();
            let was_asked = hosted.is_view_asked;
            let now = hosted.assets.time().reach(now);
            hosted.go_on_with_scripts(Instant::now() + SCRIPT_SLICE, true);
            let page = hosted.page.borrow_mut().tick(now);
            let scripted = hosted
                .script(|engine| engine.tick(now))
                .unwrap_or(Dirty::CLEAN);
            process_requests(hosted);
            hosted.page.borrow_mut().load_new_links();
            if hosted.is_due_for_images() || now >= IMAGES_WAIT && hosted.has_later_images() {
                hosted.page.borrow_mut().load_later_images();
            }
            let dirty = page.union(scripted).union(script_dirty(hosted));
            // (The host is to show another part.)
            if hosted.is_view_asked && !was_asked {
                dirty.union(Dirty::PAINT)
            } else {
                dirty
            }
        })
    }

    /// Tell scripts the page became hidden (`true`: a background tab, a detached client)
    /// or visible again (`document.visibilityState`, `visibilitychange`).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn set_hidden(&self, hidden: bool) -> Result<(), HtmlError> {
        self.with_page(move |hosted| {
            let _ = hosted.script(|engine| engine.set_hidden(hidden));
            process_requests(hosted);
        })
    }

    /// Count where the document's scripts spend their instructions: samples by script name
    /// (`bmux:prelude.js` is the web platform's own JavaScript), for profiles. Engines that
    /// cannot count report nothing.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn set_script_profile(&self, on: bool) -> Result<(), HtmlError> {
        self.with_page(move |hosted| {
            if let Some(engine) = hosted.script.as_mut() {
                engine.set_script_profile(on);
            }
        })
    }

    /// The instruction samples counted since profiling started (see
    /// [`Self::set_script_profile`]).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn take_script_profile(&self) -> Result<Vec<(String, u64)>, HtmlError> {
        self.with_page(|hosted| {
            hosted
                .script
                .as_mut()
                .map_or_default(|engine| engine.take_script_profile())
        })
    }

    /// Tell scripts about a linked top-level context ([`WindowEvent`]): this page's opener, a
    /// message from a page it is linked with, or that one closed. What scripts request in
    /// response (a reply's [`Activation::PostMessage`], say) waits in
    /// [`Self::take_activations`].
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn window_event(&self, event: WindowEvent) -> Result<(), HtmlError> {
        self.with_page(move |hosted| {
            let _ = hosted.script(|engine| engine.window_event(&event));
            process_requests(hosted);
        })
    }

    /// Evaluate a classic script in the page and return its completion
    /// value as text (for hosts' diagnostics and tests).
    ///
    /// # Errors
    ///
    /// * The engine has crashed, scripts do not run for this document, or
    ///   the script throws.
    pub fn evaluate(&self, source: &str) -> Result<String, HtmlError> {
        let source = source.to_string();
        self.with_page(move |hosted| {
            if hosted.script.is_none() {
                return Err(HtmlError::new(
                    ErrorKind::NotFound,
                    "scripts do not run for this document",
                ));
            }
            let mut thrown = None;
            let value = hosted.script(|engine| match engine.evaluate(&source) {
                Err(error) if error.kind != ErrorKind::Limit => {
                    thrown = Some(error);
                    Ok(String::new())
                }
                other => other,
            });
            process_requests(hosted);
            match (thrown, value) {
                (Some(error), _) => Err(error),
                (None, Some(value)) => Ok(value),
                (None, None) => Err(crate::seams::script_stopped("the engine stopped")),
            }
        })?
    }

    /// Whether the document's scripts are running (a script engine is
    /// enabled, the policy allows scripts, and no bound stopped them).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn scripts_running(&self) -> Result<bool, HtmlError> {
        self.with_page(|hosted| hosted.script.is_some())
    }

    /// Starts the document, which will be shown in `viewport`: gives what loads beside it a
    /// moment to come, and runs the scripts that can run, as the first use of it does (which
    /// knows of no viewport, except for [`Self::layout`]). Returns whether its scripts are
    /// running ([`Self::scripts_running`]).
    ///
    /// Scripts see that the host's view of it starts at `view_row`, or shows all of it (`None`),
    /// as [`Self::set_root_window`] says. Layouts cover all of it until that is called.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn start(&self, viewport: Viewport, view_row: Option<u32>) -> Result<bool, HtmlError> {
        self.run_as_it_is(move |hosted| {
            hosted.view_row = view_row;
            hosted.start_scripts(Some(viewport));
            hosted.script.is_some()
        })
    }

    /// Activations scripts requested outside [`Self::dispatch`] (from timers,
    /// animation frames, or loading), in order.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn take_activations(&self) -> Result<Vec<Activation>, HtmlError> {
        self.with_page(|hosted| std::mem::take(&mut hosted.activations))
    }

    /// The most bytes the page held at once outside its script heap, as counted for
    /// [`crate::models::ResourceLimits::page_memory_bytes`].
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn peak_page_memory(&self) -> Result<u64, HtmlError> {
        self.with_page(|hosted| {
            hosted.script.as_ref().map_or_else(
                || {
                    let now = hosted.page.borrow().memory_bytes();
                    hosted.peak_page_memory.max(now)
                },
                |script| script.peak_page_memory(),
            )
        })
    }

    /// Console messages logged since the last call (at most the latest
    /// thousand, and the latest two megabytes of text).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn take_console(&self) -> Result<Vec<ConsoleMessage>, HtmlError> {
        self.with_page(|hosted| hosted.console.take())
    }

    /// The document's current URL: the URL it loaded with, or where a
    /// same-document navigation (`history.pushState`, a fragment link,
    /// `location.hash`) moved it. Cross-document navigations are reported as
    /// [`Activation::Navigate`] instead.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn location(&self) -> Result<String, HtmlError> {
        self.with_page(|hosted| {
            hosted
                .script
                .as_ref()
                .and_then(|engine| catch_unwind(AssertUnwindSafe(|| engine.location())).ok())
                .flatten()
                .unwrap_or_else(|| hosted.assets.base().to_string())
        })
    }

    /// The document's entries in the session history, if they changed more than `changes` times
    /// ([`PageHistory::changes`]; a document starts with one entry and no changes).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn history_since(&self, changes: u64) -> Result<Option<PageHistory>, HtmlError> {
        self.with_page(move |hosted| {
            let engine = hosted.script.as_ref()?;
            catch_unwind(AssertUnwindSafe(|| engine.history_since(changes))).ok()?
        })
    }

    /// What the document keeps with each of its entries ([`Self::history_since`]), for when one of
    /// them has to be loaded again. Empty if it has gone nowhere and keeps nothing.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn saved_states(&self) -> Result<Vec<SavedState>, HtmlError> {
        self.with_page(|hosted| {
            hosted
                .script(|engine| engine.saved_states())
                .unwrap_or_default()
        })
    }

    /// Tell the document where it is in the history of its tab (`history.length`, and the
    /// `history.state` it starts with): before [`Self::start`], or when the host comes back to it.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn set_history(&self, place: HistoryPlace) -> Result<(), HtmlError> {
        self.run_as_it_is(move |hosted| {
            let _ = hosted.script(|engine| engine.set_history(&place));
        })
    }

    /// Go `delta` entries in the document's own history, as `history.go()` does: its URL changes
    /// and `popstate` fires. Past its entries, it asks for [`Activation::Traverse`].
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn traverse(&self, delta: i32) -> Result<(), HtmlError> {
        self.with_page(move |hosted| {
            let _ = hosted.script(|engine| engine.traverse(delta));
            process_requests(hosted);
        })
    }

    /// Tell the document that another takes its place: `pagehide` fires, its scripts see it
    /// hidden, and `unload` fires if it is not kept. With `keep`, the host would like to keep it
    /// to come back to ([`Self::come_back`]), and does not tick it meanwhile. Returns whether it
    /// can: not one that is not all there, has a connection open, listens for `unload`, or whose
    /// scripts were stopped.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn leave(&self, keep: bool) -> Result<bool, HtmlError> {
        self.with_page(move |hosted| {
            let keep = keep && !hosted.is_unfinished();
            let has_scripts = hosted.script.is_some();
            let kept = hosted.script(|engine| engine.leave(keep));
            process_requests(hosted);
            kept.unwrap_or_else(|| keep && !has_scripts && !hosted.assets.runs_scripts())
        })
    }

    /// Tell a document that was kept ([`Self::leave`]) that it is shown again: its scripts see
    /// that, and `pageshow` fires.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn come_back(&self) -> Result<(), HtmlError> {
        self.with_page(|hosted| {
            let _ = hosted.script(|engine| engine.come_back());
            process_requests(hosted);
        })
    }

    /// When the document next needs [`Self::tick`] (a timer or animation
    /// frame is due), in document time; `None` when nothing is scheduled.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn next_wake(&self) -> Result<Option<Duration>, HtmlError> {
        self.with_page(|hosted| {
            // Something came that the page goes on with.
            if hosted.scripts_can_go_on()
                || (hosted.loading.seen_arrivals != hosted.assets.arrivals()
                    && hosted.page.borrow().needs_layout())
                || hosted.is_due_for_images()
            {
                return Some(Duration::ZERO);
            }
            hosted
                .script
                .as_ref()
                .and_then(|engine| catch_unwind(AssertUnwindSafe(|| engine.next_wake())).ok())
                .flatten()
        })
    }

    /// What time it is in the document: that of its last tick, unless its time is
    /// [live](crate::NetworkHooks::live_time). [`Self::next_wake`] is in the same time.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn time(&self) -> Result<Duration, HtmlError> {
        self.with_page(|hosted| hosted.assets.time().now())
    }

    /// Whether the document itself is not all there yet: its source still comes, some of its
    /// scripts did not run, or stylesheets are on their way. It says nothing of what scripts ask for
    /// ([`Self::is_loading`]), which may never end.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn is_unfinished(&self) -> Result<bool, HtmlError> {
        self.with_page(|hosted| hosted.is_unfinished())
    }

    /// Whether scripts or the page's stylesheets wait for the network, for hosts that want a page to settle. A response
    /// that is read in pieces as it comes does not count, as it may have no end. Only requests
    /// through [`crate::NetworkHooks::streaming`] can be open when the document is asked.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn is_loading(&self) -> Result<bool, HtmlError> {
        self.with_page(|hosted| hosted.is_loading())
    }

    /// Whether scripts wait for anything of the network, as [`Self::is_loading`] but with the
    /// next piece of a response that is read as it comes: the page may change without a timer
    /// or input, so hosts that ask for its frames have to go on asking.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn is_receiving(&self) -> Result<bool, HtmlError> {
        self.with_page(|hosted| {
            hosted.is_unfinished()
                || hosted.assets.outstanding(Destination::Image) > 0
                || hosted.script.as_ref().is_some_and(|engine| {
                    catch_unwind(AssertUnwindSafe(|| engine.is_receiving())).unwrap_or(false)
                })
        })
    }

    /// Collect script garbage now, freeing detached nodes nothing references.
    /// The engine also collects on its own; hosts rarely need this.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn collect_garbage(&self) -> Result<(), HtmlError> {
        self.with_page(|hosted| {
            hosted.script(|engine| {
                engine.collect_garbage();
                Ok(())
            });
        })
    }

    /// Offer the code the document's scripts compiled to the process's code cache now (a
    /// host may ask this of a long-lived background tab), so later documents load it
    /// compiled and documents alive pick it up instead of compiling it. A document also
    /// offers on its own once it has run a while, and when it closes. Returns whether there
    /// was any to offer.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn offer_code(&self) -> Result<bool, HtmlError> {
        self.with_page(|hosted| {
            hosted
                .script(|engine| Ok(engine.offer_code()))
                .unwrap_or(false)
        })
    }

    /// What the latest layout paints at `point`.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn hit_test(&self, point: CellPoint) -> Result<HitTarget, HtmlError> {
        self.with_page(move |hosted| {
            let mut target = fresh_snapshot(hosted)
                .as_deref()
                .map_or_default(|snapshot| snapshot::hit_test(snapshot, point));
            if let Some(node) = hosted.page.borrow().hit_test(point) {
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
            fresh_snapshot(hosted)
                .as_deref()
                .map_or_default(|snapshot| snapshot::find(snapshot, &query))
        })
    }

    /// What the latest layout paints of the whole document as `request` asks, hidden items
    /// included (see [`crate::LayoutEngine::snapshot`]): for queries over all of it, where
    /// the layout snapshot holds only what the root window and the clips show. Only what
    /// the request asks for is painted (a band of rows, the text that may hold a match,
    /// list markers, the metadata). Backends whose snapshots leave nothing out give their
    /// latest layout snapshot (with the containers as they are).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn snapshot(
        &self,
        request: SnapshotRequest,
    ) -> Result<Option<Arc<LayoutSnapshot>>, HtmlError> {
        self.with_page(move |hosted| whole(hosted, &request).map(|(snapshot, _)| snapshot))
    }

    /// The document laid out for print: `@media print` styles apply, the content is
    /// fragmented onto pages whose boxes come from the document's `@page` rules (size,
    /// margins, `:first` / `:left` / `:right`, named pages) with `setup`'s page size and
    /// margins where they say `auto`, and each page is painted to cells. Lay the document
    /// out first (its scripts run on the first layout); its screen layout is rebuilt on the
    /// next layout. With `setup.raster`, each page is also drawn in pixels, with its images
    /// (decoded through the rasterizer as screenshots draw them) and page-margin boxes.
    /// `None` when the backend cannot paginate.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn paginate(&self, setup: PrintSetup) -> Result<Option<Vec<PrintedPage>>, HtmlError> {
        self.with_page(move |hosted| {
            let mut pages = hosted.page.borrow_mut().paginate(&setup);
            if let (Some(pages), Some(scale)) = (pages.as_mut(), setup.raster) {
                let max_px = hosted.assets.policy().limits.island_max_px;
                for (index, page) in pages.iter_mut().enumerate() {
                    let wanted = hosted.page.borrow().printed_islands(index, scale);
                    let mut islands = std::collections::BTreeMap::new();
                    for (island, size) in wanted {
                        if islands.contains_key(&island) {
                            continue;
                        }
                        let Ok(content) = island_content(hosted, island) else {
                            continue;
                        };
                        if let Some(rasterizer) = hosted.rasterizer.as_mut()
                            && let Ok(image) =
                                rasterizer.rasterize(&content, bound_pixels(size, max_px))
                        {
                            islands.insert(island, image);
                        }
                    }
                    page.raster = hosted.page.borrow().printed_raster(index, scale, &islands);
                }
            }
            hosted.page.borrow_mut().release_print();
            pages
        })
    }

    /// Find `query` (ASCII case-insensitive) anywhere in the document's text, including
    /// text scroll containers have scrolled away or clip, each match with the scroll
    /// container offsets that bring it into view ([`Self::reveal_match`] applies them).
    /// Matches come in block order, as [`snapshot::find`] gives them.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn find_all(&self, query: &str) -> Result<Vec<DocumentMatch>, HtmlError> {
        let query = query.to_string();
        self.with_page(move |hosted| {
            let Some(current) = fresh_snapshot(hosted) else {
                return Vec::new();
            };
            let request = SnapshotRequest::containing(&query, SnapshotOffsets::Origin);
            let Some((full, unscrolled)) = whole(hosted, &request) else {
                return Vec::new();
            };
            let page = hosted.page.borrow();
            snapshot::find(&full, &query)
                .into_iter()
                .map(|found| {
                    if !unscrolled {
                        return DocumentMatch {
                            found,
                            scrolls: Vec::new(),
                        };
                    }
                    let chain = page.scroll_ancestors(found.context).unwrap_or_default();
                    snapshot::reveal_match(&current, &chain, found)
                })
                .collect()
        })
    }

    /// Scroll the containers around a match from [`Self::find_all`] so it shows, and give
    /// its bounds in document cells for the host to show (the root scroller's part). Lay
    /// the document out again afterwards when containers scrolled.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn reveal_match(&self, found: &DocumentMatch) -> Result<Option<CellRect>, HtmlError> {
        let found = found.clone();
        self.with_page(move |hosted| {
            hosted.page.borrow_mut().keep_relevant(found.found.context);
            let (cw, ch) = cell_px(hosted);
            for target in &found.scrolls {
                hosted.page.borrow_mut().set_scroll_offset(
                    target.node,
                    f64::from(target.offset.col) * cw,
                    f64::from(target.offset.row) * ch,
                );
            }
            found.found.rects.iter().copied().reduce(|a, b| {
                let (col, row) = (a.col.min(b.col), a.row.min(b.row));
                CellRect::new(
                    col,
                    row,
                    a.right().max(b.right()) - col,
                    a.bottom().max(b.bottom()) - row,
                )
            })
        })
    }

    /// Show only the root content on document rows `rows` (what the host's view of the
    /// document shows; it scrolls the root itself) from the next layout on: the engine
    /// paints and lists those rows with a margin of as many again above and below, and
    /// snapshots say which rows they cover (`LayoutSnapshot::root_rows`). Ask again with
    /// the new rows before the view scrolls past them. `None` lists every row.
    ///
    /// Scripts see it as the scroll position of the window (`scrollY`,
    /// `scroll` events, `IntersectionObserver`); without a view, all of the document counts as
    /// seen. Where they scroll to comes as [`DispatchOutcome::reveal`] or [`Self::take_reveal`].
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn set_root_window(&self, rows: Option<std::ops::Range<u32>>) -> Result<(), HtmlError> {
        self.with_page(move |hosted| {
            let row = rows.as_ref().map(|rows| rows.start);
            hosted.page.borrow_mut().set_root_window(rows);
            hosted.view_row = row;
            tell_view(hosted);
        })
    }

    /// Lay the page out on up to `threads` threads (1: on its engine thread alone; the
    /// default uses up to 4 where the machine has them). Layouts come out the same at any
    /// count, and a simulated engine always uses one.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn set_layout_threads(&self, threads: usize) -> Result<(), HtmlError> {
        self.with_page(move |hosted| hosted.page.borrow_mut().set_layout_threads(threads))
    }

    /// The frame documents the page shows, by `<iframe>` element (see the crate README,
    /// "Frames").
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn frames(&self) -> Result<Vec<(NodeId, crate::models::FrameId)>, HtmlError> {
        self.with_page(|hosted| {
            hosted
                .page
                .borrow()
                .frames()
                .into_iter()
                .map(|(element, frame)| (element, frame.id))
                .collect()
        })
    }

    /// The frame showing at `point` of the latest layout, with the cell in the frame's
    /// document. Snapshot items of frames carry their frame in their ids
    /// ([`NodeId::frame`](crate::models::NodeId::frame)).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn frame_at(&self, point: CellPoint) -> Result<Option<crate::frames::FrameHit>, HtmlError> {
        self.with_page(move |hosted| hosted.page.borrow().frame_at(point))
    }

    /// Scroll the root of the frame shown in the `<iframe>` `element` by `cols` / `rows`
    /// cells; whether it moved (the next layout shows it).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn scroll_frame(&self, element: NodeId, cols: i32, rows: i32) -> Result<bool, HtmlError> {
        self.with_page(move |hosted| hosted.page.borrow_mut().scroll_frame(element, cols, rows))
    }

    /// The anchor a fragment (`#name` or `name`) names, anywhere in the document (scroll
    /// containers may have scrolled it away), with the scrolls that bring it into view.
    /// Layout snapshots list only the anchors of what their scrollports show.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn anchor(&self, fragment: &str) -> Result<Option<DocumentTarget>, HtmlError> {
        let name = fragment.strip_prefix('#').unwrap_or(fragment).to_string();
        self.with_page(move |hosted| {
            let (whole, current, unscrolled) = whole_metadata(hosted, SnapshotOffsets::Origin)?;
            let anchor = whole.anchors.iter().find(|anchor| *anchor.name == *name)?;
            Some(reveal(
                hosted,
                &current,
                unscrolled,
                anchor.node,
                anchor.rect,
            ))
        })
    }

    /// The focus target sequential focus navigation moves to from `from` (the next in tab
    /// order, or the previous with `backwards`; the first or last without `from`),
    /// anywhere in the document, wrapping around, with the scrolls that bring it into
    /// view. Targets with a negative `tabindex` are skipped. Layout snapshots list only
    /// the focus targets of what their scrollports show.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn focus_step(
        &self,
        from: Option<NodeId>,
        backwards: bool,
    ) -> Result<Option<FocusStep>, HtmlError> {
        self.with_page(move |hosted| {
            let (whole, current, unscrolled) = whole_metadata(hosted, SnapshotOffsets::Origin)?;
            let targets: Vec<_> = whole
                .focusables
                .iter()
                .filter(|target| target.tab_index >= 0 && !is_inert(hosted, target.node))
                .collect();
            let count = targets.len();
            let at = from.and_then(|node| targets.iter().position(|t| t.node == node));
            let next = match (at, backwards) {
                _ if count == 0 => return None,
                (None, false) => 0,
                (None, true) => count - 1,
                (Some(index), false) => (index + 1) % count,
                (Some(index), true) => (index + count - 1) % count,
            };
            let mut focusable = targets[next].clone();
            let target = reveal(hosted, &current, unscrolled, focusable.node, focusable.rect);
            focusable.rect = target.rect;
            Some(FocusStep { focusable, target })
        })
    }

    /// The focus target of `node`, anywhere in the document, where it is now (scroll
    /// containers as they are).
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn focus_target(&self, node: NodeId) -> Result<Option<Focusable>, HtmlError> {
        self.with_page(move |hosted| {
            let current = fresh_snapshot(hosted)?;
            if let Some(found) = current.focusables.iter().find(|t| t.node == node) {
                return Some(found.clone());
            }
            let (whole, _, _) = whole_metadata(hosted, SnapshotOffsets::Current)?;
            whole.focusables.iter().find(|t| t.node == node).cloned()
        })
    }

    /// The links with cells in `area` (document cells, scroll containers as they are),
    /// each with its rectangles there, whether or not the snapshot lists them.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn links_in(&self, area: CellRect) -> Result<Vec<LinkRegion>, HtmlError> {
        self.with_page(move |hosted| {
            let Some((whole, _, _)) = whole_metadata(hosted, SnapshotOffsets::Current) else {
                return Vec::new();
            };
            whole
                .links
                .iter()
                .filter_map(|link| {
                    let rects: Vec<CellRect> = link
                        .rects
                        .iter()
                        .copied()
                        .filter(|rect| !rect.intersection(&area).is_empty())
                        .collect();
                    (!rects.is_empty()).then(|| LinkRegion {
                        rects,
                        ..link.clone()
                    })
                })
                .collect()
        })
    }

    /// Scroll the containers around a target from [`Self::anchor`] or [`Self::focus_step`]
    /// so it shows, and give its bounds in document cells for the host to show (the root
    /// scroller's part). Lay the document out again afterwards when containers scrolled.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn reveal_target(&self, target: &DocumentTarget) -> Result<CellRect, HtmlError> {
        let target = target.clone();
        self.with_page(move |hosted| {
            hosted.page.borrow_mut().keep_relevant(target.node);
            let (cw, ch) = cell_px(hosted);
            for scroll in &target.scrolls {
                hosted.page.borrow_mut().set_scroll_offset(
                    scroll.node,
                    f64::from(scroll.offset.col) * cw,
                    f64::from(scroll.offset.row) * ch,
                );
            }
            target.rect
        })
    }

    /// Scroll the element a fragment (`#name` or `name`) names into view: its scroll
    /// containers scroll so it shows at their start (fragment navigation), and its border
    /// box in document cells after that comes back for the host to show (the root
    /// scroller's part). Lay the document out again afterwards when containers scrolled.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn scroll_to_anchor(&self, fragment: &str) -> Result<Option<CellRect>, HtmlError> {
        let fragment = fragment.to_string();
        self.with_page(move |hosted| {
            let name = fragment.strip_prefix('#').unwrap_or(&fragment);
            if let Some(node) = fragment_target(hosted, name) {
                reveal_node(hosted, node, ScrollAlign::Start);
                if let Some(rect) = hosted.reveal.take() {
                    return Some(rect);
                }
            }
            fresh_snapshot(hosted)
                .as_deref()
                .and_then(|snapshot| snapshot::anchor_rect(snapshot, &fragment))
        })
    }

    /// The latest document rectangle scripts asked to show outside [`Self::dispatch`]
    /// (`scrollIntoView` or a fragment navigation from a timer), not reported yet.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    pub fn take_reveal(&self) -> Result<Option<CellRect>, HtmlError> {
        self.with_page(take_reveal)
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
            let content = island_content(hosted, island)?;
            let size = bound_pixels(size, hosted.assets.policy().limits.island_max_px);
            let rasterizer = hosted
                .rasterizer
                .as_mut()
                .ok_or_else(|| HtmlError::new(ErrorKind::Raster, "no rasterizer is enabled"))?;
            rasterizer.rasterize(&content, size)
        })?
    }
}

impl Document {
    /// Draw the whole document of the latest layout in pixels, at `scale` device pixels per
    /// CSS px (backends with a pixel painter: native). Islands are drawn by the document's
    /// rasterizer when one is enabled.
    ///
    /// # Errors
    ///
    /// * The engine has crashed.
    /// * The backend cannot paint pixels, or nothing was laid out yet.
    pub fn screenshot(&self, scale: f32) -> Result<RasterImage, HtmlError> {
        self.with_page(move |hosted| {
            let max_px = hosted.assets.policy().limits.island_max_px;
            let wanted = hosted.page.borrow().screenshot_islands(scale);
            let mut islands = std::collections::BTreeMap::new();
            for (island, size) in wanted {
                let Ok(content) = island_content(hosted, island) else {
                    continue;
                };
                if let Some(rasterizer) = hosted.rasterizer.as_mut()
                    && let Ok(image) = rasterizer.rasterize(&content, bound_pixels(size, max_px))
                {
                    islands.insert(island, image);
                }
            }
            hosted.page.borrow_mut().screenshot(scale, &islands)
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
    calls: &Arc<AtomicUsize>,
    ready: &std::sync::mpsc::SyncSender<Result<(), HtmlError>>,
    crash: &Mutex<Option<String>>,
) {
    // Scripts whose source nests too deep throw instead of overflowing the stack, which would
    // abort the process.
    #[cfg(feature = "bmux_js")]
    bmux_web_api::bmux_js::set_thread_stack(SCRIPT_STACK_BYTES);
    // Workers come and go with their pages: what a page's thread freed does not stay with the
    // allocator.
    #[cfg(any(feature = "native", feature = "scripts"))]
    {
        static LIMITED: std::sync::Once = std::sync::Once::new();
        LIMITED.call_once(|| bmux_vmem::limit_free_memory(FREE_MEMORY_BYTES));
    }
    let created = {
        #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
        let _create = bmux_web_api::probe::phase(bmux_web_api::probe::Phase::DocumentCreate);
        catch_unwind(AssertUnwindSafe(factory))
    };
    let mut hosted = match created {
        Ok(Ok(mut hosted)) => {
            hosted.loading.calls = Arc::clone(calls);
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
        calls.fetch_sub(1, Ordering::AcqRel);
        let Some(page) = hosted.as_mut() else {
            // Crashed: dropping the job drops its reply channel, so the caller
            // reads the recorded crash.
            drop(job);
            continue;
        };
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
            #[cfg(feature = "native")]
            let _stage = bmux_layout::probe::stage(bmux_layout::probe::Stage::Job);
            job(page);
        })) {
            *crash.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(panic_message(payload.as_ref()));
            // The page may be in an inconsistent state; dropping it may panic too.
            let broken = hosted.take();
            let _ = catch_unwind(AssertUnwindSafe(move || drop(broken)));
        }
    }
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    let _teardown = bmux_web_api::probe::phase(bmux_web_api::probe::Phase::Teardown);
    drop(hosted);
    // Closing a heavy page frees its memory for the system, not only for the process.
    #[cfg(any(feature = "native", feature = "scripts"))]
    bmux_vmem::release_thread_memory();
}

/// Paint changes scripts made (canvas drawing, scrolling) and layout changes they left.
fn script_dirty(hosted: &mut Hosted) -> Dirty {
    let painted = hosted
        .script(|engine| Ok(engine.take_painted()))
        .unwrap_or(false)
        || hosted.repainted
        || hosted.page.borrow().needs_paint();
    let relaid = hosted
        .script(|engine| Ok(engine.take_relaid()))
        .unwrap_or(false);
    let layout = hosted.page.borrow().needs_layout() || relaid;
    match (layout, painted) {
        (true, _) => Dirty::LAYOUT,
        (false, true) => Dirty::PAINT,
        (false, false) => Dirty::CLEAN,
    }
}

/// What the whole document paints as `request` asks and whether its positions are
/// unscrolled, or the latest snapshot (as scrolled) from backends whose snapshots leave
/// nothing out.
fn whole(hosted: &mut Hosted, request: &SnapshotRequest) -> Option<(Arc<LayoutSnapshot>, bool)> {
    let current = fresh_snapshot(hosted)?;
    let full = hosted.page.borrow_mut().snapshot(request);
    Some(full.map_or((current, false), |mut full| {
        if !full.islands.is_empty() {
            annotate_islands(hosted, Arc::make_mut(&mut full));
        }
        (full, request.offsets == SnapshotOffsets::Origin)
    }))
}

/// The whole document's metadata at `offsets` (see [`SnapshotRequest::metadata`]), the
/// latest snapshot, and whether the metadata is unscrolled (else it is the snapshot's).
fn whole_metadata(
    hosted: &mut Hosted,
    offsets: SnapshotOffsets,
) -> Option<(Arc<LayoutSnapshot>, Arc<LayoutSnapshot>, bool)> {
    let current = fresh_snapshot(hosted)?;
    let full = hosted
        .page
        .borrow_mut()
        .snapshot(&SnapshotRequest::metadata(offsets));
    Some(match full {
        Some(full) => (full, current, offsets == SnapshotOffsets::Origin),
        None => (Arc::clone(&current), current, false),
    })
}

/// The focus target sequential focus navigation moves to from the focused one (see
/// [`Document::focus_step`]).
/// Whether a node of the page cannot be used now (what is in a frame, as its frame).
fn is_inert(hosted: &Hosted, node: NodeId) -> bool {
    node.frame() == FrameId::TOP && hosted.page.borrow().is_inert(node)
}

fn next_focus(hosted: &mut Hosted, backwards: bool) -> Option<NodeId> {
    let (whole, _, _) = whole_metadata(hosted, SnapshotOffsets::Origin)?;
    let targets: Vec<NodeId> = whole
        .focusables
        .iter()
        .filter(|target| target.tab_index >= 0 && !is_inert(hosted, target.node))
        .map(|target| target.node)
        .collect();
    let count = targets.len();
    if count == 0 {
        return None;
    }
    let at = hosted
        .focus
        .and_then(|node| targets.iter().position(|&t| t == node));
    let next = match (at, backwards) {
        (None, false) => 0,
        (None, true) => count - 1,
        (Some(index), false) => (index + 1) % count,
        (Some(index), true) => (index + count - 1) % count,
    };
    Some(targets[next])
}

/// How to reveal `rect` of `node`: from the unscrolled document through its scroll
/// containers when `unscrolled`, else as it is.
fn reveal(
    hosted: &Hosted,
    current: &LayoutSnapshot,
    unscrolled: bool,
    node: NodeId,
    rect: CellRect,
) -> DocumentTarget {
    if !unscrolled {
        return DocumentTarget {
            node,
            rect,
            scrolls: Vec::new(),
        };
    }
    let chain = hosted
        .page
        .borrow()
        .scroll_ancestors(node)
        .unwrap_or_default();
    snapshot::reveal_rect(current, &chain, node, rect)
}

/// The latest snapshot, painted again first when scroll containers scrolled since it was
/// taken (geometry is unchanged, so this repaints without laying out).
fn fresh_snapshot(hosted: &mut Hosted) -> Option<Arc<LayoutSnapshot>> {
    let stale = {
        let page = hosted.page.borrow();
        page.needs_paint() && !page.needs_layout()
    };
    if stale && let Some(viewport) = hosted.snapshot.as_deref().and_then(|s| s.viewport) {
        let painted = hosted.page.borrow_mut().layout(viewport);
        if let Ok(mut snapshot) = painted {
            annotate_islands(hosted, &mut snapshot);
            hosted.snapshot = Some(Arc::new(snapshot));
            hosted.repainted = true;
        }
    }
    hosted.snapshot.clone()
}

fn layout(hosted: &mut Hosted, viewport: Viewport) -> Result<Arc<LayoutSnapshot>, HtmlError> {
    hosted.start(Some(viewport));
    tell_view(hosted);
    let mut snapshot = hosted.page.borrow_mut().layout(viewport)?;
    if hosted.script.is_some() {
        // Resize events and observers may change the document; lay it out
        // again (a bounded number of times) so the snapshot reflects them.
        for _ in 0..LAYOUT_PASSES {
            hosted.script(|engine| engine.laid_out(viewport));
            process_requests(hosted);
            if !hosted.page.borrow().needs_layout() {
                break;
            }
            snapshot = hosted.page.borrow_mut().layout(viewport)?;
        }
        // This layout shows whatever scripts laid out on their own before it.
        let _ = hosted.script(|engine| Ok(engine.take_relaid()));
        annotate_islands(hosted, &mut snapshot);
    }
    let snapshot = Arc::new(snapshot);
    hosted.snapshot = Some(Arc::clone(&snapshot));
    hosted.repainted = false;
    Ok(snapshot)
}

/// Scripted canvases and script-built inline SVG have pixels the backend
/// does not know about: mark them drawable.
fn annotate_islands(hosted: &Hosted, snapshot: &mut LayoutSnapshot) {
    let Some(engine) = hosted.script.as_ref() else {
        return;
    };
    let page = hosted.page.borrow();
    for island in &mut snapshot.islands {
        match island.kind {
            IslandKind::Canvas => {
                if let Some(size) = engine.canvas_size(island.node)
                    && size.area() > 0
                    && cfg!(feature = "canvas")
                {
                    island.intrinsic = Some(size);
                    island.source = IslandSource::Lazy;
                }
            }
            IslandKind::Svg if page.tag_name(island.node).as_deref() == Some("svg") => {
                island.source = IslandSource::Lazy;
                if island.intrinsic.is_none() {
                    island.intrinsic = crate::svg_markup::intrinsic_size(&*page, island.node);
                }
            }
            _ => {}
        }
    }
}

fn island_content(hosted: &mut Hosted, island: IslandId) -> Result<IslandContent, HtmlError> {
    let target = hosted.snapshot.as_deref().and_then(|snapshot| {
        snapshot
            .islands
            .iter()
            .find(|candidate| candidate.id == island)
            .map(|candidate| (candidate.node, candidate.kind))
    });
    if hosted.script.is_some()
        && let Some((node, kind)) = target
    {
        match kind {
            IslandKind::Canvas => {
                if let Some(image) = hosted
                    .script
                    .as_mut()
                    .and_then(|engine| engine.canvas_pixels(node))
                {
                    return Ok(IslandContent::Pixels(image));
                }
            }
            IslandKind::Svg if hosted.page.borrow().tag_name(node).as_deref() == Some("svg") => {
                return Ok(hosted.page.borrow().svg_content(node));
            }
            _ => {}
        }
    }
    hosted.page.borrow().island_content(island)
}

/// Carry out focus changes, activations and reveals scripts requested, then fire `scroll`
/// at scroll containers that moved.
fn process_requests(hosted: &mut Hosted) {
    deliver_csp_violations(hosted);
    fire_skip_changes(hosted);
    // Scroll listeners may request more (and scroll again): a bounded number of rounds.
    for _ in 0..SCROLL_EVENT_ROUNDS {
        carry_out_requests(hosted);
        if !fire_scroll_events(hosted) {
            return;
        }
    }
    hosted.requests.clear();
    let _ = hosted.page.borrow_mut().take_scrolled();
}

/// Fire `securitypolicyviolation` at the document for the CSP violations since the last
/// delivery (CSP 3 "report a violation": the violation's element is not tracked, so the
/// document is the target), then send their reports.
fn deliver_csp_violations(hosted: &mut Hosted) {
    if hosted.script.is_some() && hosted.scripts_pending {
        // Violations found while the document loaded (styles, fetches) wait for its
        // scripts, whose listeners would have seen them in document order.
        return;
    }
    let violations = hosted.assets.take_csp_violations();
    if violations.is_empty() {
        return;
    }
    if hosted.script.is_some() {
        let document = hosted.page.borrow().document();
        for (violation, element) in violations {
            // CSP 3 "report a violation": at the element while it is connected, else at
            // the document.
            let target = element
                .map(NodeId)
                .filter(|&node| hosted.page.borrow().is_connected(node))
                .unwrap_or(document);
            hosted.fire(&DomEvent {
                kind: "securitypolicyviolation".to_string(),
                target,
                bubbles: true,
                cancelable: false,
                detail: EventDetail::SecurityPolicyViolation(Box::new(violation)),
            });
        }
    }
    hosted.assets.send_csp_reports();
}

fn carry_out_requests(hosted: &mut Hosted) {
    for _ in 0..MAX_REQUESTS {
        if hosted.requests.is_empty() {
            break;
        }
        let request = hosted.requests.remove(0);
        match request {
            ScriptRequest::Focus(node) => {
                hosted.focus = node;
                hosted.page.borrow_mut().focus_changed(node);
                if let Some(node) = node {
                    reveal_node(hosted, node, ScrollAlign::Nearest);
                }
            }
            ScriptRequest::Activate { node, toggled } => default_action(hosted, node, toggled, 0),
            ScriptRequest::ScrollView(row) => scroll_view(hosted, row),
            ScriptRequest::Reveal(node) => {
                // The script scrolled the containers; the host shows the rest.
                if let Some(rect) = current_rect(hosted, node) {
                    hosted.reveal = Some(rect);
                }
            }
        }
    }
    hosted.requests.clear();
}

/// What the host is asked to show, which it knows of then.
const fn take_reveal(hosted: &mut Hosted) -> Option<CellRect> {
    hosted.is_view_asked = false;
    hosted.reveal.take()
}

/// Has the host show the document from `row` on.
fn scroll_view(hosted: &mut Hosted, row: u32) {
    // (Higher than the view, so that it starts there.)
    let height = u32::from(hosted.viewport().rows).saturating_add(1);
    hosted.reveal = Some(CellRect::new(0, row, 1, height));
    hosted.is_view_asked = true;
    hosted.told_view_row = None;
}

/// Tells scripts where the host's view is, if it moved. (Not while it has still to hear of where
/// a script wants it.)
fn tell_view(hosted: &mut Hosted) {
    let row = hosted.view_row;
    if hosted.is_view_asked || hosted.told_view_row == Some(row) || hosted.script.is_none() {
        return;
    }
    hosted.told_view_row = Some(row);
    hosted.script(|engine| engine.view_moved(row));
    process_requests(hosted);
}

/// Fire `contentvisibilityautostatechange` at each `content-visibility: auto` element
/// that started or stopped skipping its contents (CSS Contain 2 §4.1; it does not
/// bubble).
fn fire_skip_changes(hosted: &mut Hosted) {
    let changes = hosted.page.borrow_mut().take_skip_changes();
    if hosted.script.is_none() {
        return;
    }
    for (target, skipped) in changes {
        if hosted.page.borrow().is_connected(target) {
            hosted.fire(&DomEvent {
                kind: "contentvisibilityautostatechange".to_string(),
                target,
                bubbles: false,
                cancelable: false,
                detail: EventDetail::ContentVisibilityAutoStateChange { skipped },
            });
        }
    }
}

/// Fire `scroll` at every scroll container that moved (CSSOM View: it does not bubble at
/// elements). Returns whether any fired.
fn fire_scroll_events(hosted: &mut Hosted) -> bool {
    let scrolled = hosted.page.borrow_mut().take_scrolled();
    if scrolled.is_empty() || hosted.script.is_none() {
        return false;
    }
    for node in scrolled {
        if hosted.page.borrow().is_connected(node) {
            hosted.fire(&DomEvent::plain("scroll", node, false, false));
        }
    }
    true
}

/// A node's border box in document cells now (after any scrolling).
fn current_rect(hosted: &mut Hosted, node: NodeId) -> Option<CellRect> {
    fresh_snapshot(hosted);
    hosted.page.borrow().node_rect(node)
}

/// Scroll the scroll containers around `node` so it shows (`block` alignment, nearest
/// inline), and ask the host to show its box.
fn reveal_node(hosted: &mut Hosted, node: NodeId, block: ScrollAlign) {
    hosted
        .page
        .borrow_mut()
        .scroll_into_view(node, block, ScrollAlign::Nearest);
    if let Some(rect) = current_rect(hosted, node) {
        hosted.reveal = Some(rect);
    }
}

/// The element a fragment names: the element with that id, else the first `<a>` with
/// that name (HTML *find a potential indicated element*).
fn fragment_target(hosted: &Hosted, name: &str) -> Option<NodeId> {
    if name.is_empty() {
        return None;
    }
    let page = hosted.page.borrow();
    page.element_by_id(name).or_else(|| {
        let document = page.document();
        page.query_selector_all_in(document, "a[name]")
            .ok()?
            .into_iter()
            .find(|&anchor| page.attribute(anchor, "name").as_deref() == Some(name))
    })
}

/// The fragment of a link to the document itself (`#id`, or the document's URL with a
/// fragment), if `href` is one.
fn same_document_fragment(hosted: &Hosted, href: &str) -> Option<String> {
    let resolved = hosted.assets.resolve_href(href);
    let (target, fragment) = resolved.split_once('#')?;
    let base = hosted.assets.base();
    let base = base.split_once('#').map_or(base, |(base, _)| base);
    (href.starts_with('#') || target == base).then(|| fragment.to_string())
}

/// The center of a node's latest rectangle, in CSS pixels.
fn center_px(hosted: &Hosted, node: NodeId) -> (i64, i64) {
    let viewport = hosted.viewport();
    let rect = hosted
        .page
        .borrow()
        .node_rect(node)
        .unwrap_or_else(|| CellRect::new(0, 0, 1, 1));
    point_px(
        viewport,
        CellPoint::new(rect.col + rect.width / 2, rect.row + rect.height / 2),
    )
}

fn point_px(viewport: Viewport, point: CellPoint) -> (i64, i64) {
    let (width, height) = (
        i64::from(viewport.cell_px.width),
        i64::from(viewport.cell_px.height),
    );
    (
        i64::from(point.col) * width + width / 2,
        i64::from(point.row) * height + height / 2,
    )
}

fn mouse_event(
    kind: &str,
    target: NodeId,
    at: (i64, i64),
    button: PointerButton,
    modifiers: Modifiers,
) -> DomEvent {
    DomEvent {
        kind: kind.to_string(),
        target,
        bubbles: true,
        cancelable: kind != "mouseenter" && kind != "mouseleave",
        detail: EventDetail::Mouse {
            client_x: at.0,
            client_y: at.1,
            button,
            modifiers,
        },
    }
}

/// The element a click on `node` activates: the nearest ancestor-or-self
/// with activation behavior.
fn activator(hosted: &Hosted, node: NodeId) -> Option<NodeId> {
    let page = hosted.page.borrow();
    let mut current = Some(node);
    while let Some(at) = current {
        match page.tag_name(at).as_deref() {
            Some("a") if page.attribute(at, "href").is_some() => return Some(at),
            Some("button" | "input" | "select" | "textarea" | "label") => return Some(at),
            Some("summary")
                if page.parent(at).is_some_and(|details| {
                    page.tag_name(details).as_deref() == Some("details")
                }) =>
            {
                return Some(at);
            }
            _ => {}
        }
        current = page.parent(at);
    }
    None
}

/// The nearest ancestor-or-self a click focuses.
fn focus_target(hosted: &Hosted, node: NodeId) -> Option<NodeId> {
    let page = hosted.page.borrow();
    let focusables = hosted
        .snapshot
        .as_deref()
        .map_or_default(|snapshot| snapshot.focusables.as_slice());
    let mut current = Some(node);
    while let Some(at) = current {
        let tag = page.tag_name(at);
        let control = matches!(
            tag.as_deref(),
            Some("button" | "input" | "select" | "textarea" | "summary")
        ) || (tag.as_deref() == Some("a") && page.attribute(at, "href").is_some());
        if control && !controls::is_disabled(&*page, at) || focusables.iter().any(|f| f.node == at)
        {
            return Some(at);
        }
        current = page.parent(at);
    }
    None
}

/// Move focus, firing `blur`/`focusout` and `focus`/`focusin`.
fn set_focus(hosted: &mut Hosted, node: Option<NodeId>) {
    if hosted.focus == node {
        return;
    }
    let previous = hosted.focus;
    hosted.focus = node;
    let framed = |node: Option<NodeId>| node.map(NodeId::frame).filter(|&f| f != FrameId::TOP);
    if hosted.frame_scope.is_none() && (framed(previous).is_some() || framed(node).is_some()) {
        // Focus in a frame document: its page knows its own focused node; the page shows the
        // frame's (its `<iframe>` is not focused itself).
        hosted
            .page
            .borrow_mut()
            .focus_changed(node.filter(|n| n.frame() == FrameId::TOP));
        if let Some(frame) = framed(previous).filter(|&f| Some(f) != framed(node))
            && let Some(page) = frame_page(&hosted.page, frame)
        {
            page.borrow_mut().focus_changed(None);
        }
        if let (Some(frame), Some(node)) = (framed(node), node)
            && let Some(page) = frame_page(&hosted.page, frame)
        {
            page.borrow_mut().focus_changed(Some(node.local()));
        }
    } else {
        hosted.page.borrow_mut().focus_changed(node);
    }
    if let Some(previous) = previous {
        hosted.fire(&DomEvent {
            kind: "blur".into(),
            target: previous,
            bubbles: false,
            cancelable: false,
            detail: EventDetail::Focus { related: node },
        });
        hosted.fire(&DomEvent {
            kind: "focusout".into(),
            target: previous,
            bubbles: true,
            cancelable: false,
            detail: EventDetail::Focus { related: node },
        });
    }
    if let Some(node) = node {
        hosted.fire(&DomEvent {
            kind: "focus".into(),
            target: node,
            bubbles: false,
            cancelable: false,
            detail: EventDetail::Focus { related: previous },
        });
        hosted.fire(&DomEvent {
            kind: "focusin".into(),
            target: node,
            bubbles: true,
            cancelable: false,
            detail: EventDetail::Focus { related: previous },
        });
    }
}

/// A trusted click on `target`: checkboxes change first (and change back if
/// the click is cancelled), then listeners, then the default action.
fn click(hosted: &mut Hosted, target: NodeId, at: (i64, i64), modifiers: Modifiers, depth: u8) {
    let activator = activator(hosted, target);
    let toggled = activator.is_some_and(|node| toggle_checkable(hosted, node));
    let proceed = hosted.fire(&mouse_event(
        "click",
        target,
        at,
        PointerButton::Primary,
        modifiers,
    ));
    if !proceed {
        if toggled && let Some(node) = activator {
            toggle_checkable(hosted, node);
        }
        return;
    }
    if let Some(node) = activator {
        default_action(hosted, node, toggled, depth);
    }
}

/// Check or uncheck a checkbox or radio button; returns whether it changed.
fn toggle_checkable(hosted: &Hosted, node: NodeId) -> bool {
    let mut page = hosted.page.borrow_mut();
    if !controls::is_checkable(&*page, node) || controls::is_disabled(&*page, node) {
        return false;
    }
    let checked = page.attribute(node, "checked").is_some();
    if controls::input_type(&*page, node) == "radio" {
        if checked {
            return false;
        }
        // Uncheck the rest of the group.
        if let Some(name) = page.attribute(node, "name") {
            let form = controls::owner_form(&*page, node);
            let document = page.document();
            let group: Vec<NodeId> = page
                .query_selector_all_in(document, "input")
                .unwrap_or_default()
                .into_iter()
                .filter(|&other| {
                    other != node
                        && controls::input_type(&*page, other) == "radio"
                        && page.attribute(other, "name").as_deref() == Some(name.as_str())
                        && controls::owner_form(&*page, other) == form
                })
                .collect();
            for other in group {
                let _ = page.remove_attribute(other, "checked");
            }
        }
        return page.set_attribute(node, "checked", "").is_ok();
    }
    if checked {
        page.remove_attribute(node, "checked").is_ok()
    } else {
        page.set_attribute(node, "checked", "").is_ok()
    }
}

fn fire_plain(
    hosted: &mut Hosted,
    kind: &str,
    target: NodeId,
    bubbles: bool,
    cancelable: bool,
) -> bool {
    hosted.fire(&DomEvent::plain(kind, target, bubbles, cancelable))
}

fn input_event(
    hosted: &mut Hosted,
    kind: &str,
    target: NodeId,
    data: Option<String>,
    input_type: &str,
) -> bool {
    hosted.fire(&DomEvent {
        kind: kind.to_string(),
        target,
        bubbles: true,
        cancelable: kind == "beforeinput",
        detail: EventDetail::Input {
            data,
            input_type: input_type.to_string(),
        },
    })
}

/// Fire `submit` on `form`; unless cancelled, report the submission.
fn submit(hosted: &mut Hosted, form: NodeId, submitter: Option<NodeId>) {
    if fire_plain(hosted, "submit", form, true, true) {
        if controls::submits_to_dialog(&*hosted.page.borrow(), form, submitter) {
            top_layer::submit(hosted, form, submitter);
            return;
        }
        let activation =
            controls::submission(&*hosted.page.borrow(), &hosted.assets, form, submitter);
        match activation {
            Some(activation) => hosted.activations.push(activation),
            None => hosted.log(
                ConsoleLevel::Error,
                "refused to submit a form: its action violates the page's Content Security \
                 Policy (form-action)"
                    .to_string(),
            ),
        }
    }
}

/// An element's activation behavior after an uncancelled click.
/// A link's default action: a link to another browsing context (`target`) asks the host for
/// one; other links are reported for the host to follow (a fragment scrolls its target in).
/// A key at the focused element, in its frame's document when it is in one.
fn focused_key(hosted: &mut Hosted, name: &str, modifiers: Modifiers) {
    match hosted
        .focus
        .map(NodeId::frame)
        .filter(|&f| f != FrameId::TOP)
    {
        Some(frame) => {
            in_frame(hosted, frame, |hosted| key(hosted, name, modifiers));
        }
        None => key(hosted, name, modifiers),
    }
}

/// Typed text at the focused element, in its frame's document when it is in one.
fn focused_text(hosted: &mut Hosted, text: &str) {
    match hosted.focus {
        Some(node) if node.frame() != FrameId::TOP => {
            in_frame(hosted, node.frame(), |hosted| {
                edit(hosted, node.local(), Some(text));
            });
        }
        Some(node) => {
            edit(hosted, node, Some(text));
        }
        None => {}
    }
}

/// The page of frame `frame` among `page`'s frames and theirs.
fn frame_page(page: &SharedPage, frame: FrameId) -> Option<SharedPage> {
    let frames = page.borrow().frames();
    for (_, sub) in frames {
        if sub.id == frame {
            return Some(sub.page);
        }
        if let Some(found) = frame_page(&sub.page, frame) {
            return Some(found);
        }
    }
    None
}

/// Handle input in the document of `frame` with `body`: the frame's page stands in for the
/// page, node ids are the frame document's own, and events fired go to the frame
/// ([`Hosted::fire`]). The page's pointer, hover and focus state stays its own outside the
/// frame; what `body` changes in the frame is kept, namespaced by the frame. `None` when the
/// page has no such frame.
fn in_frame<R>(
    hosted: &mut Hosted,
    frame: FrameId,
    body: impl FnOnce(&mut Hosted) -> R,
) -> Option<R> {
    let page = frame_page(&hosted.page, frame)?;
    let localize = |node: Option<NodeId>| node.filter(|n| n.frame() == frame).map(NodeId::local);
    let tag = |node: Option<NodeId>| node.map(|n| n.in_frame(frame));
    let (focus, pressed, hovered) = (hosted.focus, hosted.pressed, hosted.hovered);
    let dragging = hosted.dragging.clone();
    let saved_page = std::mem::replace(&mut hosted.page, page);
    let saved_scope = hosted.frame_scope.replace(frame);
    let saved_snapshot = hosted.snapshot.take();
    hosted.focus = localize(focus);
    hosted.pressed = localize(pressed);
    hosted.hovered = localize(hovered);
    hosted.dragging = dragging
        .clone()
        .filter(|(node, _)| node.frame() == frame)
        .map(|(node, value)| (node.local(), value));
    let result = body(hosted);
    // A state the frame changed is the frame's; one it left alone stays as it was.
    let merge = |before: Option<NodeId>, inside: Option<NodeId>| {
        if inside == localize(before) {
            before
        } else {
            tag(inside).or_else(|| before.filter(|n| n.frame() != frame))
        }
    };
    let focus_inside = hosted.focus;
    hosted.focus = merge(focus, focus_inside);
    hosted.pressed = merge(pressed, hosted.pressed);
    hosted.hovered = merge(hovered, hosted.hovered);
    hosted.dragging = match hosted.dragging.take() {
        Some((node, value)) => Some((node.in_frame(frame), value)),
        None => dragging.filter(|(node, _)| node.frame() != frame),
    };
    hosted.page = saved_page;
    hosted.frame_scope = saved_scope;
    hosted.snapshot = saved_snapshot;
    Some(result)
}

/// A link's URL: resolved against the document base (a frame document's own in a frame
/// scope).
fn link_url(hosted: &Hosted, href: &str) -> String {
    if hosted.frame_scope.is_some() {
        let base = hosted.page.borrow().base_url().to_string();
        if let Ok(base) = bmux_web_fetch::Url::parse(&base)
            && let Ok(url) = bmux_web_fetch::Url::parse_with_base(href, Some(&base))
        {
            return url.as_str().to_string();
        }
    }
    hosted.assets.resolve_href(href)
}

fn follow_link(hosted: &mut Hosted, node: NodeId) {
    let (href, target, rel) = {
        let page = hosted.page.borrow();
        (
            page.attribute(node, "href"),
            page.attribute(node, "target"),
            page.attribute(node, "rel"),
        )
    };
    let Some(href) = href else {
        return;
    };
    let target = target.map_or_default(|t| t.trim().to_string());
    if !matches!(
        target.to_ascii_lowercase().as_str(),
        "" | "_self" | "_parent" | "_top"
    ) {
        // Another browsing context: a new tab (the host decides).
        let rel = rel.unwrap_or_default().to_ascii_lowercase();
        let noopener = target.eq_ignore_ascii_case("_blank")
            && !rel.split_ascii_whitespace().any(|r| r == "opener")
            || rel
                .split_ascii_whitespace()
                .any(|r| r == "noopener" || r == "noreferrer");
        let href = link_url(hosted, &href);
        // With an opener, the page keeps a window for the new context.
        let handle = if noopener {
            0
        } else {
            hosted
                .script(|engine| engine.link_window(&href))
                .unwrap_or(0)
        };
        hosted.activations.push(Activation::OpenWindow {
            href,
            target,
            noopener,
            handle,
        });
        return;
    }
    if let Some(frame) = hosted.frame_scope
        && !target.eq_ignore_ascii_case("_top")
        && !target.eq_ignore_ascii_case("_parent")
    {
        // A link in a frame document navigates the frame (a fragment only scrolls it).
        set_focus(hosted, Some(node));
        if let Some(fragment) = href.strip_prefix('#') {
            if let Some(target) = fragment_target(hosted, fragment) {
                reveal_node(hosted, target, ScrollAlign::Start);
            }
        } else {
            let url = link_url(hosted, &href);
            let _ = hosted.script(|engine| engine.navigate_frame(frame, &url));
        }
        return;
    }
    hosted.activations.push(Activation::Link {
        node,
        href: link_url(hosted, &href),
    });
    set_focus(hosted, Some(node));
    // A fragment link scrolls its target into view (the host still decides about the
    // navigation itself).
    if let Some(target) = same_document_fragment(hosted, &href)
        .and_then(|fragment| fragment_target(hosted, &fragment))
    {
        reveal_node(hosted, target, ScrollAlign::Start);
    }
}

/// Closes the other open `<details>` with the name of `details`, which opened.
fn close_group(hosted: &mut Hosted, details: NodeId) {
    let others = {
        let page = hosted.page.borrow();
        let name = (page.attribute(details, "name")).filter(|name| !name.is_empty());
        let open = (name.is_some()).then(|| page.query_selector_all("details[open]"));
        let mut others = open.and_then(Result::ok).unwrap_or_default();
        others.retain(|&other| other != details && page.attribute(other, "name") == name);
        others
    };
    for other in others {
        let closed = hosted.page.borrow_mut().remove_attribute(other, "open");
        if closed.is_ok() {
            let activation = Activation::Toggled {
                node: other,
                open: false,
            };
            hosted.activations.push(activation);
            top_layer::toggled(hosted, other, false);
        }
    }
}

fn default_action(hosted: &mut Hosted, node: NodeId, toggled: bool, depth: u8) {
    if depth > 4 {
        return;
    }
    let (tag, disabled) = {
        let page = hosted.page.borrow();
        (page.tag_name(node), controls::is_disabled(&*page, node))
    };
    if disabled {
        return;
    }
    match tag.as_deref() {
        Some("a") => follow_link(hosted, node),
        Some("summary") => {
            let details = hosted.page.borrow().parent(node);
            if let Some(details) = details {
                let open = hosted.page.borrow().attribute(details, "open").is_none();
                let changed = {
                    let mut page = hosted.page.borrow_mut();
                    if open {
                        page.set_attribute(details, "open", "")
                    } else {
                        page.remove_attribute(details, "open")
                    }
                };
                set_focus(hosted, Some(node));
                if changed.is_ok() {
                    hosted.activations.push(Activation::Toggled {
                        node: details,
                        open,
                    });
                    top_layer::toggled(hosted, details, open);
                    if open {
                        close_group(hosted, details);
                    }
                }
            }
        }
        Some("label") => {
            let control = {
                let page = hosted.page.borrow();
                page.attribute(node, "for")
                    .and_then(|id| page.element_by_id(&id))
                    .or_else(|| {
                        page.query_selector_all_in(node, "input, select, textarea, button")
                            .ok()
                            .and_then(|found| found.first().copied())
                    })
            };
            if let Some(control) = control.filter(|&control| control != node) {
                let at = center_px(hosted, control);
                click(hosted, control, at, Modifiers::default(), depth + 1);
            }
        }
        Some("input" | "button") => {
            set_focus(hosted, Some(node));
            let (checkable, submitter, form) = {
                let page = hosted.page.borrow();
                (
                    controls::is_checkable(&*page, node),
                    controls::is_submitter(&*page, node),
                    controls::owner_form(&*page, node),
                )
            };
            if checkable && toggled {
                input_event(hosted, "input", node, None, "");
                fire_plain(hosted, "change", node, true, false);
            } else if submitter && let Some(form) = form {
                submit(hosted, form, Some(node));
            } else {
                top_layer::button(hosted, node);
            }
        }
        Some("select" | "textarea") => set_focus(hosted, Some(node)),
        _ => {}
    }
}

/// Insert `text` at the end of the focused text control (or delete its last
/// grapheme when `text` is `None`), with `beforeinput` and `input` events.
fn edit(hosted: &mut Hosted, node: NodeId, text: Option<&str>) -> bool {
    let editable = {
        let page = hosted.page.borrow();
        controls::is_text_control(&*page, node)
            && !controls::is_disabled(&*page, node)
            && page.attribute(node, "readonly").is_none()
    };
    if !editable {
        return false;
    }
    let input_type = if text.is_some() {
        "insertText"
    } else {
        "deleteContentBackward"
    };
    let data = text.map(ToString::to_string);
    if !input_event(hosted, "beforeinput", node, data.clone(), input_type) {
        return true;
    }
    {
        let mut page = hosted.page.borrow_mut();
        let mut value = controls::value(&*page, node);
        match text {
            Some(text) => {
                let single_line = page.tag_name(node).as_deref() == Some("input");
                if single_line {
                    value.push_str(&text.replace(['\r', '\n'], ""));
                } else {
                    value.push_str(text);
                }
            }
            None => {
                if let Some(last) = bmux_cell_geometry::graphemes(&value).last() {
                    let keep = value.len() - last.len();
                    value.truncate(keep);
                }
            }
        }
        let _ = page.set_attribute(node, "value", &value);
    }
    input_event(hosted, "input", node, data, input_type);
    true
}

/// Move a `<select>`'s choice by `step` options, firing `input` and
/// `change`.
fn step_select(hosted: &mut Hosted, select: NodeId, step: isize) {
    let changed = {
        let mut page = hosted.page.borrow_mut();
        let options = controls::options(&*page, select);
        let current = controls::selected_option(&*page, select)
            .and_then(|option| options.iter().position(|&o| o == option))
            .unwrap_or(0);
        let next = current
            .saturating_add_signed(step)
            .min(options.len().saturating_sub(1));
        if next == current || options.is_empty() {
            false
        } else {
            for &option in &options {
                let _ = page.remove_attribute(option, "selected");
            }
            page.set_attribute(options[next], "selected", "").is_ok()
        }
    };
    if changed {
        input_event(hosted, "input", select, None, "");
        fire_plain(hosted, "change", select, true, false);
    }
}

fn is_printable(key: &str, modifiers: Modifiers) -> bool {
    !modifiers.ctrl
        && !modifiers.meta
        && !modifiers.alt
        && bmux_cell_geometry::graphemes(key).count() == 1
        && !key.chars().any(char::is_control)
}

/// The body element: the first `<body>` child of the document element (found without
/// looking at the rest of the document).
fn body_element(page: &dyn crate::seams::Dom) -> Option<NodeId> {
    let document = page.document();
    let root = page
        .children(document)
        .into_iter()
        .find(|&child| page.tag_name(child).is_some())?;
    page.children(root)
        .into_iter()
        .find(|&child| page.tag_name(child).as_deref() == Some("body"))
}

fn key(hosted: &mut Hosted, key: &str, modifiers: Modifiers) {
    let target = hosted
        .focus
        .filter(|&node| hosted.page.borrow().is_connected(node))
        .or_else(|| {
            let page = hosted.page.borrow();
            let document = page.document();
            Some(body_element(&*page).unwrap_or(document))
        });
    let Some(target) = target else {
        return;
    };
    let event = |kind: &str| DomEvent {
        kind: kind.to_string(),
        target,
        bubbles: true,
        cancelable: true,
        detail: EventDetail::Key {
            key: key.to_string(),
            modifiers,
        },
    };
    if hosted.fire(&event("keydown")) {
        let focused = hosted.focus == Some(target);
        let (tag, text_control, select) = {
            let page = hosted.page.borrow();
            (
                page.tag_name(target),
                controls::is_text_control(&*page, target),
                page.tag_name(target).as_deref() == Some("select"),
            )
        };
        if key == "Escape" {
            top_layer::escape(hosted);
        } else if focused && text_control && is_printable(key, modifiers) {
            edit(hosted, target, Some(key));
        } else if focused && text_control && key == "Backspace" {
            edit(hosted, target, None);
        } else if focused && key == "Enter" && tag.as_deref() == Some("textarea") {
            edit(hosted, target, Some("\n"));
        } else if focused && key == "Enter" && text_control {
            // Implicit submission: the form's first submit button submits it.
            let (form, submitter) = {
                let page = hosted.page.borrow();
                let form = controls::owner_form(&*page, target);
                let submitter = form.and_then(|form| {
                    page.query_selector_all_in(form, "button, input")
                        .ok()?
                        .into_iter()
                        .find(|&candidate| controls::is_submitter(&*page, candidate))
                });
                (form, submitter)
            };
            if let Some(form) = form {
                match submitter {
                    Some(button) => {
                        let at = center_px(hosted, button);
                        click(hosted, button, at, Modifiers::default(), 0);
                    }
                    None => submit(hosted, form, None),
                }
            }
        } else if let Some(value) = focused
            .then(|| {
                let page = hosted.page.borrow();
                (controls::is_range(&*page, target) && !controls::is_disabled(&*page, target))
                    .then(|| range_key(&controls::range(&*page, target), key))
                    .flatten()
            })
            .flatten()
        {
            if set_range(hosted, target, value) {
                fire_plain(hosted, "change", target, true, false);
            }
        } else if focused && select && matches!(key, "ArrowDown" | "ArrowRight") {
            step_select(hosted, target, 1);
        } else if focused && select && matches!(key, "ArrowUp" | "ArrowLeft") {
            step_select(hosted, target, -1);
        } else if focused
            && (key == "Enter" || key == " ")
            && activator(hosted, target) == Some(target)
            && !select
        {
            let at = center_px(hosted, target);
            click(hosted, target, at, modifiers, 0);
        }
    }
    hosted.fire(&event("keyup"));
}

/// Set a range input's value (sanitized to its bounds and step), firing `input`
/// when it changed. Returns whether it changed.
fn set_range(hosted: &mut Hosted, node: NodeId, value: f64) -> bool {
    let changed = {
        let mut page = hosted.page.borrow_mut();
        let range = controls::range(&*page, node);
        let value = range.sanitize(value);
        #[allow(clippy::float_cmp)]
        // Both values come from the same sanitizing arithmetic.
        let same = value == range.value && page.attribute(node, "value").is_some();
        !same
            && page
                .set_attribute(node, "value", &controls::format_number(value))
                .is_ok()
    };
    if changed {
        input_event(hosted, "input", node, None, "");
    }
    changed
}

/// Move a dragged range input's thumb to the pointer's column on the track the
/// latest layout painted (the element's box when no track was painted).
fn drag_range(hosted: &mut Hosted, node: NodeId, point: CellPoint) {
    let track = fresh_snapshot(hosted)
        .as_deref()
        .and_then(|snapshot| snapshot.runs.iter().find(|run| run.node == node))
        .map(|run| (run.origin.col, run.rect().width))
        .or_else(|| {
            hosted
                .page
                .borrow()
                .node_rect(node)
                .map(|rect| (rect.col, rect.width))
        });
    let Some((start, width)) = track else {
        return;
    };
    let range = controls::range(&*hosted.page.borrow(), node);
    let col = point.col.saturating_sub(start);
    set_range(hosted, node, controls::range_value_at(&range, col, width));
}

/// Finish a range drag: `change` fires when the value differs from the press.
fn end_range_drag(hosted: &mut Hosted) {
    if let Some((node, before)) = hosted.dragging.take()
        && controls::value(&*hosted.page.borrow(), node) != before
    {
        fire_plain(hosted, "change", node, true, false);
    }
}

/// Track the element under the pointer: `mouseout`/`pointerout` leave the old
/// one and `mouseover`/`pointerover` reach the new one (both bubble), with
/// `mouseleave`/`mouseenter` on the elements themselves.
fn hover(hosted: &mut Hosted, target: Option<NodeId>, at: (i64, i64), modifiers: Modifiers) {
    if hosted.hovered == target {
        return;
    }
    let button = PointerButton::Primary;
    let previous = hosted
        .hovered
        .take()
        .filter(|&previous| hosted.page.borrow().is_connected(previous));
    if let Some(previous) = previous {
        hosted.fire(&mouse_event("pointerout", previous, at, button, modifiers));
        hosted.fire(&mouse_event("mouseout", previous, at, button, modifiers));
        let mut leave = mouse_event("mouseleave", previous, at, button, modifiers);
        leave.bubbles = false;
        hosted.fire(&leave);
    }
    hosted.hovered = target;
    hosted.page.borrow_mut().hover_changed(target);
    if let Some(target) = target {
        hosted.fire(&mouse_event("pointerover", target, at, button, modifiers));
        hosted.fire(&mouse_event("mouseover", target, at, button, modifiers));
        let mut enter = mouse_event("mouseenter", target, at, button, modifiers);
        enter.bubbles = false;
        hosted.fire(&enter);
    }
}

/// A wheel turn over `point`: `wheel` fires at the element there; unless a listener
/// cancels it, the scroll containers around it scroll. Returns what no container took.
fn wheel(
    hosted: &mut Hosted,
    point: CellPoint,
    (cols, rows): (i32, i32),
    modifiers: Modifiers,
) -> Option<ScrollRequest> {
    let viewport = hosted.viewport();
    let at = point_px(viewport, point);
    let delta = ScrollRequest {
        delta_cols: cols,
        delta_rows: rows,
        granularity: ScrollGranularity::Line,
    };
    let Some(target) = target_at(hosted, point) else {
        return unconsumed(delta, (false, false));
    };
    let proceed = hosted.fire(&DomEvent {
        kind: "wheel".to_string(),
        target,
        bubbles: true,
        cancelable: true,
        detail: EventDetail::Wheel {
            client_x: at.0,
            client_y: at.1,
            delta_x: i64::from(cols) * i64::from(viewport.cell_px.width),
            delta_y: i64::from(rows) * i64::from(viewport.cell_px.height),
            modifiers,
        },
    });
    if !proceed {
        // The page handled it: nothing scrolls, the document included.
        return None;
    }
    let chain = scroll_chain(hosted, target);
    let taken = scroll_along(hosted, &chain, delta);
    unconsumed(delta, taken)
}

/// Keyboard-style scrolling ([`InputEvent::Scroll`]). Returns what no container took.
fn keyboard_scroll(
    hosted: &mut Hosted,
    point: Option<CellPoint>,
    delta: ScrollRequest,
) -> Option<ScrollRequest> {
    let start = match point {
        Some(point) => target_at(hosted, point),
        None => hosted
            .focus
            .filter(|&node| hosted.page.borrow().is_connected(node)),
    };
    let chain = start.map_or_default(|node| scroll_chain(hosted, node));
    let mut taken = scroll_along(hosted, &chain, delta);
    if point.is_none() && taken != (true, true) {
        // The main scroller: the document when it overflows the viewport (the host's),
        // else the largest visible scroll container that can move that way.
        let document_scrolls = hosted.snapshot.as_deref().is_some_and(|snapshot| {
            snapshot.viewport.is_some_and(|viewport| {
                snapshot.rows > u32::from(viewport.rows) || snapshot.cols > u32::from(viewport.cols)
            })
        });
        if !document_scrolls {
            let cell = cell_px(hosted);
            let ports = hosted.page.borrow().scroll_ports();
            let remaining = ScrollRequest {
                delta_cols: if taken.0 { 0 } else { delta.delta_cols },
                delta_rows: if taken.1 { 0 } else { delta.delta_rows },
                ..delta
            };
            let main = ports
                .into_iter()
                .filter(|port| port.visible)
                .filter(|port| {
                    let (x, y) = port.room(scroll_amount(port, remaining, cell), true);
                    x != 0.0 || y != 0.0
                })
                .max_by(|a, b| (a.rect[2] * a.rect[3]).total_cmp(&(b.rect[2] * b.rect[3])));
            if let Some(main) = main {
                let more = scroll_along(hosted, &[main.node], remaining);
                taken = (taken.0 || more.0, taken.1 || more.1);
            }
        }
    }
    unconsumed(delta, taken)
}

/// The scroll request left after scroll containers took the axes in `taken`.
fn unconsumed(delta: ScrollRequest, taken: (bool, bool)) -> Option<ScrollRequest> {
    let left = ScrollRequest {
        delta_cols: if taken.0 { 0 } else { delta.delta_cols },
        delta_rows: if taken.1 { 0 } else { delta.delta_rows },
        granularity: delta.granularity,
    };
    (left.delta_cols != 0 || left.delta_rows != 0).then_some(left)
}

/// The scroll chain of a node, innermost first: the scroll containers its backend says
/// scroll it, else the node and its DOM ancestors (each tried as a scroll container).
fn scroll_chain(hosted: &Hosted, node: NodeId) -> Vec<NodeId> {
    let page = hosted.page.borrow();
    if let Some(chain) = page.scroll_ancestors(node) {
        return chain;
    }
    let mut chain = Vec::new();
    let mut current = Some(node);
    while let Some(at) = current {
        chain.push(at);
        current = page.parent(at);
    }
    chain
}

/// The cell size in CSS px.
fn cell_px(hosted: &Hosted) -> (f64, f64) {
    let viewport = hosted.viewport();
    (
        f64::from(viewport.cell_px.width.max(1)),
        f64::from(viewport.cell_px.height.max(1)),
    )
}

/// A scroll request in CSS px for one scroll container.
fn scroll_amount(port: &ScrollPort, delta: ScrollRequest, (cw, ch): (f64, f64)) -> (f64, f64) {
    let page = |extent: f64, cell: f64| 2.0f64.mul_add(-cell, extent).max(cell);
    let amount = |units: i32, cell: f64, extent: f64| {
        let units = f64::from(units);
        match delta.granularity {
            ScrollGranularity::Line => units * cell,
            ScrollGranularity::Page => units * page(extent, cell),
            ScrollGranularity::Document => units.signum() * f64::from(u32::MAX),
        }
    };
    (
        amount(delta.delta_cols, cw, port.rect[2]),
        amount(delta.delta_rows, ch, port.rect[3]),
    )
}

/// Scroll along a scroll chain: per axis, the first user-scrollable container that can
/// move that way takes the whole delta (scroll chaining at the edges). Returns which axes
/// were taken; an axis without a delta counts as taken.
fn scroll_along(hosted: &Hosted, chain: &[NodeId], delta: ScrollRequest) -> (bool, bool) {
    let cell = cell_px(hosted);
    let mut taken = (delta.delta_cols == 0, delta.delta_rows == 0);
    for &node in chain {
        if taken == (true, true) {
            break;
        }
        let Some(port) = hosted.page.borrow().scroll_port(node) else {
            continue;
        };
        let (mut dx, mut dy) = port.room(scroll_amount(&port, delta, cell), true);
        if taken.0 {
            dx = 0.0;
        }
        if taken.1 {
            dy = 0.0;
        }
        if dx == 0.0 && dy == 0.0 {
            continue;
        }
        hosted
            .page
            .borrow_mut()
            .set_scroll_offset(node, port.offset.0 + dx, port.offset.1 + dy);
        taken = (taken.0 || dx != 0.0, taken.1 || dy != 0.0);
    }
    taken
}

/// The value a key moves a range input to, if it is a range key.
fn range_key(range: &controls::Range, key: &str) -> Option<f64> {
    let step = range.arrow_step();
    let page = ((range.max - range.min) / 10.0).max(step);
    Some(match key {
        "ArrowRight" | "ArrowUp" => range.value + step,
        "ArrowLeft" | "ArrowDown" => range.value - step,
        "PageUp" => range.value + page,
        "PageDown" => range.value - page,
        "Home" => range.min,
        "End" => range.max,
        _ => return None,
    })
}

fn dispatch(hosted: &mut Hosted, event: &InputEvent) -> DispatchOutcome {
    let focus_before = hosted.focus;
    let mut unconsumed_scroll = None;
    match event {
        InputEvent::Focus { node } => {
            set_focus(hosted, *node);
            if let Some(node) = *node {
                reveal_node(hosted, node, ScrollAlign::Nearest);
            }
        }
        InputEvent::FocusStep { backwards } => {
            if let Some(node) = next_focus(hosted, *backwards) {
                set_focus(hosted, Some(node));
                reveal_node(hosted, node, ScrollAlign::Nearest);
            }
        }
        InputEvent::Click { point } => {
            pointer(
                hosted,
                PointerAction::Down,
                *point,
                PointerButton::Primary,
                Modifiers::default(),
            );
            pointer(
                hosted,
                PointerAction::Up,
                *point,
                PointerButton::Primary,
                Modifiers::default(),
            );
        }
        InputEvent::Pointer {
            action,
            point,
            button,
            modifiers,
        } => pointer(hosted, *action, *point, *button, *modifiers),
        InputEvent::Activate { node } if node.frame() != FrameId::TOP => {
            let local = node.local();
            in_frame(hosted, node.frame(), |hosted| {
                dispatch(hosted, &InputEvent::Activate { node: local });
            });
        }
        InputEvent::Activate { node } => {
            let at = center_px(hosted, *node);
            if activator(hosted, *node).is_none() && focus_target(hosted, *node).is_some() {
                set_focus(hosted, focus_target(hosted, *node));
            }
            click(hosted, *node, at, Modifiers::default(), 0);
        }
        InputEvent::Wheel {
            point,
            delta_cols,
            delta_rows,
            modifiers,
        } => unconsumed_scroll = wheel(hosted, *point, (*delta_cols, *delta_rows), *modifiers),
        InputEvent::Scroll {
            point,
            delta_cols,
            delta_rows,
            granularity,
        } => {
            unconsumed_scroll = keyboard_scroll(
                hosted,
                *point,
                ScrollRequest {
                    delta_cols: *delta_cols,
                    delta_rows: *delta_rows,
                    granularity: *granularity,
                },
            );
        }
        InputEvent::Key {
            key: name,
            modifiers,
        } => focused_key(hosted, name, *modifiers),
        InputEvent::Text { text } => focused_text(hosted, text),
    }
    process_requests(hosted);
    let mut dirty = script_dirty(hosted);
    if hosted.focus != focus_before {
        dirty = dirty.union(Dirty::PAINT);
    }
    DispatchOutcome {
        activations: std::mem::take(&mut hosted.activations),
        focus: hosted.focus,
        dirty,
        unconsumed_scroll,
        reveal: take_reveal(hosted),
    }
}

/// The element under a document cell: the deepest laid-out element, or the
/// link painted there.
fn target_at(hosted: &mut Hosted, point: CellPoint) -> Option<NodeId> {
    if hosted.frame_scope.is_some() {
        // A frame document: its page's own latest layout (the page laid it out for the frame).
        return hosted.page.borrow().hit_test(point);
    }
    let snapshot = fresh_snapshot(hosted);
    let hit = snapshot
        .as_deref()
        .map_or_default(|snapshot| snapshot::hit_test(snapshot, point));
    let link = hit.link.and_then(|link| {
        snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.links.get(link as usize))
            .map(|region| region.node)
    });
    let page = hosted.page.borrow();
    page.hit_test(point)
        .or_else(|| hit.node.or(link).filter(|&node| page.takes_pointer(node)))
}

fn pointer(
    hosted: &mut Hosted,
    action: PointerAction,
    point: CellPoint,
    button: PointerButton,
    modifiers: Modifiers,
) {
    let viewport = hosted.viewport();
    let at = point_px(viewport, point);
    // A dragged range follows the pointer wherever it goes until the release.
    if let Some((range, _)) = hosted.dragging.clone()
        && action != PointerAction::Down
    {
        drag_range(hosted, range, point);
        if action == PointerAction::Up {
            end_range_drag(hosted);
        }
    }
    // A press, release or move over a frame's document is the frame's input.
    let frame_hit = if hosted.dragging.is_none() {
        hosted.page.borrow().frame_at(point)
    } else {
        None
    };
    if let Some(hit) = frame_hit {
        let frame = hit.frame;
        let local = hit.point;
        in_frame(hosted, frame, |hosted| {
            pointer(hosted, action, local, button, modifiers);
        });
        return;
    }
    let target = target_at(hosted, point);
    if action == PointerAction::Move {
        hover(hosted, target, at, modifiers);
    }
    let Some(target) = target else {
        if action == PointerAction::Down {
            set_focus(hosted, None);
        }
        if action == PointerAction::Up {
            hosted.pressed = None;
            top_layer::dismiss(hosted, None, point);
        }
        return;
    };
    match action {
        PointerAction::Move => {
            hosted.fire(&mouse_event("pointermove", target, at, button, modifiers));
            hosted.fire(&mouse_event("mousemove", target, at, button, modifiers));
        }
        PointerAction::Down => {
            hosted.pressed = Some(target);
            hosted.fire(&mouse_event("pointerdown", target, at, button, modifiers));
            let proceed = hosted.fire(&mouse_event("mousedown", target, at, button, modifiers));
            if proceed && button == PointerButton::Primary {
                let focus = focus_target(hosted, target);
                set_focus(hosted, focus);
                if let Some(range) = focus.filter(|&node| {
                    let page = hosted.page.borrow();
                    controls::is_range(&*page, node) && !controls::is_disabled(&*page, node)
                }) {
                    let value = controls::value(&*hosted.page.borrow(), range);
                    hosted.dragging = Some((range, value));
                    drag_range(hosted, range, point);
                }
            }
        }
        PointerAction::Up => {
            hosted.fire(&mouse_event("pointerup", target, at, button, modifiers));
            hosted.fire(&mouse_event("mouseup", target, at, button, modifiers));
            let pressed = hosted.pressed.take();
            if button == PointerButton::Primary && pressed.is_some() {
                if pressed == Some(target) {
                    top_layer::dismiss(hosted, Some(target), point);
                }
                // The click goes to the nearest common ancestor of the press
                // and release targets.
                let common = pressed.and_then(|pressed| {
                    let page = hosted.page.borrow();
                    let mut ancestors = Vec::new();
                    let mut current = Some(pressed);
                    while let Some(at) = current {
                        ancestors.push(at);
                        current = page.parent(at);
                    }
                    let mut current = Some(target);
                    while let Some(at) = current {
                        if ancestors.contains(&at) {
                            return Some(at);
                        }
                        current = page.parent(at);
                    }
                    None
                });
                if let Some(node) = common {
                    click(hosted, node, at, modifiers, 0);
                }
            } else if button == PointerButton::Secondary {
                hosted.fire(&mouse_event("contextmenu", target, at, button, modifiers));
            }
        }
    }
}
