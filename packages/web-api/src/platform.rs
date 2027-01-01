//! A web platform instance: the prelude and natives installed in one engine
//! heap, and the turns the host drives it with (scripts, events, timers and
//! frames, layout notifications), each under the page's CPU and memory
//! bounds.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use bmux_html_models::{
    ConsoleLevel, DomEvent, EventDetail, Modifiers, NodeId, PointerButton, ResourceLimits,
    ScriptProgress,
};

use crate::host::{StorageKind, WebHost};
use crate::modules::PageModules;
use crate::natives::{self, number};
use crate::requests::PageRequests;
use crate::runtime::{EngineLimits, JsEngine, JsError, JsResult, JsRuntime, ValueKind};

pub const PRELUDE: &str = include_str!("prelude.js");
/// The Trusted Types API, which the prelude compiles the first time a page uses it.
pub const TRUSTED_TYPES: &str = include_str!("trusted_types.js");
/// Linked windows (cross-origin frames, other tabs' pages), which the prelude compiles the
/// first time a page reaches one.
pub const WINDOWS: &str = include_str!("windows.js");
/// What pages do with streams, transfers and text in pieces, which the prelude compiles the first
/// time a page does.
pub const STREAMING: &str = include_str!("streaming.js");
/// `fetch`, `XMLHttpRequest`, beacons and forms with files, which the prelude compiles the first
/// time a page needs one.
pub const REQUESTS: &str = include_str!("requests.js");

/// `EventSource`, which the prelude compiles the first time a page uses it.
pub const EVENT_SOURCE: &str = include_str!("event_source.js");
/// The 2D context of canvases and `Path2D`, compiled on first use.
pub const CANVAS: &str = include_str!("canvas.js");
/// The measures of SVG elements that scripts ask for, compiled on first use.
pub const SVG: &str = include_str!("svg.js");
/// `Intl` for engines that have none.
pub const INTL: &str = include_str!("intl.js");
/// `DOMParser`, `XMLSerializer` and `document.implementation`, compiled on first use.
pub const DOCUMENTS: &str = include_str!("documents.js");
/// `Range` and `StaticRange`, compiled on first use.
pub const RANGE: &str = include_str!("range.js");
/// `TreeWalker`, `NodeIterator` and `NodeFilter`, compiled on first use.
pub const TRAVERSAL: &str = include_str!("traversal.js");
/// Popovers and dialogs for scripts, compiled on first use.
pub const TOP_LAYER: &str = include_str!("top_layer.js");
/// The rows and cells of tables for scripts, compiled on first use.
pub const TABLES: &str = include_str!("tables.js");
pub const XPATH: &str = include_str!("xpath.js");
/// The classes of objects that scripts do not make, compiled when a page first names one.
pub const INTERFACES: &str = include_str!("interfaces.js");

/// `WebSocket` and `CloseEvent`, which the prelude compiles the first time a page uses one.
pub const WEB_SOCKET: &str = include_str!("web_socket.js");

/// The source of the platform's part `name`, which the prelude runs the first time a page needs
/// it (the `module` native).
#[must_use]
pub fn module_source(name: &str) -> Option<&'static str> {
    Some(match name {
        "event_source" => EVENT_SOURCE,
        "requests" => REQUESTS,
        "streaming" => STREAMING,
        "streams" => bmux_web_scripts::STREAMS,
        "canvas" => CANVAS,
        "documents" => DOCUMENTS,
        "interfaces" => INTERFACES,
        "intl" => INTL,
        "svg" => SVG,
        "range" => RANGE,
        "tables" => TABLES,
        "top_layer" => TOP_LAYER,
        "traversal" => TRAVERSAL,
        "trusted_types" => TRUSTED_TYPES,
        "web_socket" => WEB_SOCKET,
        "windows" => WINDOWS,
        "xpath" => XPATH,
        _ => return None,
    })
}

/// Consecutive turns that may exceed the CPU budget before scripts stop.
const OVERRUNS_BEFORE_STOP: u32 = 3;
/// Most rounds of microtask checkpoint and of what is told after it in one turn.
const REJECTION_ROUNDS: usize = 8;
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
    /// on (shared by every frame of the page).
    pub fault: Rc<RefCell<Option<String>>>,
    /// Module resolution and loading (import maps).
    pub modules: Rc<PageModules>,
    /// The document URL once a same-document navigation changed it.
    pub document_url: RefCell<Option<String>>,
    /// The engine asks `__bmux.compileStrings` before compiling strings (see
    /// [`crate::runtime::JsEngine::hook_compile_strings`]).
    pub compile_hooked: bool,
    /// How many scripts that scripts inserted wait for their source.
    pub waiting_scripts: std::cell::Cell<usize>,
    /// How many images scripts asked for did not come yet.
    pub waiting_images: std::cell::Cell<usize>,
    /// Whether it asks now (the page turns it on once a policy applies).
    pub compile_active: Rc<std::cell::Cell<bool>>,
    /// The browsing context: its realm, origin, parent and child frames.
    pub frame: crate::frames::FrameInfo,
    /// What the native DOM bindings know of the prelude's state.
    pub bindings: crate::bindings::Bindings,
    /// What `CompressionStream` and `DecompressionStream` run on.
    pub compressions: Rc<crate::compression::Compressions>,
}

impl State {
    /// Whether scripts that scripts inserted, or images they asked for, wait for the network.
    #[must_use]
    pub const fn waits_for_loads(&self) -> bool {
        self.waiting_scripts.get() > 0 || self.waiting_images.get() > 0
    }

    /// The document's current URL.
    #[must_use]
    pub fn url(&self) -> String {
        self.document_url
            .borrow()
            .clone()
            .unwrap_or_else(|| self.host.resolve(""))
    }

    /// The document's base URL: its URL, except for a `srcdoc` or `about:blank` frame, whose
    /// base is its parent's.
    #[must_use]
    pub fn base_url(&self) -> String {
        if self.frame.inherits_base {
            self.host.resolve("")
        } else {
            self.url()
        }
    }

    /// Resolve `href` against the document's base URL.
    #[must_use]
    pub fn resolve(&self, href: &str) -> String {
        if self.frame.inherits_base {
            return self.host.resolve(href);
        }
        let Some(url) = self.document_url.borrow().clone() else {
            return self.host.resolve(href);
        };
        switchy_url::Url::parse(&url)
            .ok()
            .and_then(|base| base.join(href.trim()).ok())
            .map_or_else(|| self.host.resolve(href), |url| url.href().to_string())
    }

    /// Report an uncaught exception (or record a bound for the turn).
    pub fn report(&self, text: String) {
        if is_bound(&text) {
            // A resource bound: the turn reports it.
            *self.fault.borrow_mut() = Some(text);
        } else {
            self.host
                .log(ConsoleLevel::Error, format!("Uncaught {text}"));
        }
    }
}

/// Report an uncaught exception as HTML does: an `error` event at the window and, unless a
/// listener cancels it, the console (with the top of its stack). A resource bound is
/// recorded for the turn instead, without running script.
pub fn report_exception<'js, R: JsRuntime<'js>>(rt: &R, state: &State, error: JsError) {
    let JsError::Exception = error else {
        state.report(exception_text(rt, error));
        return;
    };
    let value = rt.catch(error);
    let text = value_text(rt, &value);
    if is_bound(&text) {
        *state.fault.borrow_mut() = Some(text);
        return;
    }
    if let Err(error) = engine_call(rt, "reportException", vec![value.clone()]) {
        // The prelude cannot report it: log it directly.
        let _ = rt.catch(error);
        state.report(stack_text(rt, &value, text));
    }
}

