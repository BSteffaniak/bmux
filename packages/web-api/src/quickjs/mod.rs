//! [`JsEngine`] and [`JsRuntime`] on `QuickJS` (rquickjs over quickjs-ng).
//!
//! Each engine is one runtime and context with a heap limit, a native stack
//! limit, and an interrupt handler for the turn deadline. Classic scripts go
//! through a process-wide bytecode cache ([`bytecode`]); modules load through
//! the engine's [`ModuleLoader`].

mod bytecode;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use rquickjs::function::{Constructor, Rest, This};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::prelude::Coerced;
use rquickjs::{
    ArrayBuffer, Context, Ctx, Exception, Function, Module, Object, Persistent, Promise, Runtime,
    TypedArray, Value, qjs,
};

use crate::runtime::{
    Call, ClassSpec, EngineLimits, JsEngine, JsError, JsResult, JsRuntime, ModuleLoader, NativeFn,
    PromiseCapability, PromiseState, Property, Rejection, ValueKind,
};

/// Most failing microtasks collected by one checkpoint.
const MAX_JOB_FAILURES: usize = 1000;

/// Most promise rejections kept between two [`JsRuntime::take_rejections`] calls.
const MAX_TRACKED_REJECTIONS: usize = 1000;

/// A tracked rejection: the promise, its reason and whether a handler was added.
type Tracked = (Persistent<Value<'static>>, Persistent<Value<'static>>, bool);

/// The rejections the engine's tracker saw since they were last taken.
type Rejections = Rc<RefCell<Vec<Tracked>>>;

fn engine_error(error: rquickjs::Error) -> JsError {
    match error {
        rquickjs::Error::Exception => JsError::Exception,
        other => JsError::Message(other.to_string()),
    }
}

/// A `QuickJS` heap.
pub struct QuickJsEngine {
    // Field order: the context is dropped before its runtime.
    context: Context,
    runtime: Runtime,
    deadline: Rc<Cell<Option<Instant>>>,
    loader: Rc<RefCell<Option<Rc<dyn ModuleLoader>>>>,
    rejections: Rejections,
}

impl Drop for QuickJsEngine {
    fn drop(&mut self) {
        // Persistent handles must be released while their runtime is alive.
        self.rejections.borrow_mut().clear();
    }
}

impl std::fmt::Debug for QuickJsEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuickJsEngine").finish_non_exhaustive()
    }
}

struct HostResolver(Rc<RefCell<Option<Rc<dyn ModuleLoader>>>>);

impl Resolver for HostResolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let loader = self.0.borrow().clone();
        let Some(loader) = loader else {
            return Err(Exception::throw_type(ctx, "modules are not supported"));
        };
        loader
            .resolve(base, name)
            .map_err(|message| Exception::throw_type(ctx, &message))
    }
}

struct HostLoader(Rc<RefCell<Option<Rc<dyn ModuleLoader>>>>);

impl Loader for HostLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let loader = self.0.borrow().clone();
        let Some(loader) = loader else {
            return Err(Exception::throw_type(ctx, "modules are not supported"));
        };
        let source = loader
            .load(name)
            .map_err(|message| Exception::throw_type(ctx, &message))?;
        declare_module(ctx, name, source)
    }
}

/// Declare a module with `import.meta.url` set to its URL.
fn declare_module<'js>(
    ctx: &Ctx<'js>,
    name: &str,
    source: String,
) -> rquickjs::Result<Module<'js, Declared>> {
    let module = Module::declare(ctx.clone(), name, source)?;
    module.meta()?.set("url", name)?;
    Ok(module)
}

impl JsEngine for QuickJsEngine {
    type Runtime<'js> = QuickJsRuntime<'js>;

