//! A web platform instance: the prelude and natives installed in one engine
//! heap, and the turns the host drives it with (scripts, events, timers and
//! frames, layout notifications), each under the page's CPU and memory
//! bounds.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use bmux_html_models::{
    ConsoleLevel, DomEvent, EventDetail, Modifiers, NodeId, PointerButton, ResourceLimits,
};

use crate::host::WebHost;
use crate::natives::{self, number};
use crate::runtime::{EngineLimits, JsEngine, JsError, JsResult, JsRuntime, ValueKind};

const PRELUDE: &str = include_str!("prelude.js");

/// Consecutive turns that may exceed the CPU budget before scripts stop.
const OVERRUNS_BEFORE_STOP: u32 = 3;
/// Native stack the engine may use (the host's worker thread stack is larger).
const MAX_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Scripts stopped running; the reason was logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped(pub String);

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "scripts stopped: {}", self.0)
    }
}

impl std::error::Error for Stopped {}

/// State the natives share with the platform.
pub struct State {
    /// The hosting document.
    pub host: Rc<dyn WebHost>,
    /// A bound a nested evaluation hit (memory or CPU), for the turn to act
    /// on.
    pub fault: RefCell<Option<String>>,
}

impl State {
    fn report(&self, text: String) {
        if is_bound(&text) {
            // A resource bound: the turn reports it.
            *self.fault.borrow_mut() = Some(text);
        } else {
            self.host
                .log(ConsoleLevel::Error, format!("Uncaught {text}"));
        }
    }
}

fn is_bound(text: &str) -> bool {
    text.contains("interrupted") || text.contains("out of memory")
}

