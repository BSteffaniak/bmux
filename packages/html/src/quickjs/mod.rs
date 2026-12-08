//! The `QuickJS` script engine (rquickjs over quickjs-ng).
//!
//! The bindings call only the facade's [`Dom`], [`StyleEngine`] and
//! [`LayoutEngine`] seams (through [`SharedPage`]), so any DOM or layout
//! backend runs the same scripts. Each document gets its own runtime on its
//! own worker thread, with a heap limit, a CPU budget per turn (a script
//! element, a tick's timers and frames, or one event's listeners), and no
//! filesystem, process, or network access beyond what the page policy lets
//! the host's asset resolver answer.

mod bytecode;
mod natives;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::{Context, Ctx, Function, Object, Runtime, Value};

use crate::assets::AssetLoader;
use crate::models::{
    Activation, ConsoleLevel, ConsoleMessage, Dirty, ErrorKind, HtmlError, NodeId, PixelSize,
    RasterImage, ResourceLimits, Viewport,
};
use crate::script::ScriptHooks;
use crate::seams::{
    DomEvent, EventDetail, ScriptEngine, ScriptRequest, SharedPage, script_stopped,
};

const PRELUDE: &str = include_str!("prelude.js");

/// Console messages kept for [`ScriptEngine::take_console`] between drains.
const CONSOLE_KEEP: usize = 1000;
/// Consecutive turns that may exceed the CPU budget before scripts stop.
const OVERRUNS_BEFORE_STOP: u32 = 3;
/// Most failing promise jobs reported after one turn.
const MAX_JOB_FAILURES: usize = 1000;
/// Native stack `QuickJS` may use (the worker thread's stack is larger).
const MAX_STACK_BYTES: usize = 8 * 1024 * 1024;

/// State the natives share with the engine.
pub struct Shared {
    pub page: SharedPage,
    pub assets: AssetLoader,
    pub hooks: ScriptHooks,
    pub limits: ResourceLimits,
    pub viewport: Cell<Viewport>,
    pub console: RefCell<Vec<ConsoleMessage>>,
    pub activations: RefCell<Vec<Activation>>,
    pub requests: RefCell<Vec<ScriptRequest>>,
    pub storage: RefCell<BTreeMap<String, String>>,
    pub images: RefCell<natives::Images>,
    #[cfg(feature = "vello")]
    pub canvases: RefCell<BTreeMap<NodeId, crate::canvas::Canvas2d>>,
    pub canvas_sizes: RefCell<BTreeMap<NodeId, PixelSize>>,
    /// A bound a nested evaluation hit (memory or CPU), for the turn to act on.
    pub fault: RefCell<Option<String>>,
    /// A geometry query laid the changed document out during a turn, so the host's last
    /// layout is stale even though the page no longer needs one.
    pub relaid: Cell<bool>,
}

impl Shared {
    pub fn log(&self, level: ConsoleLevel, text: String) {
        let message = ConsoleMessage { level, text };
        if let Some(sink) = &self.hooks.console {
            sink.message(self.assets.base(), &message);
        }
        let mut console = self.console.borrow_mut();
        if console.len() >= CONSOLE_KEEP {
            console.remove(0);
        }
        console.push(message);
    }
}

/// A `QuickJS` runtime bound to one page.
pub struct QuickJs {
    // Field order: the context is dropped before its runtime.
    context: Context,
    runtime: Runtime,
    shared: Rc<Shared>,
    deadline: Rc<Cell<Option<Instant>>>,
    overruns: u32,
    stopped: Option<String>,
    laid_out: Option<Viewport>,
    painted_revision: u64,
}

impl std::fmt::Debug for QuickJs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuickJs")
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

fn load_error(message: impl std::fmt::Display) -> HtmlError {
    HtmlError::new(ErrorKind::Load, format!("cannot start scripts: {message}"))
}

/// The text of a pending exception.
pub fn exception_text(ctx: &Ctx<'_>, error: &rquickjs::Error) -> String {
    if !matches!(error, rquickjs::Error::Exception) {
        return error.to_string();
    }
    let value = ctx.catch();
    if let Some(object) = value.as_object() {
        let message: String = object.get("message").unwrap_or_default();
        let name: String = object.get("name").unwrap_or_default();
        let stack: String = object.get("stack").unwrap_or_default();
        let head = if name.is_empty() {
            message
        } else {
            format!("{name}: {message}")
        };
        let stack: Vec<&str> = stack.lines().take(8).collect();
        return if stack.is_empty() {
            head
        } else {
            format!("{head}\n{}", stack.join("\n"))
        };
    }
    value_text(&value)
}