/// `text` with the top of `value`'s stack, when it has one.
fn stack_text<'js, R: JsRuntime<'js>>(rt: &R, value: &R::Value, text: String) -> String {
    if is_object(rt, value)
        && let Ok(stack) = rt.get(value, "stack")
        && rt.kind(&stack) == ValueKind::String
        && let Ok(stack) = rt.to_string(&stack)
    {
        let lines = stack_frames(&stack, &text);
        if !lines.is_empty() {
            return format!("{text}\n{}", lines.join("\n"));
        }
    }
    text
}

/// The top frame lines of `stack`. V8-style stacks (`bmux_js`) start with the error's header
/// (`head`), which the caller prints already; stacks from the `quickjs` engine start with the frames.
fn stack_frames<'a>(stack: &'a str, head: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = stack.lines().collect();
    if let Some(first) = lines
        .iter()
        .position(|line| line.trim_start().starts_with("at "))
    {
        return lines[first..].iter().take(8).copied().collect();
    }
    if stack.starts_with(head) {
        return Vec::new();
    }
    lines.into_iter().take(8).collect()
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
        let stack = stack_frames(&stack, &head);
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

/// What a `<script>` element holds, by its `type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    /// A classic script.
    Classic,
    /// A module script.
    Module,
    /// An import map.
    ImportMap,
    /// A data block (any other type) or a `nomodule` script: never run.
    Data,
}

/// The kind of a script element.
pub fn script_kind(host: &dyn WebHost, node: NodeId) -> ScriptKind {
    let kind = host
        .attribute(node, "type")
        .map(|t| t.trim().to_ascii_lowercase());
    let language = host
        .attribute(node, "language")
        .map(|l| l.trim().to_ascii_lowercase());
    let classic = match (&kind, &language) {
        (Some(t), _) if !t.is_empty() => is_javascript_mime(t),
        (_, Some(l)) if !l.is_empty() => is_javascript_mime(&format!("text/{l}")),
        _ => true,
    };
    if classic {
        if host.attribute(node, "nomodule").is_some() {
            return ScriptKind::Data;
        }
        return ScriptKind::Classic;
    }
    match kind.as_deref() {
        Some("module") => ScriptKind::Module,
        Some("importmap") => ScriptKind::ImportMap,
        _ => ScriptKind::Data,
    }
}

fn is_javascript_mime(mime: &str) -> bool {
    let essence = mime.split(';').next().unwrap_or("").trim();
    matches!(
        essence,
        "application/ecmascript"
            | "application/javascript"
            | "application/x-ecmascript"
            | "application/x-javascript"
            | "text/ecmascript"
            | "text/javascript"
            | "text/javascript1.0"
            | "text/javascript1.1"
            | "text/javascript1.2"
            | "text/javascript1.3"
            | "text/javascript1.4"
            | "text/javascript1.5"
            | "text/jscript"
            | "text/livescript"
            | "text/x-ecmascript"
            | "text/x-javascript"
    )
}

/// A script's source and URL: its `src` (fetched under the page policy) or
/// its text.
fn script_source(state: &State, node: NodeId) -> Option<(String, String)> {
    let host = &state.host;
    let Some(src) = host.attribute(node, "src") else {
        let text = host.text_content(node);
        if !host.allows_inline_script(node, &text) {
            host.log(
                ConsoleLevel::Error,
                "refused to run an inline script: it violates the page's Content Security Policy"
                    .to_string(),
            );
            return None;
        }
        // Named after the base URL: an inline module's imports resolve against it.
        return Some((text, format!("{}#inline-{}", state.base_url(), node.0)));
    };
    let url = state.resolve(&src);
    match host.fetch_script_element(node, &url) {
        // Valid UTF-8 (nearly every script) becomes the text without a copy.
        Ok(bytes) => Some((
            String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            url,
        )),
        Err(message) => {
            host.log(
                ConsoleLevel::Error,
                format!("cannot load script {url}: {message}"),
            );
            None
        }
    }
}

/// Whether a script element can run without waiting for the network: its source, and for a
/// module what it imports, are there. Those that are not start to load beside the page (all at
/// once), if the host can do that.
pub fn script_ready(state: &State, node: NodeId) -> bool {
    let host = &state.host;
    let kind = script_kind(&**host, node);
    let is_module = match kind {
        ScriptKind::Data | ScriptKind::ImportMap => return true,
        ScriptKind::Classic => false,
        ScriptKind::Module => true,
    };
    if let Some(src) = host.attribute(node, "src") {
        let url = state.resolve(&src);
        return host.load_script_ahead(Some(node), &url, is_module)
            && (!is_module
                || host
                    .imports_ahead(Some(node), &url)
                    .is_none_or(|imports| state.modules.imports_are_ready(&url, &imports)));
    }
    !is_module || {
        let imports = crate::static_imports(&host.text_content(node));
        state.modules.imports_are_ready(&state.base_url(), &imports)
    }
}

/// Run one script element by its kind: a classic script, a module (with its
/// imports), or an import map. Returns whether it ran without an uncaught
/// exception (a module's later rejection is reported when it happens).
pub fn run_script_element<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>, node: NodeId) -> bool {
    match script_kind(&*state.host, node) {
        ScriptKind::Data => false,
        ScriptKind::ImportMap => {
            let text = state.host.text_content(node);
            match state.modules.add_import_map(&text, &state.base_url()) {
                Ok(()) => true,
                Err(message) => {
                    state.host.log(ConsoleLevel::Error, message);
                    false
                }
            }
        }
        ScriptKind::Classic => {
            let Some((source, name)) = script_source(state, node) else {
                return false;
            };
            match rt.eval_script(&source, &name) {
                Ok(_) => true,
                Err(error) => {
                    report_exception(rt, state, error);
                    false
                }
            }
        }
        ScriptKind::Module => {
            let Some((source, name)) = script_source(state, node) else {
                return false;
            };
            match rt.eval_module(&source, &name) {
                Ok(promise) => {
                    watch_rejection(rt, state, &promise);
                    true
                }
                Err(error) => {
                    report_exception(rt, state, error);
                    false
                }
            }
        }
    }
}

/// Run one script element of `state`'s document (in the current realm, its own), with
/// `currentScript` set for a classic script.
fn run_one_script<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &Rc<State>,
    node: NodeId,
    classic: bool,
) -> JsResult<()> {
    let ok = start_script(rt, state, node, classic)?;
    finish_script(rt, state, node, classic, ok)
}

/// Runs a script element; returns whether it ran without an uncaught exception.
fn start_script<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &Rc<State>,
    node: NodeId,
    classic: bool,
) -> JsResult<bool> {
    // Policies the document declared before this script now govern it (and `eval`).
    state.host.script_starting(node);
    engine_call(rt, "refreshEvalGuard", Vec::new())?;
    if classic {
        engine_call(rt, "setCurrentScript", vec![rt.number(number(node))])?;
    }
    Ok(run_script_element(rt, state, node))
}

