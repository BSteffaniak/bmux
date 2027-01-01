//! Diagnostics for hosts and pages: error stack traces and promise rejection tracking.
//!
//! **Stacks.** Creating an error object (`new Error`, or an error the engine throws) records a
//! compact list of the active bytecode frames: each frame's code and instruction index, at most
//! `Error.stackTraceLimit` of them. Nothing is formatted then. The first read of `stack` (an
//! accessor on `Error.prototype`) maps each instruction to its source position, formats the
//! trace in V8's format, which pages and error reporters parse:
//!
//! ```text
//! TypeError: x is not a function
//!     at inner (https://example.com/app.js:3:9)
//!     at new Widget (https://example.com/app.js:10:5)
//!     at https://example.com/app.js:14:1
//! ```
//!
//! and keeps the text in place of the frames. Native frames do not appear.
//!
//! **Rejections.** With tracking enabled ([`Runtime::set_rejection_tracking`]), the runtime
//! records HTML's `HostPromiseRejectionTracker` operations: a promise rejected while it had no
//! handler (`handled == false`), and a handler added to a promise that was rejected without
//! one (`handled == true`). [`Runtime::take_rejections`] hands them to the host, which notifies
//! the page (`unhandledrejection` / `rejectionhandled`) once its microtask checkpoint is done.

use std::rc::Rc;

use crate::atoms::names;
use crate::bytecode::FunctionCode;
use crate::heap::Heap;
use crate::object::{ObjectKind, Slot};
use crate::runtime::call_sites::CallSite;
use crate::runtime::{Frame, Runtime};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Value};

/// `Error.stackTraceLimit`'s initial value.
pub(crate) const DEFAULT_STACK_TRACE_LIMIT: u32 = 10;

/// Most rejections kept between two [`Runtime::take_rejections`] calls.
const MAX_TRACKED_REJECTIONS: usize = 1000;

/// Sources whose line tables are kept for formatting stacks.
const SOURCE_INDEX_CACHE: usize = 4;

/// Bytes between two column checkpoints within one long line (minified bundles).
const CHECKPOINT_BYTES: usize = 4096;

/// One captured frame.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub(crate) code: Rc<FunctionCode>,
    pub(crate) pc: u32,
    pub(crate) construct: bool,
}

impl CapturedFrame {
    /// The call that `frame` is at.
    fn of(frame: &Frame) -> Self {
        Self {
            code: frame.code.clone(),
            pc: to_u32(frame.pc.saturating_sub(1)),
            construct: frame.construct,
        }
    }

    /// Its code came from `eval` or `new Function`.
    pub(crate) fn is_eval(&self) -> bool {
        &**self.code.script_name() == "eval"
    }

    /// The byte offset of the call in its source.
    fn offset(&self) -> u32 {
        self.code
            .positions()
            .and_then(|p| p.at(self.pc))
            .unwrap_or(self.code.span.0)
    }

    /// The UTF-16 code units before the call in its source.
    pub(crate) fn units_before(&self) -> u32 {
        let before = self
            .code
            .source()
            .and_then(|source| source.get(..self.offset() as usize));
        before.map_or(0, |text| to_u32(text.encode_utf16().count()))
    }
}

/// An error object's stack trace: captured frames until first read, then what `stack` is.
#[derive(Debug, Clone)]
pub enum ErrorStack {
    /// The calls.
    Frames(Box<[CapturedFrame]>),
    /// The calls of an error made while a script asked for them.
    Sites(Box<[CallSite]>),
    /// The formatted text.
    Text(Rc<str>),
    /// What the script's `Error.prepareStackTrace` made.
    Made(Value),
}

