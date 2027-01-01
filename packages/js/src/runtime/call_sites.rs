//! `Error.prepareStackTrace(error, callSites)`: V8's API to make `error.stack` from the calls
//! themselves, which libraries use to learn where they were called from.
//!
//! While no script set the function, errors record no more than for the text of a stack (see
//! [`super::diagnostics`]). While one is set, each frame also keeps its `this` and its function,
//! and the first read of `stack` calls it with an array of call sites: objects whose methods
//! answer from the captured frame when they are asked.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::atoms::names;
use crate::object::{NativeFnPtr, NativeImpl, ObjectKind, Slot};
use crate::runtime::Runtime;
use crate::runtime::diagnostics::{CapturedFrame, CodeOrigin, SourceIndex, SourceMaps};
use crate::shape::{CONFIGURABLE, ShapeId, WRITABLE};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Value};

/// The name a script sets, which is interned only then.
const PREPARE: &str = "prepareStackTrace";

/// Prototypes looked at for the name of a method or a constructor.
const MAX_PROTOTYPES: usize = 1000;

/// A frame with what only call sites tell.
#[derive(Debug, Clone)]
pub struct CallSite {
    pub(crate) frame: CapturedFrame,
    /// `undefined` too for an error that was created before a script asked for call sites.
    pub(crate) this: Value,
    pub(crate) function: Option<Gc>,
}

/// A call that runs, as [`Runtime::running_calls`] tells of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningCall {
    /// The name of the function; empty if it has none.
    pub function: String,
    /// The name of its script; empty for code from `eval`.
    pub script: Arc<str>,
    /// The line of the call, from 1.
    pub line: u32,
    /// The column of the call, from 1.
    pub column: u32,
}

/// Where `Error`'s own properties are that creating an error reads, for its shape.
#[derive(Debug, Clone, Copy)]
pub struct ErrorSlots {
    shape: ShapeId,
    limit: Option<u32>,
    prepare: Option<u32>,
}

impl Default for ErrorSlots {
    /// Those of no shape.
    fn default() -> Self {
        Self {
            shape: ShapeId::MAX,
            limit: None,
            prepare: None,
        }
    }
}

/// What a runtime keeps for the stacks of errors.
#[derive(Debug, Default)]
pub struct StackTraces {
    /// How many bytes of source were parsed again to word errors (see `runtime::callee`).
    pub parsed_again: usize,
    /// The latest messages worded so.
    pub(crate) worded: std::collections::VecDeque<super::callee::Worded>,
    /// Line tables of the sources positions were last asked for.
    pub(crate) sources: Vec<SourceIndex>,
    /// Where code comes from that is not source itself.
    pub(crate) origin: CodeOrigin,
    /// See [`Runtime::set_source_maps`].
    pub(crate) maps: SourceMaps,
    /// The scripts whose functions stacks leave out ([`Runtime::hide_in_stacks`]).
    pub(crate) hidden: BTreeSet<Arc<str>>,
    slots: Cell<ErrorSlots>,
    /// `Error.prepareStackTrace` is running.
    preparing: bool,
    /// See [`Runtime::set_stacks_replaced`].
    pub(crate) are_replaced: bool,
    /// The prototype of call sites, once there are any.
    pub(crate) prototype: Option<Gc>,
}

/// The call site a method was called on.
fn site(rt: &mut Runtime, this: &Value) -> JsResult<CallSite> {
    if let Value::Object(o) = this
        && let ObjectKind::CallSite(site) = &rt.heap.obj(*o).kind
    {
        return Ok((**site).clone());
    }
    rt.type_error("CallSite method called on an object that is not a call site")
}

macro_rules! methods {
    ($(($name:literal, $answer:expr)),* $(,)?) => {
        &[$(($name, |rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>| {
            let site = site(rt, this)?;
            let answer: fn(&mut Runtime, &CallSite) -> JsResult<Value> = $answer;
            answer(rt, &site)
        })),*]
    };
}

