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
use crate::runtime::Runtime;
use crate::shape::ACCESSOR;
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
struct CapturedFrame {
    code: Rc<FunctionCode>,
    pc: u32,
    construct: bool,
}

/// An error object's stack trace: captured frames until first read, then the formatted text.
#[derive(Debug, Clone)]
pub struct ErrorStack {
    frames: Box<[CapturedFrame]>,
    text: Option<Rc<str>>,
}

impl ErrorStack {
    /// The `malloc` memory of it, its frames and its text.
    pub(crate) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + self.frames.len() * size_of::<CapturedFrame>()
            + self.text.as_ref().map_or(0, |t| t.len())
            + 2 * crate::heap::external::BLOCK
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
}

/// The rejection tracker's state.
#[derive(Debug, Default)]
pub(crate) struct RejectionTracker {
    enabled: bool,
    list: Vec<(Gc, Value, bool)>,
}

impl RejectionTracker {
    pub(crate) fn mark(&self, heap: &mut Heap) {
        for (p, r, _) in &self.list {
            heap.mark(*p);
            heap.mark_value(r);
        }
    }

    fn record(&mut self, promise: Gc, reason: Value, handled: bool) {
        if self.enabled && self.list.len() < MAX_TRACKED_REJECTIONS {
            self.list.push((promise, reason, handled));
        }
    }
}

/// Line starts (and checkpoints within long lines) of one source text.
#[derive(Debug)]
pub(crate) struct SourceIndex {
    source: std::sync::Arc<str>,
    /// (byte offset, zero-based line, zero-based UTF-16 column), ascending; every line start
    /// is one, so no line terminator lies between a mark and the next.
    marks: Vec<(u32, u32, u32)>,
}