/// What follows [`start_script`], once the script's microtasks ran if they do in between.
fn finish_script<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &Rc<State>,
    node: NodeId,
    classic: bool,
    ok: bool,
) -> JsResult<()> {
    if classic {
        engine_call(rt, "setCurrentScript", vec![rt.number(-1.0)])?;
    }
    let src = state.host.attribute(node, "src").is_some();
    engine_call(
        rt,
        "scriptDone",
        vec![rt.number(number(node)), rt.boolean(ok), rt.boolean(src)],
    )?;
    Ok(())
}

/// Parses `state`'s document on to a script that runs before the parser goes on: a classic one
/// that is neither `async` nor `defer`, or an import map. Returns whether it is a classic one.
fn next_blocking_script(state: &State) -> Option<(NodeId, bool)> {
    let host = &state.host;
    while let Some(node) = host.next_parser_script() {
        // (One in the contents of a template, or that a script before took out.)
        if !host.is_connected(node) {
            continue;
        }
        match script_kind(&**host, node) {
            ScriptKind::ImportMap => return Some((node, false)),
            ScriptKind::Classic
                if host.attribute(node, "src").is_none()
                    || (host.attribute(node, "async").is_none()
                        && host.attribute(node, "defer").is_none()) =>
            {
                return Some((node, true));
            }
            _ => {}
        }
    }
    None
}

/// Starts the script that the parser waits for (see [`start_script`]); `None` if it ran before.
fn start_parser_script<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &Rc<State>,
    node: NodeId,
    classic: bool,
) -> JsResult<Option<bool>> {
    let was = engine_call(rt, "markRun", vec![rt.number(number(node))])?;
    if rt.to_bool(&was) {
        return Ok(None);
    }
    engine_call(rt, "startWrites", Vec::new())?;
    start_script(rt, state, node, classic).map(Some)
}

/// What follows [`start_parser_script`]: the parser gets what the script wrote.
fn finish_parser_script<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &Rc<State>,
    node: NodeId,
    classic: bool,
    ok: bool,
) -> JsResult<()> {
    let written = engine_call(rt, "takeWrites", Vec::new())?;
    let written = rt.to_string(&written)?;
    if !written.is_empty() {
        state.host.parser_write(&written);
    }
    finish_script(rt, state, node, classic, ok)
}

/// Waits for the stylesheets of `state`'s document, whose styles a script may read, if it has a
/// link to one so far.
fn wait_for_styles_before(state: &State) {
    let host = &state.host;
    let has_link = || {
        host.query_selector_all(host.document(), "link[rel~=stylesheet i]")
            .is_ok_and(|links| !links.is_empty())
    };
    if host.holds_scripts() && has_link() {
        host.wait_for_styles();
    }
}

/// The parser's script pass for a frame document, within the current turn (in the frame's
/// realm): classic scripts in order, then `async`, then `interactive`, then deferred and
/// module scripts (the caller fires `loaded`).
///
/// # Errors
///
/// * A script hit a resource bound.
pub fn run_scripts_in<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    let host = &state.host;
    while let Some((node, classic)) = next_blocking_script(state) {
        if classic {
            wait_for_styles_before(state);
        }
        if let Some(ok) = start_parser_script(rt, state, node, classic)? {
            finish_parser_script(rt, state, node, classic, ok)?;
        }
        if state.fault.borrow().is_some() || !crate::frames::is_open(state) {
            return Ok(());
        }
    }
    let scripts = host
        .query_selector_all(host.document(), "script")
        .unwrap_or_default();
    let mut asynchronous = Vec::new();
    let mut deferred = Vec::new();
    for node in scripts {
        if !crate::frames::is_open(state) {
            return Ok(());
        }
        let was = engine_call(rt, "markRun", vec![rt.number(number(node))])?;
        if rt.to_bool(&was) {
            continue;
        }
        let external = host.attribute(node, "src").is_some();
        let is_async = host.attribute(node, "async").is_some();
        let is_defer = host.attribute(node, "defer").is_some();
        match script_kind(&**host, node) {
            ScriptKind::Data => {}
            ScriptKind::ImportMap => run_one_script(rt, state, node, false)?,
            ScriptKind::Module if is_async => asynchronous.push((node, false)),
            ScriptKind::Module => deferred.push((node, false)),
            ScriptKind::Classic if external && is_async => asynchronous.push((node, true)),
            ScriptKind::Classic if external && is_defer => deferred.push((node, true)),
            ScriptKind::Classic => run_one_script(rt, state, node, true)?,
        }
        if state.fault.borrow().is_some() {
            return Ok(());
        }
    }
    for (node, classic) in asynchronous {
        if crate::frames::is_open(state) {
            run_one_script(rt, state, node, classic)?;
        }
    }
    if crate::frames::is_open(state) {
        engine_call(rt, "interactive", Vec::new())?;
    }
    for (node, classic) in deferred {
        if crate::frames::is_open(state) {
            wait_for_styles_before(state);
            run_one_script(rt, state, node, classic)?;
        }
    }
    Ok(())
}

/// Report a module evaluation promise's rejection when it settles.
fn watch_rejection<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>, promise: &R::Value) {
    let reporter = Rc::clone(state);
    let on_reject = rt.new_function(
        "reportModuleError",
        1,
        Box::new(move |rt: &R, call| {
            let reason = call.arg(0).cloned().unwrap_or_else(|| rt.undefined());
            // A module's evaluation error is reported like a classic script's.
            report_exception(rt, &reporter, rt.throw(reason));
            Ok(rt.undefined())
        }),
    );
    if let (Ok(on_reject), Ok(then)) = (on_reject, rt.get(promise, "then")) {
        let _ = rt.call(&then, promise.clone(), vec![rt.undefined(), on_reject]);
    }
}

/// Sets what a report says of a violation on the detail `object`.
fn violation_fields<'js, R: JsRuntime<'js>>(
    rt: &R,
    object: &R::Value,
    violation: &bmux_html_models::ViolationDetail,
) -> JsResult<()> {
    rt.set(object, "kind", rt.string("csp")?)?;
    for (name, value) in [
        ("documentURI", &violation.document_uri),
        ("referrer", &violation.referrer),
        ("blockedURI", &violation.blocked_uri),
        ("effectiveDirective", &violation.effective_directive),
        ("originalPolicy", &violation.original_policy),
        ("sourceFile", &violation.source_file),
        ("sample", &violation.sample),
        ("disposition", &violation.disposition),
    ] {
        rt.set(object, name, rt.string(value)?)?;
    }
    rt.set(
        object,
        "statusCode",
        rt.number(f64::from(violation.status_code)),
    )?;
    rt.set(
        object,
        "lineNumber",
        rt.number(f64::from(violation.line_number)),
    )?;
    rt.set(
        object,
        "columnNumber",
        rt.number(f64::from(violation.column_number)),
    )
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
        EventDetail::ContentVisibilityAutoStateChange { skipped } => {
            rt.set(&object, "kind", rt.string("cv")?)?;
            rt.set(&object, "skipped", rt.boolean(*skipped))?;
        }
        EventDetail::Toggle { opens } => {
            rt.set(&object, "kind", rt.string("toggle")?)?;
            rt.set(&object, "opens", rt.boolean(*opens))?;
        }
        EventDetail::Command { command, source } => {
            rt.set(&object, "kind", rt.string("command")?)?;
            rt.set(&object, "command", rt.string(command)?)?;
            rt.set(&object, "source", rt.number(number(*source)))?;
        }
        EventDetail::SecurityPolicyViolation(violation) => {
            violation_fields(rt, &object, violation)?;
        }
    }
    Ok(object)
}