const METHODS: &[(&str, NativeFnPtr)] = methods![
    ("getThis", |rt, site| Ok(rt.site_this(site))),
    ("getTypeName", |rt, site| {
        let name = rt.site_type_name(site)?;
        Ok(rt.text_or_null(name))
    }),
    ("getFunction", |_, site| Ok(match site.function {
        Some(function) if !site.frame.code.strict() => Value::Object(function),
        _ => Value::Undefined,
    })),
    ("getFunctionName", |rt, site| {
        let name = rt.site_function_name(site)?;
        Ok(rt.text_or_null(name))
    }),
    ("getMethodName", |rt, site| {
        let name = rt.site_method_name(site)?;
        Ok(rt.text_or_null(name))
    }),
    ("getFileName", |rt, site| Ok(rt.site_script(site))),
    ("getScriptNameOrSourceURL", |rt, site| Ok(
        rt.site_script(site)
    )),
    ("getLineNumber", |rt, site| {
        let at = rt.code_position(&site.frame.code, site.frame.pc);
        Ok(at.map_or(Value::Null, |(line, _)| Value::from(line)))
    }),
    ("getColumnNumber", |rt, site| {
        let at = rt.code_position(&site.frame.code, site.frame.pc);
        Ok(at.map_or(Value::Null, |(_, column)| Value::from(column)))
    }),
    ("getEnclosingLineNumber", |rt, site| {
        let at = rt.function_position(&site.frame.code);
        Ok(at.map_or(Value::Null, |(line, _)| Value::from(line)))
    }),
    ("getEnclosingColumnNumber", |rt, site| {
        let at = rt.function_position(&site.frame.code);
        Ok(at.map_or(Value::Null, |(_, column)| Value::from(column)))
    }),
    ("getPosition", |_, site| Ok(Value::from(
        site.frame.units_before()
    ))),
    ("getEvalOrigin", |rt, site| Ok(if site.frame.is_eval() {
        Value::String(JsStr::from_text("eval", &mut rt.heap))
    } else {
        Value::Undefined
    })),
    ("getPromiseIndex", |_, _| Ok(Value::Null)),
    ("isToplevel", |rt, site| Ok(Value::Bool(
        rt.site_is_toplevel(site)
    ))),
    ("isEval", |_, site| Ok(Value::Bool(site.frame.is_eval()))),
    ("isConstructor", |_, site| Ok(Value::Bool(
        site.frame.construct
    ))),
    ("isNative", |_, _| Ok(Value::Bool(false))),
    ("isAsync", |_, _| Ok(Value::Bool(false))),
    ("isPromiseAll", |_, _| Ok(Value::Bool(false))),
    ("toString", |rt, site| {
        let text = rt.site_text(site)?;
        Ok(Value::String(JsStr::from_text(text, &mut rt.heap)))
    }),
];

fn illegal_constructor(
    rt: &mut Runtime,
    _: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    rt.type_error("Illegal constructor")
}

/// What [`Runtime::offer_prepare_stack_trace`] sets: the text the engine makes itself.
fn default_prepare(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let mut text = match args.first() {
        Some(Value::Object(error)) => rt.error_header(*error)?,
        other => {
            let shown = rt.to_string(other.unwrap_or(&Value::Undefined))?;
            rt.string_text(shown)
        }
    };
    let sites = args.get(1).cloned().unwrap_or_default();
    for site in rt.list_from_array_like(&sites)? {
        let site = rt.to_string(&site)?;
        text.push_str("\n    at ");
        text.push_str(&rt.string_text(site));
    }
    Ok(Value::String(JsStr::from_text(text, &mut rt.heap)))
}

/// Whether V8 writes `name` after the name of the type.
fn is_plain_name(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}

impl Runtime {
    /// Gives `Error` a `prepareStackTrace` that makes the text errors have without one, as Node
    /// has. While it is the one set, errors cost what they cost without any.
    pub fn offer_prepare_stack_trace(&mut self) {
        let error = self.intrinsics.error;
        let key = self.key(PREPARE);
        let prepare = self.native_fn("ErrorPrepareStackTrace", 2, default_prepare, false);
        self.define_value(error, key, Value::Object(prepare), WRITABLE | CONFIGURABLE);
    }