/// A thrown value as text.
pub fn value_text(value: &Value<'_>) -> String {
    if let Some(object) = value.as_object() {
        let message: String = object.get("message").unwrap_or_default();
        let name: String = object.get("name").unwrap_or_default();
        if !message.is_empty() || !name.is_empty() {
            return format!("{name}: {message}");
        }
    }
    value
        .as_string()
        .and_then(|text| text.to_string().ok())
        .unwrap_or_else(|| format!("{value:?}"))
}

impl QuickJs {
    /// Start a runtime for `page`, install the web platform prelude, and
    /// load persisted `localStorage`.
    ///
    /// # Errors
    ///
    /// * The runtime cannot be created or the prelude fails to install.
    pub fn new(
        page: SharedPage,
        assets: AssetLoader,
        hooks: ScriptHooks,
    ) -> Result<Self, HtmlError> {
        let limits = assets.policy().limits;
        let runtime = Runtime::new().map_err(load_error)?;
        runtime.set_memory_limit(usize::try_from(limits.script_memory_bytes).unwrap_or(usize::MAX));
        runtime.set_max_stack_size(MAX_STACK_BYTES);
        let deadline: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
        let watched = Rc::clone(&deadline);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            watched
                .get()
                .is_some_and(|deadline| Instant::now() >= deadline)
        })));
        let context = Context::full(&runtime).map_err(load_error)?;
        let storage = hooks
            .storage
            .as_ref()
            .map(|hook| hook.load(assets.base()))
            .unwrap_or_default();
        let shared = Rc::new(Shared {
            page,
            assets,
            hooks,
            limits,
            viewport: Cell::new(Viewport::new(80, 24)),
            console: RefCell::new(Vec::new()),
            activations: RefCell::new(Vec::new()),
            requests: RefCell::new(Vec::new()),
            storage: RefCell::new(storage),
            images: RefCell::new(natives::Images::default()),
            #[cfg(feature = "vello")]
            canvases: RefCell::new(BTreeMap::new()),
            canvas_sizes: RefCell::new(BTreeMap::new()),
            fault: RefCell::new(None),
            relaid: Cell::new(false),
        });
        let engine = Self {
            context,
            runtime,
            shared,
            deadline,
            overruns: 0,
            stopped: None,
            laid_out: None,
            painted_revision: 0,
        };
        engine.context.with(|ctx| -> Result<(), HtmlError> {
            natives::install(&ctx, &engine.shared)
                .map_err(|error| load_error(exception_text(&ctx, &error)))?;
            let mut options = rquickjs::context::EvalOptions::default();
            options.global = true;
            options.strict = false;
            options.filename = Some("bmux:prelude.js".to_string());
            ctx.eval_with_options::<(), _>(PRELUDE, options)
                .map_err(|error| load_error(exception_text(&ctx, &error)))
        })?;
        Ok(engine)
    }

    fn check_running(&self) -> Result<(), HtmlError> {
        self.stopped
            .as_ref()
            .map_or(Ok(()), |reason| Err(script_stopped(reason)))
    }

    fn stop(&mut self, reason: &str) -> HtmlError {
        self.shared
            .log(ConsoleLevel::Error, format!("scripts stopped: {reason}"));
        self.stopped = Some(reason.to_string());
        script_stopped(reason)
    }

    /// Run one turn: `body` under the CPU budget, then pending jobs. An
    /// uncaught exception is reported to the console; exceeding a bound is
    /// reported and, when repeated (or for memory), stops the engine.
    fn turn<R: Default>(
        &mut self,
        body: impl for<'js> FnOnce(&Ctx<'js>) -> rquickjs::Result<R>,
    ) -> Result<R, HtmlError> {
        self.check_running()?;
        let budget = Duration::from_millis(self.shared.limits.script_turn_ms);
        self.deadline.set(Some(Instant::now() + budget));
        let shared = Rc::clone(&self.shared);
        let deadline = Rc::clone(&self.deadline);
        let (result, failures) = self.context.with(|ctx| {
            let mut failures = Vec::new();
            let result = match body(&ctx) {
                Ok(value) => value,
                Err(error) => {
                    failures.push(exception_text(&ctx, &error));
                    R::default()
                }
            };
            // Promise reactions run within the same turn and budget.
            for _ in 0..MAX_JOB_FAILURES {
                match ctx.drain_jobs() {
                    Ok(()) => break,
                    Err(error) => {
                        let text = error.into_value(&ctx).map_or_else(
                            |_| "a promise job failed".to_string(),
                            |value| value_text(&value),
                        );
                        failures.push(text);
                        if deadline.get().is_some_and(|d| Instant::now() >= d) {
                            break;
                        }
                    }
                }
            }
            (result, failures)
        });
        let mut failures = failures;
        failures.extend(shared.fault.borrow_mut().take());
        let overran = self.deadline.get().is_some_and(|d| Instant::now() >= d);
        self.deadline.set(None);
        for text in &failures {
            if text.contains("out of memory") {
                return Err(self.stop(&format!(
                    "the page exceeded its {} byte script memory bound",
                    shared.limits.script_memory_bytes
                )));
            }
        }
        if overran {
            self.overruns += 1;
            shared.log(
                ConsoleLevel::Error,
                format!(
                    "script interrupted: it exceeded the {} ms CPU budget of one turn",
                    shared.limits.script_turn_ms
                ),
            );
            if self.overruns >= OVERRUNS_BEFORE_STOP {
                return Err(self.stop(&format!(
                    "{OVERRUNS_BEFORE_STOP} consecutive turns exceeded the CPU budget"
                )));
            }
        } else {
            self.overruns = 0;
            for text in failures {
                if !text.contains("interrupted") {
                    shared.log(ConsoleLevel::Error, format!("Uncaught {text}"));
                }
            }
        }
        Ok(result)
    }

    fn engine_call<'js>(ctx: &Ctx<'js>, name: &str) -> rquickjs::Result<Function<'js>> {
        let engine: Object<'js> = ctx.globals().get("__bmux")?;
        engine.get(name)
    }

    fn sweep_canvases(&self) {
        let page = self.shared.page.borrow();
        self.shared
            .canvas_sizes
            .borrow_mut()
            .retain(|node, _| page.kind(*node).is_some());
        #[cfg(feature = "vello")]
        self.shared
            .canvases
            .borrow_mut()
            .retain(|node, _| page.kind(*node).is_some());
    }
}

