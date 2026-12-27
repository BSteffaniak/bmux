//! Explicit resource management (ES2026): `DisposableStack`, `AsyncDisposableStack`, and the
//! disposal steps they share with the `using` and `await using` declarations.
//!
//! A scope with such declarations keeps its resources in the same internal object as a stack,
//! in a register no script can read. Disposing goes one resource at a time
//! ([`Runtime::dispose_next`]), so both the interpreter and a promise can wait between two.

use super::{arg, getter, incompatible, make_class};
use crate::atoms::{names, symbols};
use crate::object::{
    DisposableStack, Disposal, NativeImpl, ObjectKind, ReactionHandler, Resource, Slot,
};
use crate::runtime::{Runtime, native_data};
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::value::{Gc, JsResult, Throw, Val, Value};

pub(super) fn install(rt: &mut Runtime) {
    let g = rt.intrinsics.global;
    for class in LazyClass::ALL {
        let key = rt.atoms.intern_str(class.name());
        let attrs = WRITABLE | CONFIGURABLE;
        rt.heap
            .put_named(g, &mut rt.shapes, key, Slot::LazyPrototype, attrs);
    }
    let ip = rt.intrinsics.iterator_prototype;
    rt.define_lazy_method(ip, symbols::DISPOSE, 0, iterator_dispose);
    let aip = rt.intrinsics.async_iterator_prototype;
    rt.define_lazy_method(aip, symbols::ASYNC_DISPOSE, 0, async_iterator_dispose);
}

/// A class that few scripts use. Its global is made when something first looks at it, so that
/// realms whose scripts do not use it pay next to nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LazyClass {
    DisposableStack,
    AsyncDisposableStack,
    SuppressedError,
}

impl LazyClass {
    pub(crate) const ALL: [Self; 3] = [
        Self::DisposableStack,
        Self::AsyncDisposableStack,
        Self::SuppressedError,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::DisposableStack => class_name(false),
            Self::AsyncDisposableStack => class_name(true),
            Self::SuppressedError => "SuppressedError",
        }
    }

    const fn prototype(self, rt: &mut Runtime) -> &mut Gc {
        match self {
            Self::DisposableStack => &mut rt.intrinsics.disposable_stack_prototype,
            Self::AsyncDisposableStack => &mut rt.intrinsics.async_disposable_stack_prototype,
            Self::SuppressedError => &mut rt.intrinsics.suppressed_error_prototype,
        }
    }

    /// The prototype of the class in the current realm; makes the class if it is not there yet,
    /// and its global if that still waits for it (a script may have replaced or deleted it).
    pub(crate) fn ensure(self, rt: &mut Runtime) -> Gc {
        let made = *self.prototype(rt);
        if made != Gc::new(0) {
            return made;
        }
        let was_native = rt.in_native;
        rt.set_in_native(true);
        let (constructor, proto) = match self {
            Self::DisposableStack => make_stack::<false>(rt),
            Self::AsyncDisposableStack => make_stack::<true>(rt),
            Self::SuppressedError => super::error::make_suppressed_error(rt),
        };
        *self.prototype(rt) = proto;
        rt.set_in_native(was_native);
        let g = rt.intrinsics.global;
        let key = rt.atoms.intern_str(self.name());
        let waits = matches!(
            rt.heap.obj(g).get_named(&rt.shapes, key),
            Some((_, p)) if matches!(p.slot, Slot::LazyPrototype)
        );
        if waits {
            let value = Slot::Data(Val::from(Value::Object(constructor)));
            rt.heap.obj_mut(g).replace_named(&rt.shapes, key, value);
        }
        proto
    }
}

const fn class_name(asynchronous: bool) -> &'static str {
    if asynchronous {
        "AsyncDisposableStack"
    } else {
        "DisposableStack"
    }
}