    fn new(limits: EngineLimits) -> Result<Self, String> {
        let runtime = Runtime::new().map_err(|error| error.to_string())?;
        runtime.set_memory_limit(usize::try_from(limits.memory_bytes).unwrap_or(usize::MAX));
        runtime.set_max_stack_size(limits.stack_bytes);
        let deadline: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
        let watched = Rc::clone(&deadline);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            watched
                .get()
                .is_some_and(|deadline| Instant::now() >= deadline)
        })));
        let loader: Rc<RefCell<Option<Rc<dyn ModuleLoader>>>> = Rc::new(RefCell::new(None));
        runtime.set_loader(
            HostResolver(Rc::clone(&loader)),
            HostLoader(Rc::clone(&loader)),
        );
        let rejections: Rejections = Rc::new(RefCell::new(Vec::new()));
        let tracked = Rc::clone(&rejections);
        runtime.set_host_promise_rejection_tracker(Some(Box::new(
            move |ctx: Ctx<'_>, promise: Value<'_>, reason: Value<'_>, handled: bool| {
                let mut tracked = tracked.borrow_mut();
                if tracked.len() < MAX_TRACKED_REJECTIONS {
                    tracked.push((
                        Persistent::save(&ctx, promise),
                        Persistent::save(&ctx, reason),
                        handled,
                    ));
                }
            },
        )));
        let context = Context::full(&runtime).map_err(|error| error.to_string())?;
        Ok(Self {
            context,
            runtime,
            deadline,
            loader,
            rejections,
        })
    }

    fn set_deadline(&self, deadline: Option<Instant>) {
        self.deadline.set(deadline);
    }

    fn deadline(&self) -> Rc<Cell<Option<Instant>>> {
        Rc::clone(&self.deadline)
    }

    fn set_module_loader(&self, loader: Rc<dyn ModuleLoader>) {
        *self.loader.borrow_mut() = Some(loader);
    }

    fn enter<T>(&self, body: impl for<'js> FnOnce(&Self::Runtime<'js>) -> T) -> T {
        let rejections = Rc::clone(&self.rejections);
        self.context
            .with(|ctx| body(&QuickJsRuntime { ctx, rejections }))
    }

    fn collect_garbage(&self) {
        self.runtime.run_gc();
    }
}

/// A scope of a [`QuickJsEngine`].
#[derive(Clone)]
pub struct QuickJsRuntime<'js> {
    ctx: Ctx<'js>,
    rejections: Rejections,
}

impl std::fmt::Debug for QuickJsRuntime<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuickJsRuntime").finish_non_exhaustive()
    }
}

impl<'js> QuickJsRuntime<'js> {
    /// The rquickjs context of this scope.
    #[must_use]
    pub const fn ctx(&self) -> &Ctx<'js> {
        &self.ctx
    }

    fn object(&self, value: &Value<'js>) -> JsResult<Object<'js>> {
        value
            .as_object()
            .cloned()
            .ok_or_else(|| self.throw_type_error("not an object"))
    }

    fn rethrow(&self, error: JsError) -> rquickjs::Error {
        match error {
            JsError::Exception => rquickjs::Error::Exception,
            JsError::Message(message) => Exception::throw_message(&self.ctx, &message),
        }
    }

    fn wrap(&self, name: &str, native: NativeFn<'js, Self>) -> JsResult<Function<'js>> {
        let rejections = Rc::clone(&self.rejections);
        let function = Function::new(
            self.ctx.clone(),
            move |ctx: Ctx<'js>, this: This<Value<'js>>, args: Rest<Value<'js>>| {
                let rt = QuickJsRuntime {
                    ctx,
                    rejections: Rc::clone(&rejections),
                };
                native(
                    &rt,
                    Call {
                        this: this.0,
                        args: args.0,
                    },
                )
                .map_err(|error| rt.rethrow(error))
            },
        )
        .map_err(engine_error)?;
        function.set_name(name).map_err(engine_error)?;
        Ok(function)
    }

    fn builtin(&self, path: &[&str]) -> JsResult<Value<'js>> {
        let mut value = self.global();
        for key in path {
            value = self.get(&value, key)?;
        }
        Ok(value)
    }
}