/// Run one script element: its `src` (fetched under the page policy) or its
/// text. Returns whether it ran without an uncaught exception.
pub fn run_script_element(ctx: &Ctx<'_>, shared: &Shared, node: NodeId) -> bool {
    let (src, text, kind) = {
        let page = shared.page.borrow();
        (
            page.attribute(node, "src"),
            page.text_content(node),
            page.attribute(node, "type")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
        )
    };
    if kind == "module" {
        shared.log(
            ConsoleLevel::Warn,
            "module scripts are not supported; the script did not run".to_string(),
        );
        return false;
    }
    let (source, name) = match src {
        Some(src) => {
            let url = shared.assets.resolve_href(&src);
            match shared.assets.fetch(&url) {
                Ok(bytes) => (String::from_utf8_lossy(&bytes).into_owned(), url),
                Err(error) => {
                    shared.log(
                        ConsoleLevel::Error,
                        format!("cannot load script {url}: {}", error.message),
                    );
                    return false;
                }
            }
        }
        None => (text, format!("{}#inline-{}", shared.assets.base(), node.0)),
    };
    match bytecode::eval(ctx, &source, &name) {
        Ok(_) => true,
        Err(error) => {
            let text = exception_text(ctx, &error);
            if text.contains("interrupted") || text.contains("out of memory") {
                // A resource bound: the turn reports it.
                *shared.fault.borrow_mut() = Some(text);
            } else {
                shared.log(ConsoleLevel::Error, format!("Uncaught {text}"));
            }
            false
        }
    }
}