/// Makes one of the classes: the constructor and its prototype.
fn make_stack<const ASYNC: bool>(rt: &mut Runtime) -> (Gc, Gc) {
    let op = rt.intrinsics.object_prototype;
    let proto = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let name = class_name(ASYNC);
    let constructor = make_class(rt, name, 0, construct::<ASYNC>, proto);
    rt.define_method(proto, "use", 1, use_resource::<ASYNC>);
    rt.define_method(proto, "adopt", 2, adopt::<ASYNC>);
    rt.define_method(proto, "defer", 1, defer::<ASYNC>);
    rt.define_method(proto, "move", 0, move_resources::<ASYNC>);
    let key = rt.atoms.key_str("disposed");
    getter(rt, proto, key, "disposed", disposed::<ASYNC>);
    let (dispose, symbol) = if ASYNC {
        let f = rt.define_method_eager(proto, "disposeAsync", 0, dispose_async);
        (f, symbols::ASYNC_DISPOSE)
    } else {
        let f = rt.define_method_eager(proto, "dispose", 0, dispose);
        (f, symbols::DISPOSE)
    };
    let attrs = WRITABLE | CONFIGURABLE;
    rt.define_value(proto, symbol.into(), Value::Object(dispose), attrs);
    let tag = Value::string_in(name, &mut rt.heap);
    rt.define_value(proto, symbols::TO_STRING_TAG.into(), tag, CONFIGURABLE);
    (constructor, proto)
}

impl Runtime {
    fn new_disposable_stack(&mut self, proto: Option<Gc>, stack: DisposableStack) -> Gc {
        self.new_object_with(proto, ObjectKind::DisposableStack(Box::new(stack)))
    }

    fn disposable_stack(&mut self, g: Gc) -> Option<&mut DisposableStack> {
        match &mut self.heap.obj_mut(g).kind {
            ObjectKind::DisposableStack(s) => Some(s),
            _ => None,
        }
    }

    /// `CreateDisposableResource` for a value given to `using` or `use`: `None` when there is
    /// nothing to dispose of.
    fn resource_of(&mut self, value: &Value, asynchronous: bool) -> JsResult<Option<Resource>> {
        if value.is_nullish() {
            // An `await using` waits once even so.
            return Ok(asynchronous.then_some(Resource {
                value: Value::Undefined,
                method: Value::Undefined,
                disposal: Disposal::Nothing,
                asynchronous,
            }));
        }
        if !value.is_object() {
            return self.type_error("a value to dispose of must be an object, null or undefined");
        }
        let method = if asynchronous {
            self.get_method(value, symbols::ASYNC_DISPOSE.into())?
        } else {
            None
        };
        let mut found = method.map(|m| (m, Disposal::Method));
        if found.is_none() {
            let method = self.get_method(value, symbols::DISPOSE.into())?;
            let disposal = if asynchronous {
                Disposal::SyncMethod
            } else {
                Disposal::Method
            };
            found = method.map(|m| (m, disposal));
        }
        match found {
            Some((method, disposal)) => Ok(Some(Resource {
                value: value.clone(),
                method,
                disposal,
                asynchronous,
            })),
            None if asynchronous => self.type_error(
                "the object has neither a Symbol.asyncDispose nor a Symbol.dispose method",
            ),
            None => self.type_error("the object has no Symbol.dispose method"),
        }
    }

    fn push_resource(&mut self, stack: Gc, resource: Resource) {
        if let Some(s) = self.disposable_stack(stack) {
            let before = s.resources.capacity();
            s.resources.push(resource);
            let after = s.resources.capacity();
            crate::heap::external::note_vec::<Resource>(before, after);
        }
    }

    /// Adds what a declaration was given to a scope's resources (`list` is undefined before
    /// the first one); returns the list.
    #[cold]
    pub(crate) fn add_scope_resource(
        &mut self,
        list: Value,
        value: &Value,
        asynchronous: bool,
    ) -> JsResult<Value> {
        let Some(resource) = self.resource_of(value, asynchronous)? else {
            return Ok(list);
        };
        let g = match list {
            Value::Object(g) => g,
            _ => self.new_disposable_stack(None, DisposableStack::default()),
        };
        self.push_resource(g, resource);
        Ok(Value::Object(g))
    }