unsafe extern "C" fn run_job(
    ctx: *mut qjs::JSContext,
    count: std::ffi::c_int,
    values: *mut qjs::JSValue,
) -> qjs::JSValue {
    if count < 1 || values.is_null() {
        return qjs::JS_UNDEFINED;
    }
    // SAFETY: the engine passes the `count` values queued by
    // `enqueue_microtask` (one function) and keeps them alive for the call.
    unsafe {
        let function = *values;
        qjs::JS_Call(ctx, function, qjs::JS_UNDEFINED, 0, std::ptr::null_mut())
    }
}

impl<'js> JsRuntime<'js> for QuickJsRuntime<'js> {
    type Value = Value<'js>;
    type Persistent = Persistent<Value<'static>>;

    fn undefined(&self) -> Value<'js> {
        Value::new_undefined(self.ctx.clone())
    }

    fn null(&self) -> Value<'js> {
        Value::new_null(self.ctx.clone())
    }

    fn boolean(&self, value: bool) -> Value<'js> {
        Value::new_bool(self.ctx.clone(), value)
    }

    fn number(&self, value: f64) -> Value<'js> {
        Value::new_number(self.ctx.clone(), value)
    }

    fn string(&self, value: &str) -> JsResult<Value<'js>> {
        rquickjs::String::from_str(self.ctx.clone(), value)
            .map(rquickjs::String::into_value)
            .map_err(engine_error)
    }

    fn kind(&self, value: &Value<'js>) -> ValueKind {
        if value.is_undefined() {
            ValueKind::Undefined
        } else if value.is_null() {
            ValueKind::Null
        } else if value.is_bool() {
            ValueKind::Boolean
        } else if value.is_number() {
            ValueKind::Number
        } else if value.is_string() {
            ValueKind::String
        } else if value.is_symbol() {
            ValueKind::Symbol
        } else if value.is_big_int() {
            ValueKind::BigInt
        } else if value.is_array() {
            ValueKind::Array
        } else if value.is_function() {
            ValueKind::Function
        } else if value.is_object() {
            ValueKind::Object
        } else {
            ValueKind::Undefined
        }
    }

    fn to_bool(&self, value: &Value<'js>) -> bool {
        value.get::<Coerced<bool>>().is_ok_and(|coerced| coerced.0)
    }

    fn to_number(&self, value: &Value<'js>) -> JsResult<f64> {
        value
            .get::<Coerced<f64>>()
            .map(|coerced| coerced.0)
            .map_err(engine_error)
    }

    fn to_string(&self, value: &Value<'js>) -> JsResult<String> {
        value
            .get::<Coerced<String>>()
            .map(|coerced| coerced.0)
            .map_err(engine_error)
    }

    fn global(&self) -> Value<'js> {
        self.ctx.globals().into_value()
    }

    fn new_object(&self) -> JsResult<Value<'js>> {
        Object::new(self.ctx.clone())
            .map(Object::into_value)
            .map_err(engine_error)
    }

    fn new_array(&self, items: Vec<Value<'js>>) -> JsResult<Value<'js>> {
        let array = rquickjs::Array::new(self.ctx.clone()).map_err(engine_error)?;
        for (index, item) in items.into_iter().enumerate() {
            array.set(index, item).map_err(engine_error)?;
        }
        Ok(array.into_value())
    }

    fn array_items(&self, value: &Value<'js>) -> JsResult<Vec<Value<'js>>> {
        if let Some(array) = value.as_array() {
            return array
                .iter::<Value<'js>>()
                .collect::<rquickjs::Result<Vec<_>>>()
                .map_err(engine_error);
        }
        let object = self.object(value)?;
        let length: Coerced<f64> = object.get("length").map_err(engine_error)?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // An array-like length, clamped to a sane bound first.
        let length = length.0.clamp(0.0, f64::from(u32::MAX)) as u32;
        (0..length)
            .map(|index| object.get::<_, Value<'js>>(index).map_err(engine_error))
            .collect()
    }

    fn new_bytes(&self, bytes: &[u8]) -> JsResult<Value<'js>> {
        TypedArray::<u8>::new_copy(self.ctx.clone(), bytes)
            .map(TypedArray::into_value)
            .map_err(engine_error)
    }

    fn bytes(&self, value: &Value<'js>) -> Option<Vec<u8>> {
        let object = value.as_object()?;
        if let Some(buffer) = ArrayBuffer::from_object(object.clone()) {
            // SAFETY: the buffer is live and no script runs while it is copied.
            return unsafe { buffer.as_bytes() }.map(<[u8]>::to_vec);
        }
        let buffer: Object<'js> = object.get("buffer").ok()?;
        let buffer = ArrayBuffer::from_object(buffer)?;
        // SAFETY: the buffer is live and no script runs while it is copied.
        let bytes = unsafe { buffer.as_bytes() }?;
        let offset: f64 = object.get("byteOffset").ok()?;
        let length: f64 = object.get("byteLength").ok()?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Offsets of a live view, within its buffer.
        let (offset, length) = (offset as usize, length as usize);
        bytes
            .get(offset..offset.checked_add(length)?)
            .map(<[u8]>::to_vec)
    }

    fn get(&self, object: &Value<'js>, key: &str) -> JsResult<Value<'js>> {
        self.object(object)?.get(key).map_err(engine_error)
    }

    fn set(&self, object: &Value<'js>, key: &str, value: Value<'js>) -> JsResult<()> {
        self.object(object)?.set(key, value).map_err(engine_error)
    }

    fn define(
        &self,
        object: &Value<'js>,
        key: &str,
        property: Property<Value<'js>>,
    ) -> JsResult<()> {
        let descriptor = Object::new(self.ctx.clone()).map_err(engine_error)?;
        let accessor = property.get.is_some() || property.set.is_some();
        if let Some(value) = property.value {
            descriptor.set("value", value).map_err(engine_error)?;
        }
        if let Some(get) = property.get {
            descriptor.set("get", get).map_err(engine_error)?;
        }
        if let Some(set) = property.set {
            descriptor.set("set", set).map_err(engine_error)?;
        }
        if !accessor {
            descriptor
                .set("writable", property.writable)
                .map_err(engine_error)?;
        }
        descriptor
            .set("enumerable", property.enumerable)
            .map_err(engine_error)?;
        descriptor
            .set("configurable", property.configurable)
            .map_err(engine_error)?;
        let define = self.builtin(&["Object", "defineProperty"])?;
        let key = self.string(key)?;
        self.call(
            &define,
            self.undefined(),
            vec![object.clone(), key, descriptor.into_value()],
        )
        .map(|_| ())
    }

    fn keys(&self, object: &Value<'js>) -> JsResult<Vec<String>> {
        self.object(object)?
            .keys::<String>()
            .collect::<rquickjs::Result<Vec<_>>>()
            .map_err(engine_error)
    }

    fn instance_of(&self, value: &Value<'js>, constructor: &Value<'js>) -> JsResult<bool> {
        let Some(object) = value.as_object() else {
            return Ok(false);
        };
        // SAFETY: both values are live in this context; the call only reads them.
        let result = unsafe {
            qjs::JS_IsInstanceOf(
                self.ctx.as_raw().as_ptr(),
                object.as_raw(),
                constructor.as_raw(),
            )
        };
        if result < 0 {
            return Err(JsError::Exception);
        }
        Ok(result > 0)
    }

    fn new_function(
        &self,
        name: &str,
        length: u32,
        native: NativeFn<'js, Self>,
    ) -> JsResult<Value<'js>> {
        let function = self.wrap(name, native)?;
        if length > 0 {
            let property = Property {
                value: Some(self.number(f64::from(length))),
                get: None,
                set: None,
                writable: false,
                enumerable: false,
                configurable: true,
            };
            self.define(function.as_value(), "length", property)?;
        }
        Ok(function.into_value())
    }

    fn call(
        &self,
        function: &Value<'js>,
        this: Value<'js>,
        args: Vec<Value<'js>>,
    ) -> JsResult<Value<'js>> {
        let function = function
            .as_function()
            .ok_or_else(|| self.throw_type_error("not a function"))?;
        let mut call = rquickjs::function::Args::new(self.ctx.clone(), args.len());
        call.this(this).map_err(engine_error)?;
        for arg in args {
            call.push_arg(arg).map_err(engine_error)?;
        }
        function.call_arg(call).map_err(engine_error)
    }

    fn construct(&self, constructor: &Value<'js>, args: Vec<Value<'js>>) -> JsResult<Value<'js>> {
        let constructor = constructor
            .as_constructor()
            .ok_or_else(|| self.throw_type_error("not a constructor"))?;
        let mut call = rquickjs::function::Args::new(self.ctx.clone(), args.len());
        for arg in args {
            call.push_arg(arg).map_err(engine_error)?;
        }
        constructor.construct_args(call).map_err(engine_error)
    }

    fn define_class(&self, spec: ClassSpec<'js, Self>) -> JsResult<Value<'js>> {
        let name = spec.name.clone();
        let init = spec.constructor;
        let prototype = Object::new(self.ctx.clone()).map_err(engine_error)?;
        // `new Name(...)` builds an instance of the prototype (or of a
        // subclass's `new.target.prototype`) and runs the initializer on it.
        let rejections = Rc::clone(&self.rejections);
        let constructor = Constructor::new_prototype(
            &self.ctx,
            prototype.clone(),
            move |ctx: Ctx<'js>, this: This<Value<'js>>, args: Rest<Value<'js>>| {
                let rt = QuickJsRuntime {
                    ctx,
                    rejections: Rc::clone(&rejections),
                };
                let Some(init) = &init else {
                    return Err(Exception::throw_type(&rt.ctx, "Illegal constructor"));
                };
                init(
                    &rt,
                    Call {
                        this: this.0.clone(),
                        args: args.0,
                    },
                )
                .map_err(|error| rt.rethrow(error))?;
                Ok(this.0)
            },
        )
        .map_err(engine_error)?;
        let ctor_value = constructor.clone().into_value();
        constructor.set_name(&name).map_err(engine_error)?;
        if let Some(parent) = spec.parent {
            let parent_object = self.object(&parent)?;
            let parent_proto: Object<'js> = parent_object.get("prototype").map_err(engine_error)?;
            prototype
                .set_prototype(Some(&parent_proto))
                .map_err(engine_error)?;
            constructor
                .as_object()
                .ok_or_else(|| self.throw_type_error("not an object"))?
                .set_prototype(Some(&parent_object))
                .map_err(engine_error)?;
        }
        let proto_value = prototype.into_value();
        for (method, native) in spec.methods {
            let function = self.wrap(&method, native)?;
            self.define(
                &proto_value,
                &method,
                Property::value(function.into_value()).hidden(),
            )?;
        }
        for (accessor, get, set) in spec.accessors {
            let get = get
                .map(|native| {
                    self.wrap(&format!("get {accessor}"), native)
                        .map(Function::into_value)
                })
                .transpose()?;
            let set = set
                .map(|native| {
                    self.wrap(&format!("set {accessor}"), native)
                        .map(Function::into_value)
                })
                .transpose()?;
            self.define(&proto_value, &accessor, Property::accessor(get, set))?;
        }
        for (key, value) in spec.statics {
            self.define(&ctor_value, &key, Property::value(value).hidden())?;
        }
        Ok(ctor_value)
    }

    fn throw(&self, value: Value<'js>) -> JsError {
        engine_error(self.ctx.throw(value))
    }

    fn throw_type_error(&self, message: &str) -> JsError {
        engine_error(Exception::throw_type(&self.ctx, message))
    }

    fn throw_dom_exception(&self, name: &str, message: &str) -> JsError {
        engine_error(Exception::throw_dom(&self.ctx, name, message))
    }

    fn catch(&self, error: JsError) -> Value<'js> {
        match error {
            JsError::Exception => self.ctx.catch(),
            JsError::Message(message) => {
                let _ = Exception::throw_message(&self.ctx, &message);
                self.ctx.catch()
            }
        }
    }

    fn new_promise(&self) -> JsResult<PromiseCapability<Value<'js>>> {
        let (promise, resolve, reject) = Promise::new(&self.ctx).map_err(engine_error)?;
        Ok(PromiseCapability {
            promise: promise.into_value(),
            resolve: resolve.into_value(),
            reject: reject.into_value(),
        })
    }

    fn promise_state(&self, value: &Value<'js>) -> Option<PromiseState<Value<'js>>> {
        let promise = value.as_promise()?;
        Some(match promise.state() {
            rquickjs::promise::PromiseState::Pending => PromiseState::Pending,
            rquickjs::promise::PromiseState::Resolved => {
                PromiseState::Fulfilled(promise.result::<Value<'js>>()?.ok()?)
            }
            rquickjs::promise::PromiseState::Rejected => {
                let reason = match promise.result::<Value<'js>>() {
                    Some(Err(rquickjs::Error::Exception)) => self.ctx.catch(),
                    Some(Ok(value)) => value,
                    _ => self.undefined(),
                };
                PromiseState::Rejected(reason)
            }
        })
    }

    fn enqueue_microtask(&self, function: &Value<'js>) -> JsResult<()> {
        if !function.is_function() {
            return Err(self.throw_type_error("the microtask is not a function"));
        }
        let mut argv = [function.as_raw()];
        // SAFETY: `argv` holds one live value of this context; the engine
        // duplicates the arguments it queues.
        let status = unsafe {
            qjs::JS_EnqueueJob(
                self.ctx.as_raw().as_ptr(),
                Some(run_job),
                1,
                argv.as_mut_ptr(),
            )
        };
        if status < 0 {
            return Err(JsError::Exception);
        }
        Ok(())
    }

    fn perform_microtask_checkpoint(&self) -> Vec<Value<'js>> {
        let mut thrown = Vec::new();
        while thrown.len() < MAX_JOB_FAILURES {
            match self.ctx.drain_jobs() {
                Ok(()) => break,
                Err(error) => thrown.push(
                    error
                        .into_value(&self.ctx)
                        .unwrap_or_else(|_| self.undefined()),
                ),
            }
        }
        thrown
    }

    fn take_rejections(&self) -> Vec<Rejection<Value<'js>>> {
        let tracked = std::mem::take(&mut *self.rejections.borrow_mut());
        tracked
            .into_iter()
            .filter_map(|(promise, reason, handled)| {
                Some(Rejection {
                    promise: promise.restore(&self.ctx).ok()?,
                    reason: reason.restore(&self.ctx).ok()?,
                    handled,
                })
            })
            .collect()
    }

    fn persist(&self, value: Value<'js>) -> Persistent<Value<'static>> {
        Persistent::save(&self.ctx, value)
    }

    fn restore(&self, handle: &Persistent<Value<'static>>) -> JsResult<Value<'js>> {
        handle.clone().restore(&self.ctx).map_err(engine_error)
    }

    fn eval_script(&self, source: &str, name: &str) -> JsResult<Value<'js>> {
        bytecode::eval(&self.ctx, source, name).map_err(engine_error)
    }

    fn eval_module(&self, source: &str, name: &str) -> JsResult<Value<'js>> {
        let module = declare_module(&self.ctx, name, source.to_string()).map_err(engine_error)?;
        module
            .eval()
            .map(|(_, promise)| promise.into_value())
            .map_err(engine_error)
    }

    fn json_stringify(&self, value: &Value<'js>) -> JsResult<Option<String>> {
        self.ctx
            .json_stringify(value.clone())
            .map_err(engine_error)?
            .map(|text| text.to_string().map_err(engine_error))
            .transpose()
    }

    fn json_parse(&self, text: &str) -> JsResult<Value<'js>> {
        self.ctx.json_parse(text).map_err(engine_error)
    }
}