fn detail_object<'js>(ctx: &Ctx<'js>, detail: &EventDetail) -> rquickjs::Result<Value<'js>> {
    let object = Object::new(ctx.clone())?;
    let modifiers = |object: &Object<'js>, m: &crate::models::Modifiers| -> rquickjs::Result<()> {
        object.set("shift", m.shift)?;
        object.set("ctrl", m.ctrl)?;
        object.set("alt", m.alt)?;
        object.set("meta", m.meta)?;
        Ok(())
    };
    match detail {
        EventDetail::Plain => {}
        EventDetail::Mouse {
            client_x,
            client_y,
            button,
            modifiers: m,
        } => {
            object.set("kind", "mouse")?;
            #[allow(clippy::cast_precision_loss)]
            // CSS pixel coordinates of a terminal document, far below 2^52.
            {
                object.set("x", *client_x as f64)?;
                object.set("y", *client_y as f64)?;
            }
            let (index, buttons) = match button {
                crate::models::PointerButton::Primary => (0, 1),
                crate::models::PointerButton::Auxiliary => (1, 4),
                crate::models::PointerButton::Secondary => (2, 2),
            };
            object.set("button", index)?;
            object.set("buttons", buttons)?;
            modifiers(&object, m)?;
        }
        EventDetail::Wheel {
            client_x,
            client_y,
            delta_x,
            delta_y,
            modifiers: m,
        } => {
            object.set("kind", "wheel")?;
            #[allow(clippy::cast_precision_loss)]
            // CSS pixel coordinates and deltas of a terminal document, far below 2^52.
            {
                object.set("x", *client_x as f64)?;
                object.set("y", *client_y as f64)?;
                object.set("dx", *delta_x as f64)?;
                object.set("dy", *delta_y as f64)?;
            }
            modifiers(&object, m)?;
        }
        EventDetail::Key { key, modifiers: m } => {
            object.set("kind", "key")?;
            object.set("key", key.as_str())?;
            object.set("code", natives::key_code(key))?;
            modifiers(&object, m)?;
        }
        EventDetail::Input { data, input_type } => {
            object.set("kind", "input")?;
            object.set("data", data.clone())?;
            object.set("inputType", input_type.as_str())?;
        }
        EventDetail::Focus { related } => {
            object.set("kind", "focus")?;
            object.set("related", related.map_or(-1.0, natives::number))?;
        }
    }
    Ok(object.into_value())
}

impl ScriptEngine for QuickJs {
    fn run_document_scripts(&mut self) -> Result<Dirty, HtmlError> {
        self.check_running()?;
        let scripts = {
            let page = self.shared.page.borrow();
            let document = page.document();
            page.query_selector_all_in(document, "script")
                .unwrap_or_default()
        };
        for node in scripts {
            let shared = Rc::clone(&self.shared);
            self.turn(|ctx| {
                let engine: Object<'_> = ctx.globals().get("__bmux")?;
                engine
                    .get::<_, Function<'_>>("markRun")?
                    .call::<_, ()>((natives::number(node),))?;
                engine
                    .get::<_, Function<'_>>("setCurrentScript")?
                    .call::<_, ()>((natives::number(node),))?;
                run_script_element(ctx, &shared, node);
                engine
                    .get::<_, Function<'_>>("setCurrentScript")?
                    .call::<_, ()>((-1.0,))?;
                Ok(())
            })?;
        }
        self.turn(|ctx| Self::engine_call(ctx, "loaded")?.call::<_, ()>(()))?;
        Ok(Dirty::LAYOUT)
    }

    fn evaluate(&mut self, source: &str) -> Result<String, HtmlError> {
        self.check_running()?;
        let error = Rc::new(RefCell::new(None));
        let failed = Rc::clone(&error);
        let source = source.to_string();
        let text = self.turn(
            move |ctx| match bytecode::eval(ctx, &source, "bmux:evaluate") {
                Ok(value) => Ok(natives::display(&value)),
                Err(e) => {
                    *failed.borrow_mut() = Some(exception_text(ctx, &e));
                    Ok(String::new())
                }
            },
        )?;
        if let Some(message) = error.borrow_mut().take() {
            return Err(HtmlError::new(ErrorKind::Load, message));
        }
        Ok(text)
    }

    fn tick(&mut self, now: Duration) -> Result<Dirty, HtmlError> {
        self.check_running()?;
        #[allow(clippy::cast_precision_loss)]
        // Milliseconds of document time, far below 2^52.
        let ms = now.as_secs_f64() * 1000.0;
        let before = self.canvas_revision();
        self.turn(|ctx| Self::engine_call(ctx, "tick")?.call::<_, ()>((ms,)))?;
        Ok(self.dirty_since(before))
    }