    /// The innermost `count` calls that run now, without hidden scripts
    /// ([`Self::hide_in_stacks`]). Neither `Error.stackTraceLimit` nor `Error.prepareStackTrace`
    /// has a say in it, and no script runs for it.
    ///
    /// # Errors
    ///
    /// * The time for the script is over.
    pub fn running_calls(&mut self, count: usize) -> JsResult<Vec<RunningCall>> {
        let sites: Vec<_> = self.capture_sites(self.frames.len(), count).collect();
        let mut calls = Vec::with_capacity(sites.len());
        for site in sites {
            let code = &site.frame.code;
            let (line, column) = self.code_position(code, site.frame.pc).unwrap_or_default();
            let is_eval = site.frame.is_eval();
            let script = if is_eval {
                "".into()
            } else {
                code.script_name().clone()
            };
            let function = self.site_function_name(&site)?.unwrap_or_default();
            calls.push(RunningCall {
                function,
                script,
                line,
                column,
            });
        }
        Ok(calls)
    }

    /// The slots of `Error`'s own properties, found anew only when its shape changed; `None`
    /// when it has too many properties for a shape.
    fn error_slots(&self) -> Option<ErrorSlots> {
        let error = self.heap.obj(self.intrinsics.error);
        let shape = error.shape()?;
        let known = self.traces.slots.get();
        if known.shape == shape {
            return Some(known);
        }
        let slot = |name| self.shapes.lookup(shape, name).map(|(slot, _)| slot);
        let slots = ErrorSlots {
            shape,
            limit: slot(names::STACK_TRACE_LIMIT),
            prepare: self.atoms.known(PREPARE).and_then(slot),
        };
        self.traces.slots.set(slots);
        Some(slots)
    }

    /// The slots of `Error.stackTraceLimit` and `Error.prepareStackTrace`. A context without a
    /// function of its own for the latter has that of the first realm, as in Node.
    pub(crate) fn error_settings(&self) -> (Option<Slot>, Option<Slot>) {
        let (limit, prepare) = self.own_error_settings();
        if self.wants_call_sites(prepare.as_ref()) {
            return (limit, prepare);
        }
        let main = self.main_error().and_then(|error| {
            let prepare = self.atoms.known(PREPARE)?;
            let (_, p) = self.heap.obj(error).get_named(&self.shapes, prepare)?;
            Some(p.slot)
        });
        (limit, main.or(prepare))
    }

    /// In a context, the `Error` of the first realm.
    fn main_error(&self) -> Option<Gc> {
        self.sandbox_of(self.global)?;
        let main = self.realms.first()?.as_ref()?;
        Some(main.intrinsics.error)
    }

    fn own_error_settings(&self) -> (Option<Slot>, Option<Slot>) {
        let error = self.heap.obj(self.intrinsics.error);
        if let Some(slots) = self.error_slots() {
            let at = |slot: Option<u32>| slot.and_then(|slot| error.slot_at(slot));
            return (at(slots.limit), at(slots.prepare));
        }
        let find = |name| error.get_named(&self.shapes, name).map(|(_, p)| p.slot);
        (
            find(names::STACK_TRACE_LIMIT),
            self.atoms.known(PREPARE).and_then(find),
        )
    }

    /// Whether `value` is a function a script set as `Error.prepareStackTrace`.
    fn is_prepare(&self, value: &Value) -> bool {
        let Value::Object(function) = value else {
            return false;
        };
        let function = &self.heap.obj(*function);
        let default = matches!(&function.kind, ObjectKind::Native(native)
            if matches!(native.imp, NativeImpl::Builtin(f)
                if std::ptr::fn_addr_eq(f, default_prepare as NativeFnPtr)));
        function.is_callable() && !default
    }

    /// Whether errors created now will be asked for their call sites, as far as can be told from
    /// what `Error.prepareStackTrace` has, without running script.
    pub(crate) fn wants_call_sites(&self, prepare: Option<&Slot>) -> bool {
        match prepare {
            Some(Slot::Data(value)) => self.is_prepare(&value.get()),
            Some(Slot::Accessor { .. }) => true,
            _ => false,
        }
    }

    /// `Error.prepareStackTrace`; `None` when none is set, or when it is already running: errors
    /// within it have a text.
    pub(crate) fn prepare_stack_trace(&mut self) -> JsResult<Option<Value>> {
        if self.traces.preparing || self.error_settings().1.is_none() {
            return Ok(None);
        }
        let key = self.key(PREPARE);
        for holder in [Some(self.intrinsics.error), self.main_error()] {
            let Some(holder) = holder else { continue };
            let prepare = self.get(holder, key)?;
            if self.is_prepare(&prepare) {
                return Ok(Some(prepare));
            }
        }
        Ok(None)
    }