/// Installs the web platform in the current realm for the document of `state`: the natives,
/// then the prelude's definitions (what every document of the process sets up alike), then
/// its attach stage (`__bmux.attach`: what this document's URL, origin, frames and `document`
/// object decide).
///
/// # Errors
///
/// * A native cannot be created, or the prelude throws.
pub fn install_platform<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    natives::install(rt, state)?;
    let _prelude = crate::probe::phase(crate::probe::Phase::Prelude);
    crate::probe::in_stage(crate::probe::Stage::Definitions, || {
        rt.eval_script(PRELUDE, "bmux:prelude.js").map(|_| ())
    })?;
    rt.definitions_done(&state.bindings, state.host.hosts_events());
    attach_platform(rt)
}

/// The prelude's attach stage: what this document decides (see [`install_platform`]).
fn attach_platform<'js, R: JsRuntime<'js>>(rt: &R) -> JsResult<()> {
    crate::probe::in_stage(crate::probe::Stage::Attach, || {
        engine_call(rt, "attach", Vec::new()).map(|_| ())
    })
}

/// Sets up the web platform in a realm that already holds the prelude's definitions
/// ([`JsEngine::new_document`]): they get this document's state, then the attach stage runs
/// as after [`install_platform`]'s definitions.
///
/// # Errors
///
/// * The engine has no definitions, or the attach stage throws.
fn adopt_platform<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    let _prelude = crate::probe::phase(crate::probe::Phase::Prelude);
    let bound: crate::runtime::BoundState = Rc::clone(state) as crate::runtime::BoundState;
    rt.adopt_definitions(&bound, &state.bindings)?;
    attach_platform(rt)
}

/// Fires `slotchange` at the slots that got or lost nodes, after the microtasks of a turn. Whether
/// there were any.
fn slots_changed<'js, R: JsRuntime<'js>>(rt: &R, state: &State) -> bool {
    let slots = state.host.take_slot_changes();
    if slots.is_empty() {
        return false;
    }
    let slots = slots.into_iter();
    let slots = slots.map(|slot| rt.number(crate::natives::number(slot)));
    let told = rt
        .new_array(slots.collect())
        .and_then(|slots| engine_call(rt, "slotsChanged", vec![slots]));
    if let Err(error) = told {
        report_exception(rt, state, error);
    }
    true
}

pub fn engine_call<'js, R: JsRuntime<'js>>(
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
    /// The document's own scripts that did not run yet.
    scripts: Option<DocumentScripts>,
    /// The script the parser is at, whose source is not there yet, and whether it is a classic one.
    parser_waits_for: Option<(NodeId, bool)>,
    /// The loads that had ended when the scripts that wait for one looked last.
    seen_arrivals: u64,
    engine: E,
    state: Rc<State>,
    limits: ResourceLimits,
    overruns: u32,
    stopped: Option<String>,
    /// The document time of its first tick (see [`OFFER_AFTER`]).
    first_tick: Option<Duration>,
    /// The document time of its last tick.
    last_tick: Duration,
}

/// The document's own scripts that still have to run.
#[derive(Debug, Default)]
struct DocumentScripts {
    /// In document order, not told apart yet.
    ordered: VecDeque<NodeId>,
    /// `async` ones, with whether each is a classic script.
    asynchronous: VecDeque<(NodeId, bool)>,
    /// Deferred ones and modules, likewise.
    deferred: VecDeque<(NodeId, bool)>,
    is_interactive: bool,
    is_content_loaded: bool,
    /// How often the frames that wait were loaded.
    frame_rounds: usize,
}

/// How many answers of the network a document gets in one tick at most, so that its timers and
/// frames go on meanwhile.
const ANSWERS_PER_TICK: usize = 32;

/// How long (in document time, from its first tick) a document runs before it offers the
/// code it compiled to the process's code cache while it lives, as a long-lived tab does not
/// drop (a short-lived document offers when it drops, as before).
pub const OFFER_AFTER: Duration = Duration::from_secs(10);