    fn dispatch_event(&mut self, event: &DomEvent) -> Result<bool, HtmlError> {
        self.check_running()?;
        let event = event.clone();
        let result = self.turn(move |ctx| {
            let detail = detail_object(ctx, &event.detail)?;
            Self::engine_call(ctx, "dispatch")?
                .call::<_, bool>((
                    event.kind.as_str(),
                    natives::number(event.target),
                    event.bubbles,
                    event.cancelable,
                    detail,
                ))
                .map(Some)
        })?;
        Ok(result.unwrap_or(true))
    }

    fn laid_out(&mut self, viewport: Viewport) -> Result<Dirty, HtmlError> {
        self.check_running()?;
        let resized = self.laid_out.is_some_and(|last| last != viewport);
        self.laid_out = Some(viewport);
        self.shared.viewport.set(viewport);
        let before = self.canvas_revision();
        self.turn(|ctx| Self::engine_call(ctx, "laidOut")?.call::<_, ()>((resized,)))?;
        Ok(self.dirty_since(before))
    }

    fn canvas_size(&self, node: NodeId) -> Option<PixelSize> {
        self.shared.canvas_sizes.borrow().get(&node).copied()
    }

    fn canvas_pixels(&mut self, node: NodeId) -> Option<RasterImage> {
        #[cfg(feature = "vello")]
        {
            self.shared
                .canvases
                .borrow_mut()
                .get_mut(&node)
                .and_then(|canvas| canvas.image().ok())
        }
        #[cfg(not(feature = "vello"))]
        {
            let _ = node;
            None
        }
    }

    fn take_activations(&mut self) -> Vec<Activation> {
        std::mem::take(&mut *self.shared.activations.borrow_mut())
    }

    fn take_requests(&mut self) -> Vec<ScriptRequest> {
        std::mem::take(&mut *self.shared.requests.borrow_mut())
    }

    fn take_console(&mut self) -> Vec<ConsoleMessage> {
        std::mem::take(&mut *self.shared.console.borrow_mut())
    }

    fn take_relaid(&mut self) -> bool {
        self.shared.relaid.replace(false)
    }

    fn take_painted(&mut self) -> bool {
        let revision = self.canvas_revision();
        let painted = self.pending_paint() || revision != self.painted_revision;
        self.painted_revision = revision;
        painted
    }

    fn next_wake(&self) -> Option<Duration> {
        if self.stopped.is_some() {
            return None;
        }
        let ms = self
            .context
            .with(|ctx| {
                Self::engine_call(&ctx, "nextWake")
                    .and_then(|f| f.call::<_, f64>(()))
                    .ok()
            })
            .unwrap_or(-1.0);
        (ms >= 0.0 && ms.is_finite()).then(|| Duration::from_secs_f64(ms / 1000.0))
    }

    fn collect_garbage(&mut self) {
        // Finalizers run as jobs; a few rounds release chains of wrappers.
        for _ in 0..4 {
            self.runtime.run_gc();
            let _ = self.turn(|_| Ok(()));
        }
        self.sweep_canvases();
    }
}

impl QuickJs {
    #[cfg(feature = "vello")]
    fn canvas_revision(&self) -> u64 {
        self.shared
            .canvases
            .borrow()
            .values()
            .map(crate::canvas::Canvas2d::revision)
            .sum::<u64>()
            + self.shared.canvases.borrow().len() as u64
    }

    #[cfg(not(feature = "vello"))]
    #[allow(clippy::unused_self)]
    const fn canvas_revision(&self) -> u64 {
        0
    }

    /// What changed in a turn: layout when the DOM changed, paint when a
    /// canvas was drawn on.
    fn dirty_since(&self, canvas_revision: u64) -> Dirty {
        let layout = self.shared.page.borrow().needs_layout() | self.shared.relaid.replace(false);
        let painted = self.pending_paint() || self.canvas_revision() != canvas_revision;
        match (layout, painted) {
            (true, _) => Dirty::LAYOUT,
            (false, true) => Dirty::PAINT,
            (false, false) => Dirty::CLEAN,
        }
    }

    #[cfg(feature = "vello")]
    fn pending_paint(&self) -> bool {
        self.shared
            .canvases
            .borrow()
            .values()
            .any(crate::canvas::Canvas2d::has_pending)
    }

    #[cfg(not(feature = "vello"))]
    #[allow(clippy::unused_self)]
    const fn pending_paint(&self) -> bool {
        false
    }
}