    /// What `prepare` makes of `sites` as the `stack` of `error`.
    pub(crate) fn prepared_stack(
        &mut self,
        prepare: &Value,
        error: Gc,
        sites: Vec<CallSite>,
    ) -> JsResult<Value> {
        let prototype = self.call_site_prototype();
        // Within a native function, so every object made here stays alive.
        let mut objects = Vec::new();
        for site in sites {
            let kind = ObjectKind::CallSite(Box::new(site));
            objects.push(Value::Object(self.new_object_with(Some(prototype), kind)));
        }
        let sites = self.new_array(objects);
        self.traces.preparing = true;
        let made = self.call(
            prepare,
            &Value::Object(self.intrinsics.error),
            &[Value::Object(error), Value::Object(sites)],
        );
        self.traces.preparing = false;
        made
    }

    /// The prototype of call sites, made when a script first gets one.
    fn call_site_prototype(&mut self) -> Gc {
        if let Some(prototype) = self.traces.prototype {
            return prototype;
        }
        let above = self.intrinsics.object_prototype;
        let prototype = self.new_object_with(Some(above), ObjectKind::Ordinary);
        for (name, method) in METHODS {
            self.define_method(prototype, name, 0, *method);
        }
        let constructor = self.native_fn("CallSite", 0, illegal_constructor, false);
        self.define_value(
            prototype,
            names::CONSTRUCTOR.into(),
            Value::Object(constructor),
            WRITABLE | CONFIGURABLE,
        );
        self.define_value(
            constructor,
            names::PROTOTYPE.into(),
            Value::Object(prototype),
            0,
        );
        self.traces.prototype = Some(prototype);
        prototype
    }

    fn text_or_null(&mut self, text: Option<String>) -> Value {
        text.map_or(Value::Null, |text| {
            Value::String(JsStr::from_text(text, &mut self.heap))
        })
    }

    /// The `this` of a sloppy function; a strict one keeps it to itself.
    fn site_this(&mut self, site: &CallSite) -> Value {
        if site.function.is_none() || site.frame.code.strict() {
            return Value::Undefined;
        }
        match &site.this {
            Value::Empty => Value::Undefined,
            Value::Undefined | Value::Null => Value::Object(self.intrinsics.global),
            Value::Object(_) => site.this.clone(),
            primitive => self
                .to_object(primitive)
                .map_or(Value::Undefined, Value::Object),
        }
    }

    fn site_is_toplevel(&self, site: &CallSite) -> bool {
        match &site.this {
            Value::Object(this) => *this == self.intrinsics.global,
            Value::Undefined | Value::Null => !site.frame.construct,
            _ => false,
        }
    }

    fn site_script(&mut self, site: &CallSite) -> Value {
        let name = site.frame.code.script_name();
        if site.frame.is_eval() || name.is_empty() {
            return Value::Undefined;
        }
        let name = name.clone();
        Value::String(JsStr::from_text(&*name, &mut self.heap))
    }

    /// The string a data property of `object` itself has.
    fn own_text(&mut self, object: Gc, key: PropertyKey) -> JsResult<Option<String>> {
        if matches!(self.heap.obj(object).kind, ObjectKind::Proxy(_)) {
            return Ok(None);
        }
        let own = self.get_own_property(object, key)?;
        Ok(match own.and_then(|own| own.value) {
            Some(Value::String(text)) => {
                Some(self.string_text(text)).filter(|text| !text.is_empty())
            }
            _ => None,
        })
    }

    fn site_function_name(&mut self, site: &CallSite) -> JsResult<Option<String>> {
        if let Some(function) = site.function
            && let Some(name) = self.own_text(function, names::NAME.into())?
        {
            return Ok(Some(name));
        }
        let name = site.frame.code.name.to_rust_string();
        Ok(if !name.is_empty() {
            Some(name)
        } else if site.frame.is_eval() {
            Some("eval".to_string())
        } else {
            None
        })
    }

    /// The object whose prototypes say what kind of object `this` is.
    fn site_receiver(&mut self, site: &CallSite) -> JsResult<Option<Gc>> {
        if site.frame.construct || self.site_is_toplevel(site) {
            return Ok(None);
        }
        match &site.this {
            Value::Empty => Ok(None),
            this => self.to_object(this).map(Some),
        }
    }