    /// The steps of `DisposeResources` up to its end (`None`; what was thrown is then in the
    /// stack's `failure`) or to the next value to wait for. After waiting, it is called again,
    /// after [`Self::disposal_failed`] when that threw.
    pub(crate) fn dispose_next(&mut self, stack: Gc) -> JsResult<Option<Value>> {
        loop {
            self.native_tick()?;
            let Some(s) = self.disposable_stack(stack) else {
                return Ok(None);
            };
            let next = s.resources.last().cloned();
            // Something with nothing to wait for (null, or a synchronous resource after it)
            // still waits once, unless something else did.
            let ends_waiting = next.as_ref().is_none_or(|r| !r.asynchronous);
            if ends_waiting && s.must_wait && !s.waited {
                s.must_wait = false;
                return Ok(Some(Value::Undefined));
            }
            let Some(Resource {
                value,
                method,
                disposal,
                asynchronous,
            }) = next
            else {
                s.resources = Vec::new();
                return Ok(None);
            };
            // The resource stays in the list, which keeps it alive, while its method runs.
            let result = match disposal {
                Disposal::Nothing => Ok(Value::Undefined),
                Disposal::Method | Disposal::SyncMethod => self.call(&method, &value, &[]),
                Disposal::Argument => self.call(&method, &Value::Undefined, &[value]),
                Disposal::Callback => self.call(&method, &Value::Undefined, &[]),
            };
            let result = match (result, disposal) {
                (Ok(_), Disposal::SyncMethod) => Ok(Value::Undefined),
                (Err(Throw::Value(e)), Disposal::SyncMethod) => {
                    let p = self.new_promise_object();
                    self.reject_promise(p, e);
                    Ok(Value::Object(p))
                }
                (result, _) => result,
            };
            if let Some(s) = self.disposable_stack(stack) {
                s.resources.pop();
                if disposal == Disposal::Nothing {
                    s.must_wait = true;
                    continue;
                }
                s.waited |= asynchronous && result.is_ok();
            }
            match result {
                Ok(v) if asynchronous => return Ok(Some(v)),
                Ok(_) => {}
                Err(Throw::Value(e)) => self.disposal_failed(stack, e),
                Err(t) => return Err(t),
            }
        }
    }

    /// Records what a disposal threw: with an error before it, both in a `SuppressedError`.
    pub(crate) fn disposal_failed(&mut self, stack: Gc, error: Value) {
        let before = self.disposable_stack(stack).and_then(|s| s.failure.take());
        let failure = match before {
            Some(suppressed) => super::error::suppressed_error(self, error, suppressed),
            None => error,
        };
        if let Some(s) = self.disposable_stack(stack) {
            s.failure = Some(failure);
        }
    }