impl SourceIndex {
    fn new(source: std::sync::Arc<str>) -> Self {
        let mut marks = vec![(0, 0, 0)];
        let (mut line, mut col, mut since) = (0u32, 0u32, 0usize);
        let mut chars = source.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            let terminator = match c {
                '\r' => {
                    if chars.peek().is_some_and(|&(_, n)| n == '\n') {
                        chars.next();
                    }
                    true
                }
                '\n' | '\u{2028}' | '\u{2029}' => true,
                _ => false,
            };
            if terminator {
                line += 1;
                col = 0;
                since = 0;
                let next = chars.peek().map_or(source.len(), |&(j, _)| j);
                marks.push((to_u32(next), line, 0));
                continue;
            }
            col += to_u32(c.len_utf16());
            since += c.len_utf8();
            if since >= CHECKPOINT_BYTES {
                since = 0;
                marks.push((to_u32(i + c.len_utf8()), line, col));
            }
        }
        Self { source, marks }
    }

    /// One-based (line, column) of a byte offset, the column in UTF-16 code units as V8 counts.
    fn position(&self, offset: u32) -> (u32, u32) {
        let at = self.marks.partition_point(|m| m.0 <= offset).max(1) - 1;
        let (start, line, col) = self.marks[at];
        let end = (offset as usize).min(self.source.len());
        let extra = self
            .source
            .get(start as usize..end)
            .map_or(0, |s| s.encode_utf16().count());
        (line + 1, col + to_u32(extra) + 1)
    }
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl Runtime {
    // ----- stacks -----

    /// `Error.stackTraceLimit` when it is a number (read without running getters); `None`
    /// (V8 then gives errors no stack) captures no frames, so `stack` is just the header, as
    /// the error stack accessor proposal requires a string.
    fn stack_trace_limit(&self) -> Option<usize> {
        let e = self.intrinsics.error;
        let (_, p) = self
            .heap
            .obj(e)
            .get_named(&self.shapes, names::STACK_TRACE_LIMIT)?;
        if p.attrs & ACCESSOR != 0 {
            return None;
        }
        let Slot::Data(v) = p.slot else {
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
        self.hidden_scripts.insert(std::sync::Arc::from(name));
    }

    /// Captures the active frames for an error created now. With `skip_to`, frames above and
    /// including the topmost call of that function are left out (`Error.captureStackTrace`).
    pub(crate) fn capture_stack(&self, skip_to: Option<Gc>) -> ErrorStack {
        let limit = self.stack_trace_limit().unwrap_or(0);
        let top = skip_to.map_or(self.frames.len(), |f| {
            self.frames
                .iter()
                .rposition(|fr| fr.callee == Some(f))
                .unwrap_or(0)
        });
        let frames = self.frames[..top]
            .iter()
            .rev()
            .filter(|fr| !self.hidden_scripts.contains(fr.code.script_name()))
            .take(limit)
            .map(|fr| CapturedFrame {
                code: fr.code.clone(),
                pc: to_u32(fr.pc.saturating_sub(1)),
                construct: fr.construct,
            })
            .collect();
        ErrorStack { frames, text: None }
    }

    /// The `stack` text of error object `o`, formatted on first read; `None` when it has no
    /// captured stack.
    ///
    /// # Errors
    ///
    /// * Reading `name` or `message` for the header throws.
    pub(crate) fn error_stack_text(&mut self, o: Gc) -> JsResult<Option<Rc<str>>> {
        let frames = match &self.heap.obj(o).kind {
            ObjectKind::Error(Some(s)) => match &s.text {
                Some(t) => return Ok(Some(t.clone())),
                None => s.frames.clone(),
            },
            _ => return Ok(None),
        };
        let header = self.error_header(o)?;
        let text: Rc<str> = Rc::from(self.format_stack(&header, &frames));
        if let ObjectKind::Error(Some(s)) = &mut self.heap.obj_mut(o).kind {
            s.text = Some(text.clone());
            s.frames = Box::default();
        }
        Ok(Some(text))
    }

    /// `Error.prototype.toString`'s result for the stack header.
    fn error_header(&mut self, o: Gc) -> JsResult<String> {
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

    fn format_stack(&mut self, header: &str, frames: &[CapturedFrame]) -> String {
        let mut out = String::from(header);
        for f in frames {
            out.push_str("\n    at ");
            let code = &f.code;
            let eval = &**code.script_name() == "eval";
            let file = if eval || code.script_name().is_empty() {
                "<anonymous>"
            } else {
                code.script_name()
            };
            let mut name = code.name.to_rust_string();
            if name.is_empty() && eval {
                name = "eval".into();
            }
            let location = match self.code_position(code, f.pc) {
                Some((line, col)) => format!("{file}:{line}:{col}"),
                None => file.to_string(),
            };
            if f.construct {
                if name.is_empty() {
                    name = "<anonymous>".into();
                }
                out.push_str("new ");
            }
            if name.is_empty() {
                out.push_str(&location);
            } else {
                out.push_str(&name);
                out.push_str(" (");
                out.push_str(&location);
                out.push(')');
            }
        }
        out
    }

    /// The one-based (line, column) of instruction `pc` of `code`.
    fn code_position(&mut self, code: &FunctionCode, pc: u32) -> Option<(u32, u32)> {
        let source = code.source()?;
        let offset = code
            .positions()
            .and_then(|p| p.at(pc))
            .unwrap_or(code.span.0);
        let cache = &mut self.source_index;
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
        Some(cache[i].position(offset))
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
        let has_own = self
            .heap
            .obj(o)
            .get_named(&self.shapes, names::STACK)
            .is_some();
        if !has_own && let ObjectKind::Error(slot) = &mut self.heap.obj_mut(o).kind {
            crate::heap::external::note(stack.heap_bytes());
            *slot = Some(Box::new(stack));
            return Ok(());
        }
        let header = self.error_header(o)?;
        let text = self.format_stack(&header, &stack.frames);
        let desc = crate::runtime::ops::PropDesc {
            value: Some(Value::String(JsStr::from_text(text, &mut self.heap))),
            writable: Some(true),
            enumerable: Some(false),
            configurable: Some(true),
            ..crate::runtime::ops::PropDesc::default()
        };
        self.define_own_property(o, PropertyKey::Atom(names::STACK), desc)?;
        Ok(())
    }

    /// The `Error.prototype.stack` setter (`SetterThatIgnoresPrototypeProperties` of the
    /// error stack accessor proposal): an own data property on the receiver.
    ///
    /// # Errors
    ///
    /// * The receiver is not an object or is `Error.prototype`, the value is not a string, or
    ///   the property cannot be created or set.
    pub(crate) fn set_error_stack(&mut self, this: &Value, v: Value) -> JsResult<()> {
        let Value::Object(o) = this else {
            return self.type_error("Error.prototype.stack setter called on non-object");
        };
        let o = *o;
        if !matches!(v, Value::String(_)) {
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
            .map(|(p, reason, handled)| TrackedRejection {
                promise: Value::Object(p),
                reason,
                handled,
            })
            .collect()
    }

    /// `HostPromiseRejectionTracker(promise, operation)`.
    pub(crate) fn track_rejection(&mut self, promise: Gc, reason: &Value, handled: bool) {
        if self.rejections.enabled {
            self.rejections.record(promise, reason.clone(), handled);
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
}