impl ErrorStack {
    /// The `malloc` memory of it, its frames and its text.
    pub(crate) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + match self {
                Self::Frames(frames) => size_of_val::<[_]>(frames),
                Self::Sites(sites) => size_of_val::<[_]>(sites),
                Self::Text(text) => text.len(),
                Self::Made(_) => 0,
            }
            + 2 * crate::heap::external::BLOCK
    }

    /// The values it keeps alive.
    pub(crate) fn for_each_value(&self, mut each: impl FnMut(&Value)) {
        match self {
            Self::Sites(sites) => {
                for site in sites {
                    each(&site.this);
                    if let Some(function) = site.function {
                        each(&Value::Object(function));
                    }
                }
            }
            Self::Made(value) => each(value),
            Self::Frames(_) | Self::Text(_) => {}
        }
    }

    /// The frames, as call sites.
    fn sites(self) -> Vec<CallSite> {
        match self {
            Self::Sites(sites) => sites.into_vec(),
            Self::Frames(frames) => frames
                .into_iter()
                .map(|frame| CallSite {
                    frame,
                    this: Value::Undefined,
                    function: None,
                })
                .collect(),
            Self::Text(_) | Self::Made(_) => Vec::new(),
        }
    }
}

/// A rejection the tracker saw (see [`Runtime::take_rejections`]).
#[derive(Debug, Clone)]
pub struct TrackedRejection {
    /// The promise.
    pub promise: Value,
    /// Its rejection reason.
    pub reason: Value,
    /// `false`: rejected without a handler; `true`: a handler was added to a promise rejected
    /// without one.
    pub handled: bool,
    /// The async context it was rejected in (see [`Runtime::async_context`]).
    pub context: Value,
}

#[derive(Debug)]
struct Rejection {
    promise: Gc,
    reason: Value,
    handled: bool,
    context: Option<Gc>,
}

/// The rejection tracker's state.
#[derive(Debug, Default)]
pub(crate) struct RejectionTracker {
    enabled: bool,
    list: Vec<Rejection>,
}

impl RejectionTracker {
    pub(crate) fn mark(&self, heap: &mut Heap) {
        for rejection in &self.list {
            heap.mark(rejection.promise);
            heap.mark_value(&rejection.reason);
            if let Some(context) = rejection.context {
                heap.mark(context);
            }
        }
    }

    fn record(&mut self, rejection: Rejection) {
        if self.enabled && self.list.len() < MAX_TRACKED_REJECTIONS {
            self.list.push(rejection);
        }
    }
}

type Origin = dyn Fn(&str, u32) -> Option<(std::sync::Arc<str>, u32)>;

/// What [`Runtime::set_code_origin`] was given.
#[derive(Clone, Default)]
pub(crate) struct CodeOrigin(pub(crate) Option<Rc<Origin>>);

impl std::fmt::Debug for CodeOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CodeOrigin")
            .field(&self.0.is_some())
            .finish()
    }
}

/// Where code comes from that a tool made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePlace {
    /// The file, as stacks show it.
    pub file: std::sync::Arc<str>,
    /// Counted from 1.
    pub line: u32,
    /// Counted from 1, in UTF-16 code units.
    pub column: u32,
    /// What the code there is called in that file, if it has another name now.
    pub name: Option<std::sync::Arc<str>>,
}

type Mapped = dyn Fn(&str, u32, u32) -> Option<SourcePlace>;

/// What [`Runtime::set_source_maps`] was given.
#[derive(Clone, Default)]
pub(crate) struct SourceMaps(Option<Rc<Mapped>>);

impl std::fmt::Debug for SourceMaps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SourceMaps")
            .field(&self.0.is_some())
            .finish()
    }
}

/// Line starts (and checkpoints within long lines) of one source text.
#[derive(Debug)]
pub struct SourceIndex {
    source: std::sync::Arc<str>,
    /// (byte offset, zero-based line, zero-based UTF-16 column), ascending; every line start
    /// is one, so no line terminator lies between a mark and the next.
    marks: Vec<(u32, u32, u32)>,
}

impl SourceIndex {
    fn new(source: std::sync::Arc<str>) -> Self {
        let mut marks = vec![(0, 0, 0)];
        let (mut line, mut col, mut since) = (0u32, 0u32, 0usize);
        let mut at = 0;
        while at < source.len() {
            let end = source.len().min(at + CHECKPOINT_BYTES - since);
            let plain = plain_bytes(&source.as_bytes()[at..end]);
            at += plain;
            since += plain;
            col += to_u32(plain);
            if since < CHECKPOINT_BYTES {
                let Some(c) = source[at..].chars().next() else {
                    break;
                };
                at += c.len_utf8();
                if matches!(c, '\r' | '\n' | '\u{2028}' | '\u{2029}') {
                    at += usize::from(c == '\r' && source[at..].starts_with('\n'));
                    line += 1;
                    col = 0;
                    since = 0;
                    marks.push((to_u32(at), line, 0));
                    continue;
                }
                col += to_u32(c.len_utf16());
                since += c.len_utf8();
            }
            if since >= CHECKPOINT_BYTES {
                since = 0;
                marks.push((to_u32(at), line, col));
            }
        }
        Self { source, marks }
    }