    /// The name of the class of `this`, without running script.
    fn site_type_name(&mut self, site: &CallSite) -> JsResult<Option<String>> {
        let Some(receiver) = self.site_receiver(site)? else {
            return Ok(None);
        };
        let value = Value::Object(receiver);
        let kind = self.object_type(&value);
        if kind == "Proxy" {
            return Ok(Some(kind.to_string()));
        }
        if self.heap.obj(receiver).is_callable()
            && let Some(name) = self.own_text(receiver, names::NAME.into())?
        {
            return Ok(Some(name));
        }
        let mut tag = self.own_text(receiver, crate::atoms::symbols::TO_STRING_TAG.into())?;
        let mut above = self.heap.obj(receiver).proto;
        for _ in 0..MAX_PROTOTYPES {
            let Some(holder) = above else { break };
            if matches!(self.heap.obj(holder).kind, ObjectKind::Proxy(_)) {
                break;
            }
            let own = self.get_own_property(holder, names::CONSTRUCTOR.into())?;
            if let Some(Value::Object(constructor)) = own.and_then(|own| own.value)
                && self.heap.obj(constructor).is_callable()
                && let Some(name) = self.own_text(constructor, names::NAME.into())?
            {
                return Ok(Some(tag.filter(|_| name == "Object").unwrap_or(name)));
            }
            if tag.is_none() {
                tag = self.own_text(holder, crate::atoms::symbols::TO_STRING_TAG.into())?;
            }
            above = self.heap.obj(holder).proto;
        }
        Ok(Some(tag.unwrap_or_else(|| {
            if kind.is_empty() { "Object" } else { kind }.to_string()
        })))
    }

    /// The name of the property of `this` that holds the function: its own name if that is one,
    /// or else the only one there is.
    fn site_method_name(&mut self, site: &CallSite) -> JsResult<Option<String>> {
        let (Some(receiver), Some(function)) = (self.site_receiver(site)?, site.function) else {
            return Ok(None);
        };
        let mut chain = Vec::new();
        let mut at = Some(receiver);
        while let Some(holder) = at {
            let object = self.heap.obj(holder);
            if matches!(object.kind, ObjectKind::Proxy(_)) || chain.len() == MAX_PROTOTYPES {
                break;
            }
            at = object.proto;
            chain.push(holder);
        }
        if let Some(name) = self.site_function_name(site)? {
            let name = name
                .strip_prefix("get ")
                .or_else(|| name.strip_prefix("set "))
                .unwrap_or(&name);
            let key = self.key(name);
            for holder in &chain {
                if self.holds(*holder, key, function)? {
                    return Ok(Some(name.to_string()));
                }
            }
        }
        let mut found = None;
        for holder in chain {
            for key in self.ordinary_own_keys(holder) {
                if !self.holds(holder, key, function)? {
                    continue;
                }
                let name = self.key_string(key);
                if found.is_some() && found != name {
                    return Ok(None);
                }
                found = name;
            }
        }
        Ok(found)
    }

    /// Whether the property `key` of `holder` itself is `function`, or has it as an accessor.
    fn holds(&mut self, holder: Gc, key: PropertyKey, function: Gc) -> JsResult<bool> {
        let Some(own) = self.get_own_property(holder, key)? else {
            return Ok(false);
        };
        Ok([own.value, own.get, own.set]
            .iter()
            .flatten()
            .any(|value| matches!(value, Value::Object(held) if *held == function)))
    }

    /// The line of the call in a stack, as V8 writes it.
    fn site_text(&mut self, site: &CallSite) -> JsResult<String> {
        let place = self.frame_place(&site.frame);
        let name = self.site_function_name(site)?;
        if site.frame.construct {
            let name = name.as_deref().unwrap_or("<anonymous>");
            return Ok(format!("new {name} ({place})"));
        }
        let Some(kind) = self.site_type_name(site)? else {
            return Ok(match name {
                Some(name) => format!("{name} ({place})"),
                None => place,
            });
        };
        let method = self.site_method_name(site)?;
        let called = match (name, method) {
            (None, method) => format!("{kind}.{}", method.as_deref().unwrap_or("<anonymous>")),
            (Some(name), _) if !is_plain_name(&name) => name,
            (Some(name), Some(method)) if method != name => format!("{kind}.{name} [as {method}]"),
            (Some(name), _) => format!("{kind}.{name}"),
        };
        Ok(format!("{called} ({place})"))
    }
}