/// The text of a failed operation: a pending exception's name, message and
/// the top of its stack.
pub fn exception_text<'js, R: JsRuntime<'js>>(rt: &R, error: JsError) -> String {
    if let JsError::Message(message) = error {
        return message;
    }
    let value = rt.catch(error);
    if is_object(rt, &value) {
        let field = |name: &str| {
            rt.get(&value, name)
                .ok()
                .filter(|v| !matches!(rt.kind(v), ValueKind::Undefined | ValueKind::Null))
                .and_then(|v| rt.to_string(&v).ok())
                .unwrap_or_default()
        };
        let (message, name, stack) = (field("message"), field("name"), field("stack"));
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
    value_text(rt, &value)
}

fn is_object<'js, R: JsRuntime<'js>>(rt: &R, value: &R::Value) -> bool {
    matches!(
        rt.kind(value),
        ValueKind::Object | ValueKind::Array | ValueKind::Function
    )
}

/// A thrown value as text (`name: message` for errors).
pub fn value_text<'js, R: JsRuntime<'js>>(rt: &R, value: &R::Value) -> String {
    if is_object(rt, value) {
        let field = |name: &str| {
            rt.get(value, name)
                .ok()
                .filter(|v| rt.kind(v) == ValueKind::String)
                .and_then(|v| rt.to_string(&v).ok())
                .unwrap_or_default()
        };
        let (message, name) = (field("message"), field("name"));
        if !message.is_empty() || !name.is_empty() {
            return format!("{name}: {message}");
        }
    }
    if rt.kind(value) == ValueKind::String {
        return rt.to_string(value).unwrap_or_default();
    }
    rt.json_stringify(value)
        .ok()
        .flatten()
        .or_else(|| rt.to_string(value).ok())
        .unwrap_or_default()
}

/// A completion value as text.
pub fn display<'js, R: JsRuntime<'js>>(rt: &R, value: &R::Value) -> String {
    match rt.kind(value) {
        ValueKind::String => rt.to_string(value).unwrap_or_default(),
        ValueKind::Undefined => "undefined".to_string(),
        ValueKind::Null => "null".to_string(),
        ValueKind::Boolean => rt.to_bool(value).to_string(),
        ValueKind::Number => {
            let number = rt.to_number(value).unwrap_or(f64::NAN);
            if number.fract() == 0.0 && number.abs() < 1e15 {
                format!("{number:.0}")
            } else {
                number.to_string()
            }
        }
        _ => rt
            .json_stringify(value)
            .ok()
            .flatten()
            .or_else(|| rt.to_string(value).ok())
            .unwrap_or_default(),
    }
}

/// Run one script element: its `src` (fetched under the page policy) or its
/// text. Returns whether it ran without an uncaught exception.
pub fn run_script_element<'js, R: JsRuntime<'js>>(rt: &R, state: &State, node: NodeId) -> bool {
    let host = &state.host;
    let src = host.attribute(node, "src");
    let kind = host
        .attribute(node, "type")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if kind == "module" {
        host.log(
            ConsoleLevel::Warn,
            "module scripts are not supported; the script did not run".to_string(),
        );
        return false;
    }
    let (source, name) = match src {
        Some(src) => {
            let url = host.resolve(&src);
            match host.fetch(&url) {
                Ok(bytes) => (String::from_utf8_lossy(&bytes).into_owned(), url),
                Err(message) => {
                    host.log(
                        ConsoleLevel::Error,
                        format!("cannot load script {url}: {message}"),
                    );
                    return false;
                }
            }
        }
        None => (
            host.text_content(node),
            format!("{}#inline-{}", host.base_url(), node.0),
        ),
    };
    match rt.eval_script(&source, &name) {
        Ok(_) => true,
        Err(error) => {
            state.report(exception_text(rt, error));
            false
        }
    }
}

fn detail_object<'js, R: JsRuntime<'js>>(rt: &R, detail: &EventDetail) -> JsResult<R::Value> {
    let object = rt.new_object()?;
    let set_modifiers = |m: &Modifiers| -> JsResult<()> {
        rt.set(&object, "shift", rt.boolean(m.shift))?;
        rt.set(&object, "ctrl", rt.boolean(m.ctrl))?;
        rt.set(&object, "alt", rt.boolean(m.alt))?;
        rt.set(&object, "meta", rt.boolean(m.meta))
    };
    #[allow(clippy::cast_precision_loss)]
    // CSS pixel coordinates and deltas of a terminal document, far below 2^52.
    let px = |v: i64| rt.number(v as f64);
    match detail {
        EventDetail::Plain => {}
        EventDetail::Mouse {
            client_x,
            client_y,
            button,
            modifiers,
        } => {
            rt.set(&object, "kind", rt.string("mouse")?)?;
            rt.set(&object, "x", px(*client_x))?;
            rt.set(&object, "y", px(*client_y))?;
            let (index, buttons) = match button {
                PointerButton::Primary => (0.0, 1.0),
                PointerButton::Auxiliary => (1.0, 4.0),
                PointerButton::Secondary => (2.0, 2.0),
            };
            rt.set(&object, "button", rt.number(index))?;
            rt.set(&object, "buttons", rt.number(buttons))?;
            set_modifiers(modifiers)?;
        }
        EventDetail::Wheel {
            client_x,
            client_y,
            delta_x,
            delta_y,
            modifiers,
        } => {
            rt.set(&object, "kind", rt.string("wheel")?)?;
            rt.set(&object, "x", px(*client_x))?;
            rt.set(&object, "y", px(*client_y))?;
            rt.set(&object, "dx", px(*delta_x))?;
            rt.set(&object, "dy", px(*delta_y))?;
            set_modifiers(modifiers)?;
        }
        EventDetail::Key { key, modifiers } => {
            rt.set(&object, "kind", rt.string("key")?)?;
            rt.set(&object, "key", rt.string(key)?)?;
            rt.set(&object, "code", rt.string(&natives::key_code(key))?)?;
            set_modifiers(modifiers)?;
        }
        EventDetail::Input { data, input_type } => {
            rt.set(&object, "kind", rt.string("input")?)?;
            let data = match data {
                Some(data) => rt.string(data)?,
                None => rt.undefined(),
            };
            rt.set(&object, "data", data)?;
            rt.set(&object, "inputType", rt.string(input_type)?)?;
        }
        EventDetail::Focus { related } => {
            rt.set(&object, "kind", rt.string("focus")?)?;
            rt.set(&object, "related", rt.number(related.map_or(-1.0, number)))?;
        }
    }
    Ok(object)
}

fn engine_call<'js, R: JsRuntime<'js>>(
    rt: &R,
    name: &str,
    args: Vec<R::Value>,
) -> JsResult<R::Value> {
    let engine = rt.get(&rt.global(), "__bmux")?;
    let function = rt.get(&engine, name)?;
    rt.call(&function, engine, args)
}

/// The web platform running in one engine heap for one document.
pub struct WebPlatform<E: JsEngine> {
    engine: E,
    state: Rc<State>,
    limits: ResourceLimits,
    overruns: u32,
    stopped: Option<String>,
}

impl<E: JsEngine> std::fmt::Debug for WebPlatform<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebPlatform")
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl<E: JsEngine> WebPlatform<E> {
    /// Start an engine for `host` under `limits` and install the web
    /// platform.
    ///
    /// # Errors
    ///
    /// * The engine cannot be created or the platform fails to install.
    pub fn new(host: Rc<dyn WebHost>, limits: ResourceLimits) -> Result<Self, String> {
        let engine = E::new(EngineLimits {
            memory_bytes: limits.script_memory_bytes,
            stack_bytes: MAX_STACK_BYTES,
        })?;
        let state = Rc::new(State {
            host,
            fault: RefCell::new(None),
        });
        engine.enter(|rt| -> Result<(), String> {
            natives::install(rt, &state).map_err(|error| exception_text(rt, error))?;
            rt.eval_script(PRELUDE, "bmux:prelude.js")
                .map(|_| ())
                .map_err(|error| exception_text(rt, error))
        })?;
        Ok(Self {
            engine,
            state,
            limits,
            overruns: 0,
            stopped: None,
        })
    }

    /// The hosting document.
    #[must_use]
    pub fn host(&self) -> &Rc<dyn WebHost> {
        &self.state.host
    }

    /// Why scripts stopped, once they have.
    #[must_use]
    pub fn stopped(&self) -> Option<&str> {
        self.stopped.as_deref()
    }

    fn check_running(&self) -> Result<(), Stopped> {
        self.stopped
            .as_ref()
            .map_or(Ok(()), |reason| Err(Stopped(reason.clone())))
    }

    fn stop(&mut self, reason: &str) -> Stopped {
        self.state
            .host
            .log(ConsoleLevel::Error, format!("scripts stopped: {reason}"));
        self.stopped = Some(reason.to_string());
        Stopped(reason.to_string())
    }

    /// Run one turn: `body` under the CPU budget, then pending microtasks. An
    /// uncaught exception is reported to the console; exceeding a bound is
    /// reported and, when repeated (or for memory), stops scripts.
    fn turn<T: Default>(
        &mut self,
        body: impl for<'js> FnOnce(&E::Runtime<'js>, &Rc<State>) -> JsResult<T>,
    ) -> Result<T, Stopped> {
        self.check_running()?;
        let deadline = Instant::now() + Duration::from_millis(self.limits.script_turn_ms);
        self.engine.set_deadline(Some(deadline));
        let state = Rc::clone(&self.state);
        let (result, mut failures) = self.engine.enter(|rt| {
            let mut failures = Vec::new();
            let result = match body(rt, &state) {
                Ok(value) => value,
                Err(error) => {
                    failures.push(exception_text(rt, error));
                    T::default()
                }
            };
            // Promise reactions run within the same turn and budget.
            for thrown in rt.perform_microtask_checkpoint() {
                failures.push(value_text(rt, &thrown));
            }
            (result, failures)
        });
        failures.extend(self.state.fault.borrow_mut().take());
        let overran = Instant::now() >= deadline;
        self.engine.set_deadline(None);
        if failures.iter().any(|text| text.contains("out of memory")) {
            return Err(self.stop(&format!(
                "the page exceeded its {} byte script memory bound",
                self.limits.script_memory_bytes
            )));
        }
        if overran {
            self.overruns += 1;
            self.state.host.log(
                ConsoleLevel::Error,
                format!(
                    "script interrupted: it exceeded the {} ms CPU budget of one turn",
                    self.limits.script_turn_ms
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
                    self.state
                        .host
                        .log(ConsoleLevel::Error, format!("Uncaught {text}"));
                }
            }
        }
        Ok(result)
    }

    /// Run the document's scripts in order, then fire `DOMContentLoaded` and
    /// `load`.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn run_document_scripts(&mut self) -> Result<(), Stopped> {
        self.check_running()?;
        let scripts = {
            let host = &self.state.host;
            host.query_selector_all(host.document(), "script")
                .unwrap_or_default()
        };
        for node in scripts {
            self.turn(|rt, state| {
                let id = rt.number(number(node));
                engine_call(rt, "markRun", vec![id.clone()])?;
                engine_call(rt, "setCurrentScript", vec![id])?;
                run_script_element(rt, state, node);
                engine_call(rt, "setCurrentScript", vec![rt.number(-1.0)])?;
                Ok(())
            })?;
        }
        self.turn(|rt, _| engine_call(rt, "loaded", Vec::new()).map(|_| ()))
    }

    /// Evaluate `source` as a classic script; the completion value as text,
    /// or the uncaught exception's text.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn evaluate(&mut self, source: &str) -> Result<Result<String, String>, Stopped> {
        let error = Rc::new(RefCell::new(None));
        let failed = Rc::clone(&error);
        let text = self.turn(move |rt, _| match rt.eval_script(source, "bmux:evaluate") {
            Ok(value) => Ok(display(rt, &value)),
            Err(e) => {
                *failed.borrow_mut() = Some(exception_text(rt, e));
                Ok(String::new())
            }
        })?;
        let failure = error.borrow_mut().take();
        Ok(failure.map_or(Ok(text), Err))
    }

    /// Advance document time to `now`: run due timers and animation frames.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn tick(&mut self, now: Duration) -> Result<(), Stopped> {
        #[allow(clippy::cast_precision_loss)]
        // Milliseconds of document time, far below 2^52.
        let ms = now.as_secs_f64() * 1000.0;
        self.turn(|rt, _| engine_call(rt, "tick", vec![rt.number(ms)]).map(|_| ()))
    }

    /// Dispatch a host event; returns whether its default action should run.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn dispatch_event(&mut self, event: &DomEvent) -> Result<bool, Stopped> {
        let result = self.turn(|rt, _| {
            let detail = detail_object(rt, &event.detail)?;
            let args = vec![
                rt.string(&event.kind)?,
                rt.number(number(event.target)),
                rt.boolean(event.bubbles),
                rt.boolean(event.cancelable),
                detail,
            ];
            let ok = engine_call(rt, "dispatch", args)?;
            Ok(Some(rt.to_bool(&ok)))
        })?;
        Ok(result.unwrap_or(true))
    }

    /// The document was laid out (`resized` when the viewport changed):
    /// fire `resize`, media query changes and resize observers.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn laid_out(&mut self, resized: bool) -> Result<(), Stopped> {
        self.turn(|rt, _| engine_call(rt, "laidOut", vec![rt.boolean(resized)]).map(|_| ()))
    }

    /// When the next timer or animation frame is due, in document time.
    #[must_use]
    pub fn next_wake(&self) -> Option<Duration> {
        if self.stopped.is_some() {
            return None;
        }
        let ms = self.engine.enter(|rt| {
            engine_call(rt, "nextWake", Vec::new())
                .and_then(|value| rt.to_number(&value))
                .unwrap_or(-1.0)
        });
        (ms >= 0.0 && ms.is_finite()).then(|| Duration::from_secs_f64(ms / 1000.0))
    }

    /// Collect garbage, releasing detached nodes nothing refers to.
    pub fn collect_garbage(&mut self) {
        // Finalizers run as jobs; a few rounds release chains of wrappers.
        for _ in 0..4 {
            self.engine.collect_garbage();
            let _ = self.turn(|_, _| Ok(()));
        }
    }
}