    /// One-based (line, column) of a byte offset, the column in UTF-16 code units as V8 counts.
    fn position(&self, offset: u32) -> (u32, u32) {
        let at = self.marks.partition_point(|m| m.0 <= offset).max(1) - 1;
        let (start, line, col) = self.marks[at];
        let end = (offset as usize).min(self.source.len());
        let extra = self.source.get(start as usize..end).map_or(0, |s| {
            if s.is_ascii() {
                s.len()
            } else {
                s.encode_utf16().count()
            }
        });
        (line + 1, col + to_u32(extra) + 1)
    }
}

/// How many bytes at the start of `bytes` are ASCII characters that end no line: most of a script,
/// which is a megabyte for some.
fn plain_bytes(bytes: &[u8]) -> usize {
    let is_plain = |b: u8| !matches!(b, b'\n' | b'\r' | 0x80..);
    let (blocks, _) = bytes.as_chunks::<32>();
    // (All of a block are looked at, which takes an instruction or two.)
    let plain = blocks
        .iter()
        .take_while(|block| {
            block
                .iter()
                .fold(0, |other, &b| other | u8::from(!is_plain(b)))
                == 0
        })
        .count()
        * 32;
    let rest = &bytes[plain..];
    plain + rest.iter().take_while(|&&b| is_plain(b)).count()
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl Runtime {
    // ----- stacks -----

    /// `Error.stackTraceLimit` when it is a number (read without running getters); `None`
    /// (V8 then gives errors no stack) captures no frames, so `stack` is just the header, as
    /// the error stack accessor proposal requires a string.
    fn stack_trace_limit(limit: Option<Slot>) -> Option<usize> {
        let Slot::Data(v) = limit? else {
            return None;
        };
        let n = v.as_number()?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped first.
        Some(if n.is_nan() || n <= 0.0 {
            0
        } else if n >= 1e9 {
            usize::MAX
        } else {
            n as usize
        })
    }

    /// Leaves the functions of the script `name` out of the stack traces of errors created from
    /// now on: those of a host's own scripts say nothing to people.
    pub fn hide_in_stacks(&mut self, name: &str) {
        self.traces.hidden.insert(std::sync::Arc::from(name));
    }

    /// The name of the innermost running script and its line, counted from 1, without scripts
    /// whose name starts with `host`, hidden ones and code from `eval`.
    pub fn caller_place(&mut self, host: &str) -> Option<(String, u32)> {
        let frame = self.frames.iter().rev().find(|frame| {
            let name = frame.code.script_name();
            !name.is_empty()
                && &**name != "eval"
                && !name.starts_with(host)
                && !self.traces.hidden.contains(name)
        })?;
        let (code, pc) = (frame.code.clone(), to_u32(frame.pc.saturating_sub(1)));
        let (line, _) = self.code_position(&code, pc)?;
        Some((code.script_name().to_string(), line))
    }

    /// Captures the active frames for an error created now. With `skip_to`, frames above and
    /// including the topmost call of that function are left out (`Error.captureStackTrace`).
    pub(crate) fn capture_stack(&self, skip_to: Option<Gc>) -> ErrorStack {
        let (limit, prepare) = self.error_settings();
        let limit = Self::stack_trace_limit(limit).unwrap_or(0);
        let top = skip_to.map_or(self.frames.len(), |f| {
            self.frames
                .iter()
                .rposition(|fr| fr.callee == Some(f))
                .unwrap_or(0)
        });
        let frames = self.shown_frames(top).take(limit);
        if !self.wants_call_sites(prepare.as_ref()) {
            return ErrorStack::Frames(frames.map(CapturedFrame::of).collect());
        }
        ErrorStack::Sites(self.capture_sites(top, limit).collect())
    }

    /// The innermost `limit` of the first `top` frames, with what call sites tell.
    pub(crate) fn capture_sites(
        &self,
        top: usize,
        limit: usize,
    ) -> impl Iterator<Item = CallSite> + '_ {
        let sites = self.shown_frames(top).take(limit);
        sites.map(|frame| CallSite {
            frame: CapturedFrame::of(frame),
            this: frame.this.get(),
            function: frame.callee,
        })
    }

    /// The first `top` frames from the innermost on, without hidden scripts.
    fn shown_frames(&self, top: usize) -> impl Iterator<Item = &Frame> {
        let frames = self.frames[..top].iter().rev();
        frames.filter(|frame| !self.traces.hidden.contains(frame.code.script_name()))
    }

    /// The `stack` of error object `o`, made on first read; `None` when it has no captured
    /// stack.
    ///
    /// # Errors
    ///
    /// * Reading `name` or `message` for the header throws, or `Error.prepareStackTrace` does.
    pub(crate) fn error_stack(&mut self, o: Gc) -> JsResult<Option<Value>> {
        let stack = match &self.heap.obj(o).kind {
            ObjectKind::Error(Some(s)) => match &**s {
                ErrorStack::Text(text) => {
                    let text = text.clone();
                    return Ok(Some(Value::String(JsStr::from_text(
                        &*text,
                        &mut self.heap,
                    ))));
                }
                ErrorStack::Made(value) => return Ok(Some(value.clone())),
                captured => captured.clone(),
            },
            _ => return Ok(None),
        };
        let value = self.stack_value(o, stack)?;
        let known = match &value {
            Value::String(text) => ErrorStack::Text(Rc::from(self.string_text(*text))),
            value => ErrorStack::Made(value.clone()),
        };
        if let ObjectKind::Error(Some(s)) = &mut self.heap.obj_mut(o).kind {
            **s = known;
        }
        Ok(Some(value))
    }

    /// What `stack` is for `o` with the captured `stack`.
    fn stack_value(&mut self, o: Gc, stack: ErrorStack) -> JsResult<Value> {
        if let Some(prepare) = self.prepare_stack_trace()? {
            return self.prepared_stack(&prepare, o, stack.sites());
        }
        let mut text = self.error_header(o)?;
        let frames: Vec<&CapturedFrame> = match &stack {
            ErrorStack::Frames(frames) => frames.iter().collect(),
            ErrorStack::Sites(sites) => sites.iter().map(|site| &site.frame).collect(),
            ErrorStack::Text(_) | ErrorStack::Made(_) => Vec::new(),
        };
        let places = self.source_places(&frames);
        for (i, frame) in frames.into_iter().enumerate() {
            text.push_str("\n    at ");
            // What a function is called in the source is known where it is called.
            let caller = places.get(i + 1).and_then(Option::as_ref);
            let place = places.get(i).and_then(Option::as_ref);
            let place = place.map(|place| (place, caller.and_then(|one| one.name.as_deref())));
            self.format_frame(frame, place, &mut text);
        }
        Ok(Value::String(JsStr::from_text(text, &mut self.heap)))
    }

    /// `Error.prototype.toString`'s result for the stack header.
    pub(crate) fn error_header(&mut self, o: Gc) -> JsResult<String> {
        let name = self.get(o, names::NAME.into())?;
        let name = if name.is_undefined() {
            "Error".to_string()
        } else {
            self.to_string(&name)?.to_rust_string(&self.heap)
        };
        let msg = self.get(o, names::MESSAGE.into())?;
        let msg = if msg.is_undefined() {
            String::new()
        } else {
            self.to_string(&msg)?.to_rust_string(&self.heap)
        };
        Ok(match (name.is_empty(), msg.is_empty()) {
            (true, _) => msg,
            (_, true) => name,
            _ => format!("{name}: {msg}"),
        })
    }

    /// Where the source maps say that `frames` come from, if there are any.
    fn source_places(&mut self, frames: &[&CapturedFrame]) -> Vec<Option<SourcePlace>> {
        let Some(map) = self.traces.maps.0.clone() else {
            return Vec::new();
        };
        let mut place = |frame: &CapturedFrame| {
            let name = frame.code.script_name();
            if frame.is_eval() || name.is_empty() {
                return None;
            }
            let (line, column) = self.code_position(&frame.code, frame.pc)?;
            map(name, line, column)
        };
        frames.iter().map(|frame| place(frame)).collect()
    }

    /// Adds a line of a stack. `source` is where the frame comes from and what its function is
    /// called there, if a source map says so.
    fn format_frame(
        &mut self,
        frame: &CapturedFrame,
        source: Option<(&SourcePlace, Option<&str>)>,
        out: &mut String,
    ) {
        let own = || frame.code.name.to_rust_string();
        let mut name = source
            .and_then(|(_, name)| name)
            .map_or_else(own, str::to_string);
        if name.is_empty() && frame.is_eval() {
            name = "eval".into();
        }
        let place = match source {
            Some((place, _)) => format!("{}:{}:{}", place.file, place.line, place.column),
            None => self.frame_place(frame),
        };
        if frame.construct {
            if name.is_empty() {
                name = "<anonymous>".into();
            }
            out.push_str("new ");
        }
        if name.is_empty() {
            out.push_str(&place);
        } else {
            out.push_str(&name);
            out.push_str(" (");
            out.push_str(&place);
            out.push(')');
        }
    }

    /// The file, line and column of the call.
    pub(crate) fn frame_place(&mut self, frame: &CapturedFrame) -> String {
        let code = &frame.code;
        let file = if frame.is_eval() || code.script_name().is_empty() {
            "<anonymous>"
        } else {
            code.script_name()
        };
        match self.code_position(code, frame.pc) {
            Some((line, col)) => format!("{file}:{line}:{col}"),
            None => file.to_string(),
        }
    }

    /// The one-based (line, column) of instruction `pc` of `code`.
    pub(crate) fn code_position(&mut self, code: &FunctionCode, pc: u32) -> Option<(u32, u32)> {
        let offset = code
            .positions()
            .and_then(|p| p.at(pc))
            .unwrap_or(code.span.0);
        self.source_position(code, offset)
    }

    /// The one-based (line, column) where `code` starts.
    pub(crate) fn function_position(&mut self, code: &FunctionCode) -> Option<(u32, u32)> {
        self.source_position(code, code.span.0)
    }

    /// Lets stack traces show where the code of scripts comes from, if a host made it from other
    /// source: `origin` gets the name of a script and a byte offset in its code, and returns that
    /// source and the byte offset in it. Without a result, the code is the source.
    pub fn set_code_origin(
        &mut self,
        origin: impl Fn(&str, u32) -> Option<(std::sync::Arc<str>, u32)> + 'static,
    ) {
        self.traces.origin = CodeOrigin(Some(Rc::new(origin)));
    }

    /// Lets the stacks of errors show where code comes from that a tool made: `map` gets the name
    /// of a script, and a line and column in it, both counted from 1. It is asked when `stack` is
    /// read first. What `Error.prepareStackTrace` gets is about the code that runs.
    pub fn set_source_maps(
        &mut self,
        map: impl Fn(&str, u32, u32) -> Option<SourcePlace> + 'static,
    ) {
        self.traces.maps = SourceMaps(Some(Rc::new(map)));
    }

    fn source_position(&mut self, code: &FunctionCode, offset: u32) -> Option<(u32, u32)> {
        // A script that the host placed itself is no text it made.
        let placement = code.script.placement.as_deref();
        let origin = self.traces.origin.0.as_ref();
        let origin = origin.filter(|_| placement.is_none());
        let origin = origin.and_then(|origin| origin(code.script_name(), offset));
        let (source, offset) = match &origin {
            Some((source, offset)) => (source, *offset),
            None => (code.source()?, offset),
        };
        let cache = &mut self.traces.sources;
        let i = cache
            .iter()
            .position(|s| std::sync::Arc::ptr_eq(&s.source, source))
            .unwrap_or_else(|| {
                if cache.len() >= SOURCE_INDEX_CACHE {
                    cache.remove(0);
                }
                cache.push(SourceIndex::new(source.clone()));
                cache.len() - 1
            });
        let position = cache[i].position(offset);
        Some(placement.map_or(position, |placement| placement.position(position)))
    }

    /// `Error.captureStackTrace(target, constructorOpt)`: gives `target` a `stack`.
    ///
    /// # Errors
    ///
    /// * `target` is not an object, or formatting the header throws.
    pub(crate) fn capture_stack_trace(&mut self, target: &Value, skip: &Value) -> JsResult<()> {
        let Value::Object(o) = target else {
            return self.type_error("Error.captureStackTrace: invalid target");
        };
        let o = *o;
        let skip_to = skip.as_object().filter(|_| self.is_callable(skip));
        let stack = self.capture_stack(skip_to);
        let own = self.heap.obj(o).get_named(&self.shapes, names::STACK);
        let get = Some(self.intrinsics.error_stack_get);
        // (None, or that of an error from the start.)
        let is_ours = own.is_none_or(
            |(_, own)| matches!(own.slot, Slot::Accessor { get: one, .. } if one == get),
        );
        if is_ours && let ObjectKind::Error(slot) = &mut self.heap.obj_mut(o).kind {
            crate::heap::external::note(stack.heap_bytes());
            *slot = Some(Box::new(stack));
            if self.get_own_property(o, names::STACK.into())?.is_none() && self.is_extensible(o)? {
                self.add_own_stack(o);
            }
            return Ok(());
        }
        let value = self.stack_value(o, stack)?;
        let desc = crate::runtime::ops::PropDesc {
            value: Some(value),
            writable: Some(true),
            enumerable: Some(false),
            configurable: Some(true),
            ..crate::runtime::ops::PropDesc::default()
        };
        self.define_own_property(o, PropertyKey::Atom(names::STACK), desc)?;
        Ok(())
    }

    /// Whether a script that assigns `stack` of an error replaces what was captured, with any
    /// value, as in V8 (off by default). The proposal for the accessor, which test262 checks, asks
    /// for an own enumerable property and a string.
    ///
    /// Errors made from then on have `stack` as their own property, too, which hides one of their
    /// class: an accessor that is not enumerable, before all others. `Error.prototype` has none then
    /// (in this realm, and those made from then on).
    pub fn set_stacks_replaced(&mut self, replaced: bool) {
        self.traces.are_replaced = replaced;
        self.place_stack();
    }

    /// Gives `Error.prototype` the accessor `stack`, or takes it away if errors have their own.
    pub(crate) fn place_stack(&mut self) {
        let prototype = self.intrinsics.error_prototype;
        if self.traces.are_replaced {
            let prototype = self.heap.obj_mut(prototype);
            prototype.remove_named(&self.shapes, names::STACK);
        } else {
            self.define_stack(prototype);
        }
    }

    fn define_stack(&mut self, o: Gc) {
        let own = &self.intrinsics;
        let (get, set) = (Some(own.error_stack_get), Some(own.error_stack_set));
        self.define_accessor(o, names::STACK.into(), get, set, crate::shape::CONFIGURABLE);
    }

    /// Gives the new error `o` a `stack` of its own, if the host wants them.
    pub(crate) fn add_own_stack(&mut self, o: Gc) {
        if self.traces.are_replaced {
            self.define_stack(o);
        }
    }

    /// The error whose stack `stack` of `o` is: with stacks of their own, what inherits from an
    /// error has that of the error.
    pub(crate) fn stack_holder(&self, o: Gc) -> Gc {
        let mut at = self.traces.are_replaced.then_some(o);
        while let Some(holder) = at {
            let object = self.heap.obj(holder);
            if matches!(object.kind, ObjectKind::Error(_)) {
                return holder;
            }
            at = object.proto;
        }
        o
    }

    /// The `Error.prototype.stack` setter (`SetterThatIgnoresPrototypeProperties` of the
    /// error stack accessor proposal): an own data property on the receiver.
    ///
    /// # Errors
    ///
    /// * The receiver is not an object or is `Error.prototype`, the value is not a string, or
    ///   the property cannot be created or set.
    ///
    /// See [`Self::set_stacks_replaced`] for hosts that want what V8 does.
    pub(crate) fn set_error_stack(&mut self, this: &Value, v: Value) -> JsResult<()> {
        let Value::Object(o) = this else {
            return self.type_error("Error.prototype.stack setter called on non-object");
        };
        let o = self.stack_holder(*o);
        if self.traces.are_replaced
            && let ObjectKind::Error(slot) = &mut self.heap.obj_mut(o).kind
        {
            let stack = ErrorStack::Made(v);
            crate::heap::external::note(stack.heap_bytes());
            *slot = Some(Box::new(stack));
            return Ok(());
        }
        if !matches!(v, Value::String(_)) && !self.traces.are_replaced {
            return self.type_error("Error.prototype.stack must be set to a string");
        }
        if o == self.intrinsics.error_prototype {
            return self.type_error("Cannot set stack on Error.prototype");
        }
        let key = PropertyKey::Atom(names::STACK);
        if self.get_own_property(o, key)?.is_none() {
            self.create_data_property_or_throw(o, key, v)?;
        } else if !self.set(o, key, v, this)? {
            return self.type_error("Cannot assign to read only property 'stack'");
        }
        Ok(())
    }

    // ----- rejections -----

    /// Turns `HostPromiseRejectionTracker` recording on or off (off by default). While on, the
    /// host should call [`Runtime::take_rejections`] after each microtask checkpoint.
    pub fn set_rejection_tracking(&mut self, enabled: bool) {
        self.rejections.enabled = enabled;
        if !enabled {
            self.rejections.list.clear();
        }
    }

    /// The rejections tracked since the last call, in order (at most a thousand are kept).
    pub fn take_rejections(&mut self) -> Vec<TrackedRejection> {
        std::mem::take(&mut self.rejections.list)
            .into_iter()
            .map(|rejection| TrackedRejection {
                promise: Value::Object(rejection.promise),
                reason: rejection.reason,
                handled: rejection.handled,
                context: rejection.context.map_or(Value::Undefined, Value::Object),
            })
            .collect()
    }

    /// `HostPromiseRejectionTracker(promise, operation)`.
    pub(crate) fn track_rejection(&mut self, promise: Gc, reason: &Value, handled: bool) {
        if self.rejections.enabled {
            self.rejections.record(Rejection {
                promise,
                reason: reason.clone(),
                handled,
                context: self.async_context,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SourceIndex;

    #[test]
    fn positions_count_lines_and_utf16_columns() {
        let idx = SourceIndex::new(std::sync::Arc::from("ab\ncd\r\nef\u{2028}g\u{1F600}h"));
        assert_eq!(idx.position(0), (1, 1));
        assert_eq!(idx.position(1), (1, 2));
        assert_eq!(idx.position(3), (2, 1));
        assert_eq!(idx.position(7), (3, 1));
        // After the U+2028 (3 bytes): "g" then a surrogate pair then "h".
        assert_eq!(idx.position(12), (4, 1));
        assert_eq!(idx.position(17), (4, 4));
    }

    #[test]
    fn long_lines_use_checkpoints() {
        let src: String = "é".repeat(10_000);
        let idx = SourceIndex::new(std::sync::Arc::from(src.as_str()));
        assert!(idx.marks.len() > 2);
        assert_eq!(idx.position(2 * 9_000), (1, 9_001));
    }

    /// The same as counting from the start, wherever lines, blocks and checkpoints end.
    #[test]
    fn positions_are_those_of_counting() {
        let mut source = String::new();
        let mut random = 7_u32;
        while source.len() < 30_000 {
            random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let text = ["\n", "\r", "\r\n", "\u{2029}", "é", "\u{1F600}"];
            source.push_str(&"x".repeat((random >> 16) as usize % 90));
            if random.is_multiple_of(3) {
                source.push_str(text[(random >> 8) as usize % text.len()]);
            }
            if random.is_multiple_of(97) {
                source.push_str(&"y".repeat(9_000));
            }
        }
        let index = SourceIndex::new(std::sync::Arc::from(source.as_str()));
        let (mut line, mut col) = (1, 1);
        let mut before = ' ';
        for (at, c) in source.char_indices() {
            if before == '\r' && c == '\n' {
                // (The line ends after it.)
                (line, col) = (line - 1, 0);
            }
            if col > 0 {
                let at = u32::try_from(at).unwrap();
                assert_eq!(index.position(at), (line, col), "at {at}");
            }
            col += u32::try_from(c.len_utf16()).unwrap();
            if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                (line, col) = (line + 1, 1);
            }
            before = c;
        }
    }
}