    /// [`Self::dispose_next`] for a scope left with `thrown` (when by a throw): what to wait
    /// for, or in the end what to throw.
    #[cold]
    pub(crate) fn dispose_scope_next(
        &mut self,
        stack: Gc,
        thrown: Option<Value>,
    ) -> JsResult<Result<Value, Option<Value>>> {
        if let Some(s) = self.disposable_stack(stack)
            && s.failure.is_none()
        {
            s.failure = thrown;
        }
        if let Some(v) = self.dispose_next(stack)? {
            return Ok(Ok(v));
        }
        Ok(Err(self
            .disposable_stack(stack)
            .and_then(|s| s.failure.take())))
    }
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn construct<const ASYNC: bool>(
    rt: &mut Runtime,
    _: &Value,
    _: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    if nt.is_none() {
        let name = class_name(ASYNC);
        return rt.type_error(&format!("Constructor {name} requires 'new'"));
    }
    let default = if ASYNC {
        rt.intrinsics.async_disposable_stack_prototype
    } else {
        rt.intrinsics.disposable_stack_prototype
    };
    let proto = rt.proto_from_ctor(nt, default)?;
    let stack = DisposableStack {
        asynchronous: ASYNC,
        ..DisposableStack::default()
    };
    Ok(Value::Object(rt.new_disposable_stack(Some(proto), stack)))
}

/// The stack `this` is and whether it is disposed of.
fn this_stack<const ASYNC: bool>(
    rt: &mut Runtime,
    this: &Value,
    method: &str,
) -> JsResult<(Gc, bool)> {
    if let Value::Object(g) = this
        && let ObjectKind::DisposableStack(s) = &rt.heap.obj(*g).kind
        && s.asynchronous == ASYNC
    {
        return Ok((*g, s.disposed));
    }
    incompatible(rt, &format!("{}.prototype.{method}", class_name(ASYNC)))
}

/// `this` as a stack that can still take resources.
fn open_stack<const ASYNC: bool>(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<Gc> {
    let (g, disposed) = this_stack::<ASYNC>(rt, this, method)?;
    if disposed {
        let name = class_name(ASYNC);
        return rt.reference_error(&format!("this {name} is already disposed of"));
    }
    Ok(g)
}

fn use_resource<const ASYNC: bool>(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let stack = open_stack::<ASYNC>(rt, this, "use")?;
    let value = arg(args, 0);
    if let Some(resource) = rt.resource_of(&value, ASYNC)? {
        rt.push_resource(stack, resource);
    }
    Ok(value)
}

fn adopt<const ASYNC: bool>(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let stack = open_stack::<ASYNC>(rt, this, "adopt")?;
    let (value, method) = (arg(args, 0), arg(args, 1));
    if !rt.is_callable(&method) {
        return rt.type_error("the second argument of adopt must be a function");
    }
    let resource = Resource {
        value: value.clone(),
        method,
        disposal: Disposal::Argument,
        asynchronous: ASYNC,
    };
    rt.push_resource(stack, resource);
    Ok(value)
}

fn defer<const ASYNC: bool>(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let stack = open_stack::<ASYNC>(rt, this, "defer")?;
    let method = arg(args, 0);
    if !rt.is_callable(&method) {
        return rt.type_error("the argument of defer must be a function");
    }
    let resource = Resource {
        value: Value::Undefined,
        method,
        disposal: Disposal::Callback,
        asynchronous: ASYNC,
    };
    rt.push_resource(stack, resource);
    Ok(Value::Undefined)
}

fn move_resources<const ASYNC: bool>(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let stack = open_stack::<ASYNC>(rt, this, "move")?;
    let proto = if ASYNC {
        rt.intrinsics.async_disposable_stack_prototype
    } else {
        rt.intrinsics.disposable_stack_prototype
    };
    let mut moved = DisposableStack {
        asynchronous: ASYNC,
        ..DisposableStack::default()
    };
    if let Some(s) = rt.disposable_stack(stack) {
        s.disposed = true;
        moved.resources = std::mem::take(&mut s.resources);
    }
    Ok(Value::Object(rt.new_disposable_stack(Some(proto), moved)))
}

fn disposed<const ASYNC: bool>(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (_, disposed) = this_stack::<ASYNC>(rt, this, "disposed")?;
    Ok(Value::Bool(disposed))
}

/// Marks a stack disposed of; whether it was not before.
fn close(rt: &mut Runtime, stack: Gc) -> bool {
    rt.disposable_stack(stack)
        .is_some_and(|s| !std::mem::replace(&mut s.disposed, true))
}

fn dispose(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (stack, _) = this_stack::<false>(rt, this, "dispose")?;
    if close(rt, stack) {
        // Nothing in a synchronous stack is waited for.
        while rt.dispose_next(stack)?.is_some() {}
        if let Some(e) = rt.disposable_stack(stack).and_then(|s| s.failure.take()) {
            return Err(Throw::Value(e));
        }
    }
    Ok(Value::Undefined)
}

fn dispose_async(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let promise = rt.new_promise_object();
    match this_stack::<true>(rt, this, "disposeAsync") {
        Ok((stack, _)) if close(rt, stack) => dispose_until_wait(rt, stack, promise)?,
        Ok(_) => rt.fulfill_promise(promise, Value::Undefined),
        Err(Throw::Value(e)) => rt.reject_promise(promise, e),
        Err(t) => return Err(t),
    }
    Ok(Value::Object(promise))
}

/// Disposes of `stack`'s resources up to the next one to wait for (going on after it), and
/// settles `promise` at the end.
fn dispose_until_wait(rt: &mut Runtime, stack: Gc, promise: Gc) -> JsResult<()> {
    while let Some(value) = rt.dispose_next(stack)? {
        let ctor = Value::Object(rt.intrinsics.promise);
        let waits = match rt.promise_resolve(&ctor, value) {
            Ok(Value::Object(p)) => p,
            Ok(_) => return Ok(()),
            Err(Throw::Value(e)) => {
                rt.disposal_failed(stack, e);
                continue;
            }
            Err(t) => return Err(t),
        };
        let data = vec![Value::Object(stack), Value::Object(promise)];
        let mut then = |f| {
            let f = rt.native_fn_with("", 1, NativeImpl::Builtin(f), false, data.clone());
            ReactionHandler::Callable(Some(Value::Object(f)))
        };
        let (done, failed) = (then(after_wait), then(after_failed_wait));
        rt.perform_then_internal(waits, done, failed);
        return Ok(());
    }
    match rt.disposable_stack(stack).and_then(|s| s.failure.take()) {
        Some(e) => rt.reject_promise(promise, e),
        None => rt.fulfill_promise(promise, Value::Undefined),
    }
    Ok(())
}

fn after_wait(rt: &mut Runtime, _: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if let (Value::Object(stack), Value::Object(promise)) = (native_data(rt, 0), native_data(rt, 1))
    {
        dispose_until_wait(rt, stack, promise)?;
    }
    Ok(Value::Undefined)
}

fn after_failed_wait(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    if let Value::Object(stack) = native_data(rt, 0) {
        rt.disposal_failed(stack, arg(args, 0));
    }
    after_wait(rt, this, args, nt)
}

/// `%IteratorPrototype%[Symbol.dispose]`: calls `return`.
fn iterator_dispose(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    if let Some(m) = rt.get_method(this, names::RETURN.into())? {
        rt.call(&m, this, &[])?;
    }
    Ok(Value::Undefined)
}

/// `%AsyncIteratorPrototype%[Symbol.asyncDispose]`: calls `return` and waits for its result.
fn async_iterator_dispose(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let ctor = Value::Object(rt.intrinsics.promise);
    let cap = rt.new_promise_capability(&ctor)?;
    let result = match rt.get_method(this, names::RETURN.into()) {
        Ok(Some(m)) => rt
            .call(&m, this, &[])
            .and_then(|v| rt.promise_resolve(&ctor, v)),
        Ok(None) => {
            rt.call(&cap.1, &Value::Undefined, &[Value::Undefined])?;
            return Ok(cap.0);
        }
        Err(e) => Err(e),
    };
    let promise = cap.0.clone();
    match result {
        Ok(Value::Object(p)) => {
            let nothing = rt.native_fn("", 1, nothing, false);
            rt.perform_then_with_capability(p, Value::Object(nothing), Value::Undefined, cap);
        }
        Ok(_) => {}
        Err(Throw::Value(e)) => {
            rt.call(&cap.2, &Value::Undefined, &[e])?;
        }
        Err(t) => return Err(t),
    }
    Ok(promise)
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
const fn nothing(_: &mut Runtime, _: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Undefined)
}