/// How much source a long-lived document compiles since its last offer before it offers again
/// (writing the code costs about what a later document saves by loading it compiled).
pub const OFFER_MIN_BYTES: usize = 16 * 1024;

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
        let _platform = crate::probe::phase(crate::probe::Phase::Platform);
        let (engine, defined) = E::new_document(
            EngineLimits {
                memory_bytes: limits.script_memory_bytes,
                stack_bytes: MAX_STACK_BYTES,
            },
            host.hosts_events(),
        )?;
        let deadline = engine.deadline();
        host.watch_memory(Rc::new(move || {
            // (Only while scripts run: the next turn sees the bound itself.)
            if deadline.get().is_some() {
                deadline.set(Some(Instant::now()));
            }
        }));
        let deadline = engine.deadline();
        host.watch_waits(Rc::new(move |waited| {
            // (Not one that is over: the page is being stopped.)
            if let Some(at) = deadline.get()
                && at + waited > Instant::now()
            {
                deadline.set(Some(at + waited));
            }
        }));
        let modules = Rc::new(PageModules::new(Rc::clone(&host)));
        let compile_active = Rc::new(std::cell::Cell::new(false));
        let compile_hooked = engine.hook_compile_strings(Rc::clone(&compile_active));
        let frames = Rc::new(crate::frames::Frames::default());
        engine.set_module_loader(Rc::new(crate::frames::FrameModules::new(
            Rc::clone(&frames),
            Rc::clone(&modules),
        )) as Rc<dyn crate::runtime::ModuleLoader>);
        let frame = crate::frames::FrameInfo::top(frames, &host.resolve(""));
        let state = Rc::new(State {
            bindings: crate::bindings::Bindings::default(),
            compressions: Rc::default(),
            host,
            fault: Rc::new(RefCell::new(None)),
            modules,
            document_url: RefCell::new(None),
            waiting_scripts: std::cell::Cell::new(0),
            waiting_images: std::cell::Cell::new(0),
            compile_hooked,
            compile_active,
            frame,
        });
        state.frame.frames.register(&state);
        engine.enter(|rt| -> Result<(), String> {
            if defined {
                adopt_platform(rt, &state)
            } else {
                install_platform(rt, &state)
            }
            .map_err(|error| exception_text(rt, error))
        })?;
        engine.setup_done();
        Ok(Self {
            scripts: None,
            parser_waits_for: None,
            seen_arrivals: 0,
            engine,
            state,
            limits,
            overruns: 0,
            stopped: None,
            first_tick: None,
            last_tick: Duration::ZERO,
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
        crate::frames::close_requests(&self.state);
        Stopped(reason.to_string())
    }

    fn stop_for_page_memory(&mut self) -> Stopped {
        self.stop(&format!(
            "the page exceeded its {} byte page memory bound",
            self.limits.page_memory_bytes
        ))
    }

    /// Collects garbage and releases the detached nodes only it referred to.
    fn release_garbage(&self) {
        let state = &self.state;
        // (Some engines run finalizers as jobs, after the collection that found them.)
        for _ in 0..2 {
            self.engine.collect_garbage();
            self.engine.enter(|rt| {
                for thrown in rt.perform_microtask_checkpoint() {
                    report_exception(rt, state, rt.throw(thrown));
                }
                if let Err(error) = crate::frames::release_wrappers(rt, state) {
                    report_exception(rt, state, error);
                }
            });
        }
        state.host.collected();
        state.compressions.collected();
    }

    /// Whether the turn took longer than it may. (The time that scripts waited for the network
    /// moved the deadline.)
    fn is_over_deadline(&self) -> bool {
        let deadline = self.engine.deadline().get();
        deadline.is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Run one turn: `body` under the CPU budget, then pending microtasks. An
    /// uncaught exception is reported to the console; exceeding a bound is
    /// reported and, when repeated (or for memory), stops scripts.
    fn turn<T: Default>(
        &mut self,
        body: impl for<'js> FnOnce(&E::Runtime<'js>, &Rc<State>) -> JsResult<T>,
    ) -> Result<T, Stopped> {
        self.check_running()?;
        if self.state.host.memory_over() {
            return Err(self.stop_for_page_memory());
        }
        let deadline = Instant::now() + Duration::from_millis(self.limits.script_turn_ms);
        self.engine.set_deadline(Some(deadline));
        let state = Rc::clone(&self.state);
        let (result, mut failures) = self.engine.enter(|rt| {
            let mut failures = Vec::new();
            let result = match body(rt, &state) {
                Ok(value) => value,
                Err(JsError::Message(message)) => {
                    failures.push(message);
                    T::default()
                }
                Err(error) => {
                    report_exception(rt, &state, error);
                    T::default()
                }
            };
            // Promise reactions run within the same turn and budget, then rejections still
            // unhandled are notified (which may queue more reactions).
            for _ in 0..REJECTION_ROUNDS {
                for thrown in rt.perform_microtask_checkpoint() {
                    let text = value_text(rt, &thrown);
                    if is_bound(&text) {
                        failures.push(text);
                    } else {
                        report_exception(rt, &state, rt.throw(thrown));
                    }
                }
                if state.fault.borrow().is_some() || failures.iter().any(|text| is_bound(text)) {
                    break;
                }
                let has_slots = slots_changed(rt, &state);
                let rejections = rt.take_rejections();
                if rejections.is_empty() && !has_slots {
                    break;
                }
                let mut list = Vec::with_capacity(rejections.len() * 3);
                for rejection in rejections {
                    list.extend([
                        rejection.promise,
                        rejection.reason,
                        rt.boolean(rejection.handled),
                    ]);
                }
                let notified = rt
                    .new_array(list)
                    .and_then(|list| engine_call(rt, "rejections", vec![list]));
                if let Err(error) = notified {
                    report_exception(rt, &state, error);
                }
            }
            crate::frames::close_removed(&state);
            if let Err(error) = crate::frames::release_wrappers(rt, &state) {
                report_exception(rt, &state, error);
            }
            (result, failures)
        });
        failures.extend(self.state.fault.borrow_mut().take());
        let overran = self.is_over_deadline();
        if self.state.host.wants_collection() || self.state.compressions.wants_collection() {
            self.release_garbage();
        }
        self.engine.set_deadline(None);
        if self.state.host.memory_over() {
            return Err(self.stop_for_page_memory());
        }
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

    /// Run the document's scripts as a parser would: classic scripts in
    /// document order (each one's `src` fetched first), then `async` scripts,
    /// then deferred classic and module scripts in order, then
    /// `DOMContentLoaded` and `load`. `document.currentScript` is set for
    /// classic scripts only. Import maps apply to the modules after them.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn run_document_scripts(&mut self) -> Result<(), Stopped> {
        self.advance_document_scripts(None, true).map(|_| ())
    }

    /// [`Self::run_document_scripts`] in steps, for a host whose scripts load beside the page
    /// ([`WebHost::load_script_ahead`]): runs those that can run, in the same order, until one
    /// waits for the network or it is `until` (after one script at least). `async` scripts, which
    /// have no order, run as they come. Call it again when more loads ended, until it is
    /// [`ScriptProgress::Done`].
    ///
    /// # Errors
    ///
    /// * As [`Self::run_document_scripts`]. The rest does not run then.
    pub fn continue_document_scripts(
        &mut self,
        until: Option<Instant>,
    ) -> Result<ScriptProgress, Stopped> {
        self.advance_document_scripts(until, false)
    }

    fn advance_document_scripts(
        &mut self,
        until: Option<Instant>,
        is_blocking: bool,
    ) -> Result<ScriptProgress, Stopped> {
        self.check_running()?;
        if !is_blocking {
            // (`load` waits for them.)
            self.run_arrived()?;
        }
        if !self.run_parser_scripts(is_blocking)? {
            return Ok(ScriptProgress::Waiting);
        }
        let mut scripts = match self.scripts.take() {
            Some(scripts) => scripts,
            None => self.document_scripts()?,
        };
        loop {
            match self.step_scripts(&mut scripts, is_blocking)? {
                Some(ScriptProgress::Done) => return Ok(ScriptProgress::Done),
                Some(progress) => {
                    self.scripts = Some(scripts);
                    return Ok(progress);
                }
                None if until.is_some_and(|until| Instant::now() >= until) => {
                    self.scripts = Some(scripts);
                    return Ok(ScriptProgress::More);
                }
                None => {}
            }
        }
    }

    /// Runs the scripts the parser waits for, each when the parser is there, to the end of the
    /// document. Unless `is_blocking`, stops at one that has to wait; returns whether the
    /// document is parsed.
    fn run_parser_scripts(&mut self, is_blocking: bool) -> Result<bool, Stopped> {
        loop {
            let waited = self.parser_waits_for.take();
            let is_new = waited.is_none();
            let Some((node, classic)) = waited.or_else(|| next_blocking_script(&self.state)) else {
                // (Only a host that takes steps opens a document before its source is there.)
                return Ok(is_blocking || !self.state.host.awaits_source());
            };
            let host = &self.state.host;
            // (An import map applies at once; a classic script could ask for styles.)
            let is_held = classic && (!script_ready(&self.state, node) || host.holds_scripts());
            if !is_blocking && is_held {
                // (It runs even if another script takes it out meanwhile.)
                if is_new {
                    self.turn(|rt, _| {
                        engine_call(rt, "parserWaits", vec![rt.number(number(node))]).map(|_| ())
                    })?;
                }
                self.parser_waits_for = Some((node, classic));
                return Ok(false);
            }
            let started = self.turn(|rt, state| start_parser_script(rt, state, node, classic))?;
            // Its microtasks ran, and could still write to the parser.
            if let Some(ok) = started {
                self.turn(|rt, state| finish_parser_script(rt, state, node, classic, ok))?;
            }
        }
    }

    /// The scripts of the document as it is now.
    fn document_scripts(&mut self) -> Result<DocumentScripts, Stopped> {
        let scripts = {
            let host = &self.state.host;
            host.query_selector_all(host.document(), "script")
                .unwrap_or_default()
        };
        // Every parser-inserted script is started by this pass alone, so a
        // script moving another does not run it twice. Scripts already started
        // (inserted by earlier scripts, or from `innerHTML`, which never run) are
        // skipped.
        let ids: Vec<f64> = scripts.iter().copied().map(number).collect();
        let started = self.turn(|rt, _| {
            let mut started = Vec::new();
            for id in ids {
                let was = engine_call(rt, "markRun", vec![rt.number(id)])?;
                started.push(rt.to_bool(&was));
            }
            Ok(started)
        })?;
        Ok(DocumentScripts {
            ordered: scripts
                .into_iter()
                .enumerate()
                .filter(|(index, _)| !started.get(*index).copied().unwrap_or(false))
                .map(|(_, node)| node)
                .collect(),
            ..DocumentScripts::default()
        })
    }

    /// Runs the next script, or fires the next event. `None`: there may be more to do at once.
    fn step_scripts(
        &mut self,
        scripts: &mut DocumentScripts,
        is_blocking: bool,
    ) -> Result<Option<ScriptProgress>, Stopped> {
        let may_run = is_blocking || !self.state.host.holds_scripts();
        let is_ready =
            |state: &State, node: NodeId| is_blocking || (may_run && script_ready(state, node));
        // Those in document order first, putting aside the ones that run later.
        while let Some(&node) = scripts.ordered.front() {
            let host = &self.state.host;
            let kind = script_kind(&**host, node);
            let external = host.attribute(node, "src").is_some();
            let is_async = host.attribute(node, "async").is_some();
            let is_defer = host.attribute(node, "defer").is_some();
            let classic = kind == ScriptKind::Classic;
            match kind {
                ScriptKind::Data => {}
                ScriptKind::Module if is_async => scripts.asynchronous.push_back((node, false)),
                ScriptKind::Module => scripts.deferred.push_back((node, false)),
                ScriptKind::Classic if external && is_async => {
                    scripts.asynchronous.push_back((node, true));
                }
                ScriptKind::Classic if external && is_defer => {
                    scripts.deferred.push_back((node, true));
                }
                ScriptKind::ImportMap | ScriptKind::Classic if is_ready(&self.state, node) => {
                    scripts.ordered.pop_front();
                    self.run_script(node, classic)?;
                    return Ok(None);
                }
                // The parser would wait here.
                ScriptKind::ImportMap | ScriptKind::Classic => break,
            }
            scripts.ordered.pop_front();
        }
        let ready = scripts
            .asynchronous
            .iter()
            .position(|(node, _)| is_ready(&self.state, *node));
        if let Some((node, classic)) = ready.and_then(|at| scripts.asynchronous.remove(at)) {
            self.run_script(node, classic)?;
            return Ok(None);
        }
        if !scripts.ordered.is_empty() || !may_run {
            // What comes after can load meanwhile.
            for node in scripts
                .ordered
                .iter()
                .chain(scripts.deferred.iter().map(|(node, _)| node))
                .chain(scripts.asynchronous.iter().map(|(node, _)| node))
            {
                let _ = script_ready(&self.state, *node);
            }
            return Ok(Some(ScriptProgress::Waiting));
        }
        if !std::mem::replace(&mut scripts.is_interactive, true) {
            self.turn(|rt, _| engine_call(rt, "interactive", Vec::new()).map(|_| ()))?;
            return Ok(None);
        }
        if let Some(&(node, classic)) = scripts.deferred.front() {
            if is_ready(&self.state, node) {
                scripts.deferred.pop_front();
                self.run_script(node, classic)?;
                return Ok(None);
            }
            for (node, _) in &scripts.deferred {
                let _ = script_ready(&self.state, *node);
            }
            return Ok(Some(ScriptProgress::Waiting));
        }
        if !std::mem::replace(&mut scripts.is_content_loaded, true) {
            self.turn(|rt, _| engine_call(rt, "contentLoaded", Vec::new()).map(|_| ()))?;
            return Ok(None);
        }
        // `load` waits for `async` scripts, and for those that scripts inserted.
        if !is_blocking
            && (!scripts.asynchronous.is_empty() || self.state.waiting_scripts.get() > 0)
        {
            return Ok(Some(ScriptProgress::Waiting));
        }
        // `load` waits for the frames, and for those that they or their events add; not for a
        // page that adds more and more.
        if scripts.frame_rounds < crate::frames::ROUNDS_BEFORE_LOAD {
            let state = Rc::clone(&self.state);
            scripts.frame_rounds += 1;
            if !self.load_frames(&state)? {
                scripts.frame_rounds = crate::frames::ROUNDS_BEFORE_LOAD;
            }
            return Ok(None);
        }
        // (Frames can still wait for scripts: `load` follows when they have them.)
        self.turn(|rt, state| {
            crate::frames::tell_loads(rt, state)?;
            crate::frames::finish_load(rt, state)
        })?;
        Ok(Some(ScriptProgress::Done))
    }

    /// Whether scripts that scripts inserted, images they asked for, or `import()`s, wait for the
    /// network.
    fn waits_for_scripts(&self) -> bool {
        self.engine.has_waiting_imports()
            || self
                .documents()
                .iter()
                .any(|document| document.waits_for_loads())
    }

    /// How many loads beside the page and its frames have ended.
    fn arrivals(&self) -> u64 {
        self.documents()
            .iter()
            .map(|document| document.host.arrivals())
            .sum()
    }

    /// Runs what waited for a load that ended, then fires the `load` events that waited for it.
    fn run_arrived(&mut self) -> Result<(), Stopped> {
        self.run_waiting()?;
        if !self.state.frame.frames.has_loads_due() {
            return Ok(());
        }
        while let Some(document) = self.document_to_load() {
            self.turn(|rt, _| {
                crate::runtime::in_realm(rt, document.frame.realm, || {
                    crate::frames::finish_held_load(rt, &document)
                })
            })?;
        }
        let are_due = self
            .documents()
            .iter()
            .any(|document| document.frame.load_due.get());
        self.state.frame.frames.set_loads_due(are_due);
        Ok(())
    }

    /// A document whose `load` waited for scripts and need not wait longer.
    fn document_to_load(&self) -> Option<Rc<State>> {
        self.documents().into_iter().find(|document| {
            document.frame.load_due.get() && !crate::frames::is_load_held(document)
        })
    }

    /// Runs inserted scripts whose sources came, each in a turn of its own, tells about images
    /// that came, and goes on with `import()`s.
    fn run_waiting(&mut self) -> Result<(), Stopped> {
        let arrivals = self.arrivals();
        if arrivals == self.seen_arrivals || !self.waits_for_scripts() {
            return Ok(());
        }
        self.seen_arrivals = arrivals;
        for document in self.documents() {
            // (Each runs one of them at least, and those it inserts are new ones.)
            while document.waits_for_loads() && crate::frames::is_open(&document) {
                let ran = self.turn(|rt, _| {
                    crate::runtime::in_realm(rt, document.frame.realm, || {
                        engine_call(rt, "runArrived", Vec::new()).map(|ran| rt.to_bool(&ran))
                    })
                })?;
                if !ran {
                    break;
                }
            }
        }
        if self.engine.has_waiting_imports() {
            self.engine.retry_imports();
            self.turn(|_, _| Ok(()))?;
        }
        Ok(())
    }

    /// Loads the frames that wait in the document of `state`, each in a turn of its own.
    /// Returns whether there were any.
    fn load_frames(&mut self, state: &Rc<State>) -> Result<bool, Stopped> {
        let realm = state.frame.realm;
        let elements = crate::frames::take_waiting(state);
        let found = !elements.is_empty() || crate::frames::has_news(state);
        if crate::frames::has_news(state) {
            self.turn(|rt, _| {
                crate::runtime::in_realm(rt, realm, || crate::frames::tell_loads(rt, state))
            })?;
        }
        for element in elements {
            self.turn(|rt, _| {
                crate::runtime::in_realm(rt, realm, || {
                    crate::frames::open(rt, state, element)?;
                    crate::frames::tell_loads(rt, state)
                })
            })?;
        }
        Ok(found)
    }

    /// Run one script element in its own turn (with `currentScript` set for
    /// a classic script).
    fn run_script(&mut self, node: NodeId, classic: bool) -> Result<(), Stopped> {
        self.turn(|rt, state| run_one_script(rt, state, node, classic))
    }

    /// The document's current URL (it changes with same-document
    /// navigations).
    #[must_use]
    pub fn url(&self) -> String {
        self.state.url()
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
        self.turn(|rt, state| {
            engine_call(rt, "tick", vec![rt.number(ms)])?;
            // Every frame's timers and animation frames run on the page's clock.
            for frame in state.frame.frames.nested() {
                crate::runtime::in_realm(rt, frame.frame.realm, || {
                    engine_call(rt, "tick", vec![rt.number(ms)]).map(|_| ())
                })?;
            }
            Ok(())
        })?;
        self.last_tick = self.last_tick.max(now);
        if self.state.frame.frames.take_work() {
            for document in self.documents() {
                if document.frame.is_loaded.get() {
                    self.load_frames(&document)?;
                }
            }
        }
        self.run_answers(ms)?;
        self.tell_storage_events()?;
        self.run_arrived()?;
        // A long-lived document offers what it compiled while it lives (paced: see
        // `OFFER_AFTER` and `OFFER_MIN_BYTES`).
        let first = *self.first_tick.get_or_insert(now);
        if now.saturating_sub(first) >= OFFER_AFTER {
            self.engine.offer_code(OFFER_MIN_BYTES);
        }
        Ok(())
    }

    /// The documents of the page: this one and those in its frames.
    fn documents(&self) -> Vec<Rc<State>> {
        let mut all = vec![Rc::clone(&self.state)];
        all.extend(self.state.frame.frames.nested());
        all
    }

    /// Tells documents what others changed in storage, each change as a task of its own.
    fn tell_storage_events(&mut self) -> Result<(), Stopped> {
        for document in self.documents() {
            if !document.host.has_storage_events() {
                continue;
            }
            for event in document.host.take_storage_events() {
                self.turn(|rt, _| {
                    let text =
                        |text: Option<&str>| text.map_or_else(|| Ok(rt.null()), |x| rt.string(x));
                    let args = vec![
                        rt.boolean(event.kind == StorageKind::Session),
                        text(event.key.as_deref())?,
                        text(event.old.as_deref())?,
                        text(event.new.as_deref())?,
                        rt.string(&event.url)?,
                    ];
                    crate::runtime::in_realm(rt, document.frame.realm, || {
                        engine_call(rt, "storageChanged", args).map(|_| ())
                    })
                })?;
            }
        }
        Ok(())
    }

    /// Hands over what came for the page's requests, each as a task of its own.
    fn run_answers(&mut self, ms: f64) -> Result<(), Stopped> {
        let mut left = ANSWERS_PER_TICK;
        loop {
            let mut found = false;
            for document in self.documents() {
                if left == 0 {
                    return Ok(());
                }
                if !document.host.requests().is_some_and(PageRequests::poll) {
                    continue;
                }
                found = true;
                left -= 1;
                self.turn(|rt, _| {
                    crate::runtime::in_realm(rt, document.frame.realm, || {
                        engine_call(rt, "answer", vec![rt.number(ms)]).map(|_| ())
                    })
                })?;
            }
            if !found {
                return Ok(());
            }
        }
    }

    /// Whether scripts of the page wait for the network (see [`crate::PageRequests::is_loading`]).
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.scripts.is_some()
            || self.waits_for_scripts()
            || self.documents().iter().any(|document| {
                document
                    .host
                    .requests()
                    .is_some_and(PageRequests::is_loading)
            })
    }

    /// Whether scripts of the page wait for anything of the network (see
    /// [`crate::PageRequests::is_receiving`]).
    #[must_use]
    pub fn is_receiving(&self) -> bool {
        self.documents().iter().any(|document| {
            document
                .host
                .requests()
                .is_some_and(PageRequests::is_receiving)
        })
    }

    /// Whether a document of the page has something open that may have no end (see
    /// [`crate::PageRequests::is_connected`]).
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.documents().iter().any(|document| {
            document
                .host
                .requests()
                .is_some_and(PageRequests::is_connected)
        })
    }

    /// Offers the code this document compiled since it loaded or last offered it to the
    /// process's code cache now (a host may ask a background tab to), so later documents
    /// load it compiled, and documents alive pick it up when they first call a function it
    /// has. Returns whether it offered.
    pub fn offer_code(&mut self) -> bool {
        self.engine.offer_code(1)
    }

    /// Dispatch a host event; returns whether its default action should run.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn dispatch_event(&mut self, event: &DomEvent) -> Result<bool, Stopped> {
        // An event at a frame document's node (its id carries the frame) runs in the frame's
        // realm, at the node's id in its own document.
        let frame = event.target.frame();
        let local = |node: NodeId| (node.frame() == frame).then(|| node.local());
        let target = event.target.local();
        let detail = match &event.detail {
            EventDetail::Focus { related } => EventDetail::Focus {
                related: related.and_then(local),
            },
            other => other.clone(),
        };
        let result = self.turn(|rt, state| {
            let realm = if frame == bmux_html_models::FrameId::TOP {
                state.frame.realm
            } else {
                match state.frame.frames.by_layout(frame) {
                    Some(child) => child.frame.realm,
                    None => return Ok(Some(true)),
                }
            };
            crate::runtime::in_realm(rt, realm, || {
                let built = crate::bindings::trusted_event(rt, state, event, target, &detail)?;
                // The prelude builds the events the host does not from their detail.
                let detail = match built {
                    Some(_) => rt.undefined(),
                    None => detail_object(rt, &detail)?,
                };
                let args = vec![
                    rt.string(&event.kind)?,
                    rt.number(number(target)),
                    rt.boolean(event.bubbles),
                    rt.boolean(event.cancelable),
                    detail,
                    built.unwrap_or_else(|| rt.undefined()),
                ];
                let ok = engine_call(rt, "dispatch", args)?;
                Ok(Some(rt.to_bool(&ok)))
            })
        })?;
        Ok(result.unwrap_or(true))
    }

    /// The page became hidden (`true`: a background tab, a minimised window) or visible
    /// again: `document.visibilityState` and `hidden` change and `visibilitychange` fires.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn set_visibility(&mut self, hidden: bool) -> Result<(), Stopped> {
        self.turn(|rt, _| engine_call(rt, "setVisibility", vec![rt.boolean(hidden)]).map(|_| ()))
    }

    /// The host's view starts at `top` CSS px of the document as it is shown now; `None` if the
    /// host shows all of the document. Fires `scroll` if it `moved`.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn view_moved(&mut self, top: Option<f64>, moved: bool) -> Result<(), Stopped> {
        self.turn(|rt, _| {
            let args = vec![rt.number(top.unwrap_or(-1.0)), rt.boolean(moved)];
            engine_call(rt, "viewMoved", args).map(|_| ())
        })
    }

    /// Another document takes the place of the page's, which the host would like to keep to come
    /// back to if `keep`: fires `pagehide`, and `unload` if it is not kept. Returns whether it can
    /// be.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn leave(&mut self, keep: bool) -> Result<bool, Stopped> {
        let keep = keep && !self.is_connected();
        self.turn(|rt, _| {
            let kept = engine_call(rt, "leave", vec![rt.boolean(keep)])?;
            Ok(rt.to_bool(&kept))
        })
    }

    /// The host came back to the page it kept: fires `pageshow`.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn come_back(&mut self) -> Result<(), Stopped> {
        self.turn(|rt, _| engine_call(rt, "comeBack", Vec::new()).map(|_| ()))
    }

    /// What the page keeps with each of its entries in the session history: its state, serialized,
    /// and whether the host shows it where it was scrolled to.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn saved_states(&mut self) -> Result<Vec<(Option<String>, bool)>, Stopped> {
        self.turn(|rt, _| {
            let mut states = Vec::new();
            loop {
                #[allow(clippy::cast_precision_loss)] // (A few entries.)
                let index = rt.number(states.len() as f64);
                // A letter for how it scrolls, then the state; nothing past the last.
                let saved = engine_call(rt, "savedState", vec![index])?;
                let saved = rt.to_string(&saved)?;
                let Some(state) = saved.get(1..) else {
                    return Ok(states);
                };
                let state = (!state.is_empty()).then(|| state.to_string());
                states.push((state, !saved.starts_with('m')));
            }
        })
    }

    /// There are `before` entries before those of the page in the session history and `after`
    /// behind them, and `saved` is what was kept with the one it is loaded for
    /// ([`Self::saved_states`]).
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn set_history(
        &mut self,
        before: usize,
        after: usize,
        (state, restores_scroll): (Option<&str>, bool),
    ) -> Result<(), Stopped> {
        self.turn(|rt, _| {
            #[allow(clippy::cast_precision_loss)] // (A few entries.)
            let args = vec![
                rt.number(before as f64),
                rt.number(after as f64),
                rt.string(state.unwrap_or_default())?,
                rt.boolean(restores_scroll),
            ];
            engine_call(rt, "setHistory", args).map(|_| ())
        })
    }

    /// Go `delta` entries in the history of the page's document.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn traverse(&mut self, delta: i32) -> Result<(), Stopped> {
        self.turn(|rt, _| {
            engine_call(rt, "traverse", vec![rt.number(f64::from(delta))]).map(|_| ())
        })
    }

    /// Navigate the shown frame `frame` (a link followed in its document) to `href`.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn navigate_frame(
        &mut self,
        frame: bmux_html_models::FrameId,
        href: &str,
    ) -> Result<(), Stopped> {
        self.turn(|_, state| {
            if let Some(child) = state.frame.frames.by_layout(frame) {
                crate::frames::navigate(&child, href);
            }
            Ok(())
        })
    }

    /// A window for the top-level context a link with `rel=opener` opens at `href`: its
    /// handle (see [`WebHost::open_window`]), linked with the new page's `opener`.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn link_window(&mut self, href: &str) -> Result<u64, Stopped> {
        let handle = self.turn(|rt, _| {
            let handle = engine_call(rt, "linkWindow", vec![rt.string(href)?])?;
            rt.to_number(&handle)
        })?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small handle.
        Ok(handle.max(0.0) as u64)
    }

    /// Another top-level context opened this page: `window.opener` becomes a window for it
    /// (handle 0), which messages from it come from and `postMessage` goes to (through the
    /// host; see [`WebHost::post_to_window`]).
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn opened(&mut self) -> Result<(), Stopped> {
        self.turn(|rt, _| engine_call(rt, "opened", Vec::new()).map(|_| ()))
    }

    /// A message from the linked top-level context whose window here is `handle` (0: the
    /// opener): `data` as its page serialized it, from `origin`, for `target_origin`. Fires
    /// `message` at the window when this page's origin matches.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn window_message(
        &mut self,
        handle: u64,
        data: &str,
        origin: &str,
        target_origin: &str,
    ) -> Result<(), Stopped> {
        #[allow(clippy::cast_precision_loss)] // A small handle.
        let handle = handle as f64;
        self.turn(|rt, _| {
            let args = vec![
                rt.number(handle),
                rt.string(data)?,
                rt.string(origin)?,
                rt.string(target_origin)?,
            ];
            engine_call(rt, "windowMessage", args).map(|_| ())
        })
    }

    /// The linked top-level context whose window here is `handle` closed.
    ///
    /// # Errors
    ///
    /// * Scripts stopped (a bound was exceeded).
    pub fn window_closed(&mut self, handle: u64) -> Result<(), Stopped> {
        #[allow(clippy::cast_precision_loss)] // A small handle.
        let handle = handle as f64;
        self.turn(|rt, _| engine_call(rt, "windowClosed", vec![rt.number(handle)]).map(|_| ()))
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
        let frames = self.state.frame.frames.nested();
        let is_due = |state: &State| {
            state.host.requests().is_some_and(PageRequests::is_due)
                || state.host.has_storage_events()
        };
        if self.state.frame.frames.has_work()
            || is_due(&self.state)
            || frames.iter().any(|frame| is_due(frame))
            || (self.waits_for_scripts() && self.arrivals() != self.seen_arrivals)
            || (self.state.frame.frames.has_loads_due() && self.document_to_load().is_some())
        {
            return Some(self.last_tick);
        }
        let ms = self.engine.enter(|rt| {
            let wake = || {
                engine_call(rt, "nextWake", Vec::new())
                    .and_then(|value| rt.to_number(&value))
                    .unwrap_or(-1.0)
            };
            let mut ms = wake();
            for frame in &frames {
                let next = crate::runtime::in_realm(rt, frame.frame.realm, wake);
                if next >= 0.0 && (ms < 0.0 || next < ms) {
                    ms = next;
                }
            }
            ms
        });
        (ms >= 0.0 && ms.is_finite()).then(|| Duration::from_secs_f64(ms / 1000.0))
    }

    /// Count instruction samples by script name (see [`JsEngine::set_script_profile`]).
    pub fn set_script_profile(&self, on: bool) {
        self.engine.set_script_profile(on);
    }

    /// The instruction samples counted since profiling started, by script name
    /// (`bmux:prelude.js` is the web platform's own JavaScript).
    #[must_use]
    pub fn take_script_profile(&self) -> Vec<(String, u64)> {
        self.engine.take_script_profile()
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
