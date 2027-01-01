//! [`JsEngine`] and [`JsRuntime`] on `bmux_js`, the owned ECMAScript engine.
//!
//! Each engine is one `bmux_js::Runtime` (one heap, realm and job queue) with a heap limit
//! and a turn deadline. Value handles that hold heap cells are locals: slots on the root
//! table's handle scope stack (no allocation per handle). A scope opens for each
//! [`JsEngine::enter`] and for each native callback invocation and ends with it; a
//! callback's result leaves its scope as the engine value it returns. Values kept longer
//! than their scope (in host data structures, across turns) are [`JsRuntime::persist`]ed.
//! Pending exceptions live in the engine until [`JsRuntime::catch`] takes them, as the
//! contract describes.

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::Instant;

use bmux_js::host::{HostProperty, LocalSlot, RootTable, Rooted, SettledState};
use bmux_js::value::{PropertyKey, Termination};
use bmux_js::{Runtime, RuntimeOptions, Throw, Value};

pub use bmux_js::bytecode::stats as code_stats;

mod definitions;
mod image_key;
/// Collection timing for benchmarks: a process-wide observer of every `bmux_js` collection.
pub use bmux_js::heap::{CollectionEvent, set_collection_observer};
pub use bmux_js::heap::{limit_free_memory, release_free_memory, release_thread_memory};
pub use bmux_js::stack::set_thread_stack;
/// Documents set up from the process's realm image of the prelude's definitions, and whether
/// it has one (diagnostics).
pub use definitions::stats as definitions_image_stats;
pub use image_key::ImageKey;

use crate::runtime::{
    BoundFn, BoundState, Call, ClassSpec, EngineLimits, JsEngine, JsError, JsResult, JsRuntime,
    ListSpec, ModuleLoader, NativeFn, PromiseCapability, PromiseState, Property, RealmId,
    Rejection, ValueKind,
};

/// Approximate native stack one nested call level needs, used to derive the call depth limit.
const STACK_BYTES_PER_CALL: usize = 256;

/// A value handle. A heap cell is held through a local slot of the scope the handle was
/// made in (valid until that scope ends) or a persistent root.
#[derive(Debug, Clone)]
pub struct BmuxJsValue {
    value: Value,
    handle: Handle,
}

#[derive(Debug, Clone)]
enum Handle {
    /// An immediate value (no heap cell), or a native call's `this` or argument: the engine
    /// roots those for the call (from the caller's registers, or its scratch roots), which
    /// is as long as the call's scope and its handles last.
    None,
    /// A slot on the handle scope stack.
    Local(Rc<RootTable>, LocalSlot),
    /// A persistent root (a restored [`BmuxJsPersistent`]).
    Root(Rooted),
}

impl BmuxJsValue {
    /// The engine value.
    ///
    /// # Panics
    ///
    /// * With debug assertions, when the handle is a local whose scope has ended.
    #[must_use]
    pub fn value(&self) -> Value {
        match &self.handle {
            Handle::None => self.value.clone(),
            Handle::Local(roots, slot) => roots.local_value(*slot).unwrap_or_else(|| {
                debug_assert!(false, "a value handle was used after its scope ended");
                Value::Undefined
            }),
            Handle::Root(root) => root.value(),
        }
    }
}

/// A handle that keeps a value alive across scopes.
#[derive(Debug, Clone)]
pub struct BmuxJsPersistent(Rooted);

/// What is pending after an operation failed.
enum Pending {
    Thrown(Rooted),
    Terminated(Termination),
}

struct Shared {
    roots: Rc<RootTable>,
    pending: RefCell<Option<Pending>>,
    /// The compile hook, installed in every realm (see `JsEngine::hook_compile_strings`).
    compile_hook: RefCell<Option<bmux_js::CompileHook>>,
    /// Emptied argument vectors of bound calls, for the next calls (see `bound_call`).
    arg_lists: RefCell<Vec<Vec<BmuxJsValue>>>,
    /// The atom base the runtime started on (part of a definitions image's key).
    start_base: Option<std::sync::Arc<bmux_js::atoms::AtomBase>>,
    /// Whether scripts are profiled (part of the key).
    script_profile: bool,
    /// The prelude's definitions the realm was copied from ([`JsEngine::new_document`]).
    defined: Option<std::sync::Arc<definitions::Definitions>>,
}

impl Shared {
    /// The key a definitions image of this engine's realm is captured or restored under.
    fn key(&self, hosts_events: bool) -> ImageKey {
        image_key(self.start_base.clone(), hosts_events, self.script_profile)
    }

    /// A handle to `value` in the current scope. Strings and `BigInt`s are heap cells too.
    fn local(&self, value: Value) -> BmuxJsValue {
        let handle = if value.as_cell().is_some() {
            Handle::Local(Rc::clone(&self.roots), self.roots.local(value.clone()))
        } else {
            Handle::None
        };
        BmuxJsValue { value, handle }
    }
}

/// A `bmux_js` heap.
pub struct BmuxJsEngine {
    runtime: RefCell<Box<Runtime>>,
    shared: Rc<Shared>,
    deadline: Rc<Cell<Option<Instant>>>,
    loader: Rc<RefCell<Option<Rc<dyn ModuleLoader>>>>,
    /// Where the script profile goes when the engine is dropped
    /// (`BMUX_JS_SCRIPT_PROFILE`, a diagnostics hook for benchmarks).
    profile_out: Option<std::path::PathBuf>,
    /// The frozen atom base the runtime's atom ids agree with: the one it started from, or
    /// the one it froze (see [`BmuxJsEngine::image_key`]).
    atom_base: RefCell<Option<std::sync::Arc<bmux_js::atoms::AtomBase>>>,
}

/// The local time zone of every engine (UTC; the realm image key holds it).
const TZ_OFFSET_MINUTES: i32 = 0;

impl BmuxJsEngine {
    /// The key a realm image of this engine's realm, captured after the prelude's
    /// definitions, would be captured or restored under (see [`ImageKey`]). `hosts_events`
    /// is the document's [`crate::WebHost::hosts_events`].
    #[must_use]
    pub fn image_key(&self, hosts_events: bool) -> ImageKey {
        image_key(
            self.atom_base.borrow().clone(),
            hosts_events,
            self.profile_out.is_some(),
        )
    }

    /// The runtime options of an engine with `limits`.
    fn options(limits: EngineLimits) -> RuntimeOptions {
        RuntimeOptions {
            max_steps: None,
            max_heap_bytes: Some(usize::try_from(limits.memory_bytes).unwrap_or(usize::MAX)),
            max_call_depth: (limits.stack_bytes / STACK_BYTES_PER_CALL).clamp(64, 4000),
            clock: Some(Box::new(wall_clock)),
            tz_offset_minutes: TZ_OFFSET_MINUTES,
            atom_base: ATOM_BASE.get().cloned(),
            // Stress runs return every empty region at each collection and fault on any
            // stale handle into one.
            protect_uncommitted_heap: gc_stress().is_some() || cfg!(debug_assertions),
            ..RuntimeOptions::default()
        }
    }

    /// An engine over `runtime` (made with [`BmuxJsEngine::options`]; `defined`: copied from
    /// the prelude's definitions).
    fn with_runtime(
        mut runtime: Box<Runtime>,
        profile_out: Option<std::path::PathBuf>,
        defined: Option<std::sync::Arc<definitions::Definitions>>,
    ) -> Self {
        let start_base = ATOM_BASE.get().cloned();
        let atom_base = RefCell::new(start_base.clone());
        let loader: Rc<RefCell<Option<Rc<dyn ModuleLoader>>>> = Rc::new(RefCell::new(None));
        runtime.set_module_host(Box::new(Modules(Rc::clone(&loader))));
        // HTML's HostPromiseRejectionTracker: the host notifies the page of unhandled
        // rejections after each microtask checkpoint (see `JsRuntime::take_rejections`).
        runtime.set_rejection_tracking(true);
        // Each document has its own `Math.random()` sequence (the run's in a simulation).
        let mut seed = [0; 8];
        if switchy_random::secure_fill_bytes(&mut seed).is_ok() {
            runtime.set_random_seed(u64::from_ne_bytes(seed));
        }
        runtime.set_young_bytes(YOUNG_BYTES);
        if let Some(bytes) = gc_stress() {
            runtime.set_gc_interval(Some(bytes));
        }
        runtime.set_module_code_cache(Some(Rc::new(ModuleCache)));
        if defined.is_none() {
            runtime.set_script_code_cache(Some(Rc::new(ModuleCache)));
        }
        let shared = Rc::new(Shared {
            roots: runtime.root_table(),
            pending: RefCell::new(None),
            compile_hook: RefCell::new(None),
            arg_lists: RefCell::new(Vec::new()),
            start_base,
            script_profile: profile_out.is_some(),
            defined,
        });
        let deadline = runtime.deadline_handle();
        if profile_out.is_some() {
            runtime.set_script_profile(true);
        }
        Self {
            runtime: RefCell::new(runtime),
            shared,
            deadline,
            loader,
            profile_out,
            atom_base,
        }
    }
}

/// The page's modules as the runtime asks for them. Failures are `TypeError`s, as HTML reports
/// those of fetches.
struct Modules(Rc<RefCell<Option<Rc<dyn ModuleLoader>>>>);

impl Modules {
    fn loader(&self) -> Result<Rc<dyn ModuleLoader>, String> {
        self.0
            .borrow()
            .clone()
            .ok_or_else(|| "modules are not supported".to_string())
    }
}

const fn module_failure(message: String) -> bmux_js::module::ModuleFailure {
    bmux_js::module::ModuleFailure {
        class: "TypeError",
        message,
        code: None,
    }
}

impl bmux_js::module::ModuleHost for Modules {
    fn resolve(
        &mut self,
        realm: bmux_js::Realm,
        specifier: &str,
        referrer: &str,
    ) -> Result<String, bmux_js::module::ModuleFailure> {
        self.loader()
            .and_then(|loader| loader.resolve_in(RealmId(realm.index()), referrer, specifier))
            .map_err(module_failure)
    }

    fn fetch(
        &mut self,
        realm: bmux_js::Realm,
        name: &str,
        _referrer: &str,
    ) -> Result<String, bmux_js::module::ModuleFailure> {
        self.loader()
            .and_then(|loader| loader.load_in(RealmId(realm.index()), name))
            .map_err(module_failure)
    }

    fn is_ready(&mut self, realm: bmux_js::Realm, name: &str) -> bool {
        self.loader()
            .is_ok_and(|loader| loader.is_ready_in(RealmId(realm.index()), name))
    }
}

/// The key of a definitions image of a realm started on `atom_base` (see [`ImageKey`]).
fn image_key(
    atom_base: Option<std::sync::Arc<bmux_js::atoms::AtomBase>>,
    hosts_events: bool,
    script_profile: bool,
) -> ImageKey {
    ImageKey {
        atom_base,
        prelude: (
            crate::platform::PRELUDE.as_ptr().addr(),
            crate::platform::PRELUDE.len(),
        ),
        hosts_events,
        // `JsRuntime::has_wrapper_table`.
        wrapper_table: true,
        tz_offset_minutes: TZ_OFFSET_MINUTES,
        time_zone: None,
        script_profile,
    }
}

/// Where the script profile goes (`BMUX_JS_SCRIPT_PROFILE`): benchmarks ask for a profile of
/// where scripts spend their instructions.
fn profile_out() -> Option<std::path::PathBuf> {
    std::env::var_os("BMUX_JS_SCRIPT_PROFILE").map(std::path::PathBuf::from)
}

impl Drop for BmuxJsEngine {
    fn drop(&mut self) {
        let Some(path) = &self.profile_out else {
            return;
        };
        let Ok(mut runtime) = self.runtime.try_borrow_mut() else {
            return;
        };
        let mut lines = String::new();
        for (name, count) in runtime.take_script_profile() {
            use std::fmt::Write as _;
            let _ = writeln!(lines, "{count}\t{name}");
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            use std::io::Write;
            let _ = file.write_all(lines.as_bytes());
        }
    }
}

impl std::fmt::Debug for BmuxJsEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BmuxJsEngine").finish_non_exhaustive()
    }
}

/// What a page's scripts may allocate between collections (four times as much between
/// those of the whole heap). Pages allocate tens of MiB while they load, most of which stays: with less,
/// a load collected dozens of times. A page takes up to 16 MiB more for it.
const YOUNG_BYTES: usize = 4 << 20;

fn wall_clock() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

impl JsEngine for BmuxJsEngine {
    type Runtime<'js> = BmuxJsRuntime<'js>;

    fn new(limits: EngineLimits) -> Result<Self, String> {
        let runtime = Box::new(Runtime::new(Self::options(limits)));
        Ok(Self::with_runtime(runtime, profile_out(), None))
    }

    fn new_document(limits: EngineLimits, hosts_events: bool) -> Result<(Self, bool), String> {
        let profile = profile_out();
        let key = image_key(ATOM_BASE.get().cloned(), hosts_events, profile.is_some());
        if let Some(defined) = definitions::for_key(&key) {
            let copy = Runtime::from_realm_image_with_cache(
                Self::options(limits),
                &defined.realm,
                Rc::new(ModuleCache),
            );
            if let Some(runtime) = copy {
                definitions::restored();
                return Ok((
                    Self::with_runtime(Box::new(runtime), profile, Some(defined)),
                    true,
                ));
            }
        }
        let runtime = Box::new(Runtime::new(Self::options(limits)));
        Ok((Self::with_runtime(runtime, profile, None), false))
    }

    fn set_deadline(&self, deadline: Option<Instant>) {
        self.deadline.set(deadline);
    }

    fn deadline(&self) -> Rc<Cell<Option<Instant>>> {
        Rc::clone(&self.deadline)
    }

    fn setup_done(&self) {
        // The second setup of the process freezes its table (a process that opens one
        // document never pays for a base it would not use).
        static SETUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let setups = SETUPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if setups >= 1 && ATOM_BASE.get().is_none() {
            let base = std::sync::Arc::new(self.runtime.borrow().freeze_atoms());
            if ATOM_BASE.set(std::sync::Arc::clone(&base)).is_ok() {
                // This runtime's atoms are the base's.
                *self.atom_base.borrow_mut() = Some(base);
            }
        }
    }

    fn set_module_loader(&self, loader: Rc<dyn ModuleLoader>) {
        *self.loader.borrow_mut() = Some(loader);
    }

    fn enter<T>(&self, body: impl for<'js> FnOnce(&Self::Runtime<'js>) -> T) -> T {
        let mut runtime = self.runtime.borrow_mut();
        runtime.host_safe_point();
        let mark = self.shared.roots.locals_mark();
        let scope = BmuxJsRuntime::new(&mut runtime, Rc::clone(&self.shared));
        let result = body(&scope);
        self.shared.roots.release_locals(mark);
        result
    }

    fn collect_garbage(&self) {
        if let Ok(mut runtime) = self.runtime.try_borrow_mut() {
            runtime.host_safe_point();
            runtime.collect_garbage();
        }
    }

    fn retry_imports(&self) {
        self.runtime.borrow_mut().retry_imports();
    }

    fn has_waiting_imports(&self) -> bool {
        self.runtime.borrow().has_waiting_imports()
    }

    fn set_script_profile(&self, on: bool) {
        self.runtime.borrow_mut().set_script_profile(on);
    }

    fn take_script_profile(&self) -> Vec<(String, u64)> {
        self.runtime.borrow_mut().take_script_profile()
    }

    fn offer_code(&self, min_bytes: usize) -> bool {
        self.runtime
            .try_borrow_mut()
            .is_ok_and(|mut rt| rt.offer_compiled_code(min_bytes))
    }

    fn hook_compile_strings(&self, active: Rc<Cell<bool>>) -> bool {
        // The hook asks the current realm's page, so every realm (frame) gets the same one.
        let hook: bmux_js::CompileHook = Rc::new(move |rt, request| {
            if active.get() {
                compile_strings(rt, request)
            } else {
                Ok(match request.code {
                    Value::String(code) => Some(*code),
                    _ => None,
                })
            }
        });
        *self.shared.compile_hook.borrow_mut() = Some(Rc::clone(&hook));
        self.runtime.borrow_mut().set_compile_hook(Some(hook));
        true
    }
}

/// `HostEnsureCanCompileStrings` / `HostGetCodeForEval`: asks the page's
/// `__bmux.compileStrings(code, kind, args)` (see `JsEngine::hook_compile_strings`); before
/// the page installs it, strings compile as the language has them.
fn compile_strings(
    rt: &mut Runtime,
    request: &bmux_js::CompileRequest<'_>,
) -> bmux_js::JsResult<Option<bmux_js::JsStr>> {
    let global = Value::Object(rt.global_object());
    let key = rt.key("__bmux");
    let engine = rt.get_v(&global, key)?;
    let hook = if matches!(engine, Value::Object(_)) {
        let key = rt.key("compileStrings");
        rt.get_v(&engine, key)?
    } else {
        Value::Undefined
    };
    if !matches!(hook, Value::Object(_)) {
        return Ok(match request.code {
            Value::String(code) => Some(*code),
            _ => None,
        });
    }
    let kind = match request.kind {
        bmux_js::CompileKind::DirectEval => "direct",
        bmux_js::CompileKind::IndirectEval => "indirect",
        bmux_js::CompileKind::Function(_) => "function",
    };
    let args = Value::Object(rt.new_array(request.args.to_vec()));
    let code = match request.kind {
        bmux_js::CompileKind::Function(_) => rt.string_value(request.source),
        _ => request.code.clone(),
    };
    let kind = rt.string_value(kind);
    let result = rt.call(&hook, &engine, &[code, kind, args])?;
    Ok(match result {
        Value::String(code) => Some(code),
        _ => None,
    })
}

/// A scope of a [`BmuxJsEngine`].
pub struct BmuxJsRuntime<'js> {
    runtime: *mut Runtime,
    shared: Rc<Shared>,
    scope: PhantomData<&'js mut Runtime>,
}

impl std::fmt::Debug for BmuxJsRuntime<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BmuxJsRuntime").finish_non_exhaustive()
    }
}

/// A native callback with its scope lifetime erased (see [`BmuxJsRuntime::host_fn`]).
type ErasedNative = dyn Fn(&BmuxJsRuntime<'static>, Call<BmuxJsValue>) -> JsResult<BmuxJsValue>;

/// What a realm's bound functions read ([`Runtime::set_realm_host_data`]): the handle tables
/// and the bindings' state.
struct BoundRealm {
    shared: Rc<Shared>,
    state: BoundState,
}

/// The entry point of every bound function: `key` is its [`BoundFn`], the state is its
/// realm's.
fn bound_call(
    rt: &mut Runtime,
    key: usize,
    datum: u32,
    this: &Value,
    args: &[Value],
) -> Result<Value, Throw> {
    let Some(realm) = rt
        .realm_host_data()
        .and_then(|d| Rc::clone(d).downcast::<BoundRealm>().ok())
    else {
        return Err(Throw::Value(rt.new_error(
            "TypeError",
            "a bound function runs outside its document",
        )));
    };
    // SAFETY: `key` was made from a `BoundFn` for `BmuxJsRuntime` (`new_bound_function`), a
    // function pointer of the same size; `'js` is erased as in `host_fn`: the scope handed to
    // it is created here for this call.
    let f = unsafe { std::mem::transmute::<usize, BoundFn<'_, BmuxJsRuntime<'_>>>(key) };
    let mark = realm.shared.roots.locals_mark();
    let scope = BmuxJsRuntime::new(rt, Rc::clone(&realm.shared));
    // The engine roots `this` and the arguments for the call, so they need no local slots.
    let arg = |value: &Value| BmuxJsValue {
        value: value.clone(),
        handle: Handle::None,
    };
    // Argument vectors are reused (bound functions get the call lent): a nested call takes
    // another from the pool.
    let mut list = realm
        .shared
        .arg_lists
        .borrow_mut()
        .pop()
        .unwrap_or_default();
    list.extend(args.iter().map(arg));
    let call = Call {
        this: arg(this),
        args: list,
    };
    let result = f(&scope, &realm.state, &call, datum)
        .map(|v| v.value())
        .map_err(|e| scope.rethrow(e));
    realm.shared.roots.release_locals(mark);
    let mut list = call.args;
    list.clear();
    let mut pool = realm.shared.arg_lists.borrow_mut();
    if pool.len() < 8 && list.capacity() <= 16 {
        pool.push(list);
    }
    result
}

impl<'js> BmuxJsRuntime<'js> {
    const fn new(runtime: &mut Runtime, shared: Rc<Shared>) -> Self {
        Self {
            runtime: std::ptr::from_mut(runtime),
            shared,
            scope: PhantomData,
        }
    }

    /// Runs `f` on the engine runtime. `f` must not re-enter `with` (it never gets `self`).
    fn with<T>(&self, f: impl FnOnce(&mut Runtime) -> T) -> T {
        // SAFETY: the pointer comes from the `&mut Runtime` this scope was created from (the
        // engine's borrow in `enter`, or the runtime a native callback received), which
        // outlives the scope. Scopes nest strictly: an inner scope is only created inside a
        // native callback while the outer `with` call is suspended in the engine, so the
        // mutable reference made here is the only live one while `f` runs.
        f(unsafe { &mut *self.runtime })
    }

    fn wrap(&self, value: Value) -> BmuxJsValue {
        self.shared.local(value)
    }

    /// Records a failed engine operation as the pending exception.
    fn fail(&self, throw: Throw) -> JsError {
        let pending = match throw {
            Throw::Value(v) => Pending::Thrown(self.shared.roots.root(v)),
            Throw::Terminate(t) => Pending::Terminated(t),
        };
        *self.shared.pending.borrow_mut() = Some(pending);
        JsError::Exception
    }

    fn fail_host(&self, error: bmux_js::JsError) -> JsError {
        match error {
            bmux_js::JsError::Syntax(e) => {
                let name = if e.too_deep {
                    "RangeError"
                } else {
                    "SyntaxError"
                };
                let v = self.with(|rt| rt.new_error(name, &e.message));
                self.fail(Throw::Value(v))
            }
            bmux_js::JsError::Thrown { value, .. } => self.fail(Throw::Value(value)),
            bmux_js::JsError::Terminated(t) => self.fail(Throw::Terminate(t)),
        }
    }

    fn lift<T>(&self, result: Result<T, Throw>) -> JsResult<T> {
        result.map_err(|t| self.fail(t))
    }

    /// The completion a native callback's error becomes inside the engine.
    fn rethrow(&self, error: JsError) -> Throw {
        match error {
            JsError::Exception => match self.shared.pending.borrow_mut().take() {
                Some(Pending::Thrown(v)) => Throw::Value(v.value()),
                Some(Pending::Terminated(t)) => Throw::Terminate(t),
                None => Throw::Value(self.with(|rt| rt.new_error("Error", "unknown error"))),
            },
            JsError::Message(message) => {
                Throw::Value(self.with(|rt| rt.new_error("Error", &message)))
            }
        }
    }

    fn object(&self, value: &BmuxJsValue) -> JsResult<Value> {
        let v = value.value();
        if v.is_object() {
            Ok(v)
        } else {
            Err(self.throw_type_error("not an object"))
        }
    }

    /// The engine closure for a native callback.
    fn host_fn(
        &self,
        native: NativeFn<'js, Self>,
    ) -> impl Fn(&mut Runtime, &Value, &[Value]) -> Result<Value, Throw> + 'static {
        // SAFETY: `'js` is the universally quantified lifetime of `JsEngine::enter`'s body,
        // so a `'js` closure can only capture data that outlives every scope (`'static` data
        // and the `'static` value handles of this module); erasing it to `'static` lets the
        // engine own the closure. The scope handed to the closure is created per call from
        // the runtime the engine passes in.
        let native: Box<ErasedNative> = unsafe {
            std::mem::transmute::<
                Box<dyn Fn(&BmuxJsRuntime<'js>, Call<BmuxJsValue>) -> JsResult<BmuxJsValue> + 'js>,
                Box<ErasedNative>,
            >(native)
        };
        let shared = Rc::clone(&self.shared);
        move |rt: &mut Runtime, this: &Value, args: &[Value]| {
            // The call's handle scope: the result leaves it as the engine value returned.
            let mark = shared.roots.locals_mark();
            let scope = BmuxJsRuntime::new(rt, Rc::clone(&shared));
            let call = Call {
                this: scope.wrap(this.clone()),
                args: args.iter().map(|a| scope.wrap(a.clone())).collect(),
            };
            let result = native(&scope, call)
                .map(|v| v.value())
                .map_err(|e| scope.rethrow(e));
            shared.roots.release_locals(mark);
            result
        }
    }

    /// The engine identity of bound function `f` with `datum`; the current realm keeps
    /// `state` (one per realm) for it to read.
    fn bound_id(
        &self,
        f: BoundFn<'js, Self>,
        state: &BoundState,
        datum: u32,
    ) -> bmux_js::object::HostId {
        let shared = Rc::clone(&self.shared);
        self.with(|rt| {
            let current = rt
                .realm_host_data()
                .and_then(|d| d.downcast_ref::<BoundRealm>())
                .is_some_and(|r| Rc::ptr_eq(&r.state, state));
            if !current {
                rt.set_realm_host_data(Rc::new(BoundRealm {
                    shared,
                    state: Rc::clone(state),
                }));
            }
        });
        bmux_js::object::HostId {
            call: bound_call,
            key: f as usize,
            datum,
        }
    }

    fn function(&self, name: &str, length: u32, native: NativeFn<'js, Self>) -> BmuxJsValue {
        let f = self.host_fn(native);
        let v = self.with(|rt| rt.create_function(name, length, f));
        self.wrap(v)
    }

    fn global_function(&self, path: &[&str]) -> JsResult<BmuxJsValue> {
        let mut value = self.global();
        for key in path {
            value = self.get(&value, key)?;
        }
        Ok(value)
    }
}

impl<'js> JsRuntime<'js> for BmuxJsRuntime<'js> {
    type Value = BmuxJsValue;
    type Persistent = BmuxJsPersistent;

    fn undefined(&self) -> BmuxJsValue {
        self.wrap(Value::Undefined)
    }

    fn null(&self) -> BmuxJsValue {
        self.wrap(Value::Null)
    }

    fn boolean(&self, value: bool) -> BmuxJsValue {
        self.wrap(Value::Bool(value))
    }

    fn number(&self, value: f64) -> BmuxJsValue {
        self.wrap(Value::Number(value))
    }

    fn string(&self, value: &str) -> JsResult<BmuxJsValue> {
        let v = self.with(|rt| rt.string_value(value));
        Ok(self.wrap(v))
    }

    fn kind(&self, value: &BmuxJsValue) -> ValueKind {
        match value.value() {
            Value::Undefined | Value::Empty => ValueKind::Undefined,
            Value::Null => ValueKind::Null,
            Value::Bool(_) => ValueKind::Boolean,
            Value::Number(_) => ValueKind::Number,
            Value::String(_) => ValueKind::String,
            Value::Symbol(_) => ValueKind::Symbol,
            Value::BigInt(_) => ValueKind::BigInt,
            v @ Value::Object(_) => self.with(|rt| {
                if rt.is_array_object(&v) {
                    ValueKind::Array
                } else if rt.is_callable(&v) {
                    ValueKind::Function
                } else {
                    ValueKind::Object
                }
            }),
        }
    }

    fn to_bool(&self, value: &BmuxJsValue) -> bool {
        self.with(|rt| rt.truthy(&value.value()))
    }

    fn to_number(&self, value: &BmuxJsValue) -> JsResult<f64> {
        let r = self.with(|rt| rt.to_number(&value.value()));
        self.lift(r)
    }

    fn to_string(&self, value: &BmuxJsValue) -> JsResult<String> {
        let r = self.with(|rt| rt.to_string(&value.value()).map(|s| rt.string_text(s)));
        self.lift(r)
    }

    fn with_str<T>(&self, value: &BmuxJsValue, f: impl FnOnce(&str) -> T) -> JsResult<T> {
        // Short ASCII strings (method names, fonts, colors) are copied to the stack; `f` runs
        // outside the engine borrow.
        let mut buf = [0_u8; 64];
        let copied = match value.value() {
            Value::String(s) => self.with(|rt| rt.copy_ascii(s, &mut buf)),
            _ => None,
        };
        if let Some(n) = copied
            && let Ok(text) = std::str::from_utf8(&buf[..n])
        {
            return Ok(f(text));
        }
        self.to_string(value).map(|text| f(&text))
    }

    fn global(&self) -> BmuxJsValue {
        let v = self.with(|rt| Value::Object(rt.global_object()));
        self.wrap(v)
    }

    fn new_object(&self) -> JsResult<BmuxJsValue> {
        let v = self.with(|rt| Value::Object(rt.new_object()));
        Ok(self.wrap(v))
    }

    fn new_array(&self, items: Vec<BmuxJsValue>) -> JsResult<BmuxJsValue> {
        let values = items.iter().map(BmuxJsValue::value).collect();
        let v = self.with(|rt| Value::Object(rt.new_array(values)));
        Ok(self.wrap(v))
    }

    fn array_items(&self, value: &BmuxJsValue) -> JsResult<Vec<BmuxJsValue>> {
        let v = self.object(value)?;
        let Value::Object(g) = v else {
            return Ok(Vec::new());
        };
        let len = self.with(|rt| rt.length_of_array_like(g));
        let len = self.lift(len)?;
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        let mut out = Vec::with_capacity(len.min(1024) as usize);
        // Indices below `u32::MAX` are array indices: keys without interning.
        for i in 0..len {
            let item = self.with(|rt| rt.get(g, PropertyKey::Index(i)));
            out.push(self.wrap(self.lift(item)?));
        }
        Ok(out)
    }

    fn array_numbers(&self, value: &BmuxJsValue) -> JsResult<Vec<f64>> {
        if let Value::Object(g) = value.value()
            && let Some(numbers) = self.with(|rt| rt.dense_numbers(g))
        {
            return Ok(numbers);
        }
        self.array_items(value)?
            .iter()
            .map(|item| self.to_number(item))
            .collect()
    }

    fn new_bytes(&self, bytes: &[u8]) -> JsResult<BmuxJsValue> {
        let r = self.with(|rt| rt.new_uint8_array(bytes));
        Ok(self.wrap(self.lift(r)?))
    }

    fn bytes(&self, value: &BmuxJsValue) -> Option<Vec<u8>> {
        self.with(|rt| rt.view_bytes(&value.value()))
    }

    fn get(&self, object: &BmuxJsValue, key: &str) -> JsResult<BmuxJsValue> {
        let o = self.object(object)?;
        let r = self.with(|rt| {
            let k = rt.key(key);
            rt.get_v(&o, k)
        });
        Ok(self.wrap(self.lift(r)?))
    }

    fn own_value(&self, object: &BmuxJsValue, key: &str) -> JsResult<BmuxJsValue> {
        let Value::Object(g) = self.object(object)? else {
            return Ok(self.undefined());
        };
        let value = self.with(|rt| {
            let k = rt.key(key);
            rt.own_value(g, k)
        });
        Ok(self.wrap(value))
    }

    fn set(&self, object: &BmuxJsValue, key: &str, value: BmuxJsValue) -> JsResult<()> {
        let o = self.object(object)?;
        let Value::Object(g) = o else {
            return Ok(());
        };
        let r = self.with(|rt| {
            let k = rt.key(key);
            rt.set(g, k, value.value(), &o)
        });
        self.lift(r).map(|_| ())
    }

    fn define(
        &self,
        object: &BmuxJsValue,
        key: &str,
        property: Property<BmuxJsValue>,
    ) -> JsResult<()> {
        let o = self.object(object)?;
        let host = HostProperty {
            value: property.value.as_ref().map(BmuxJsValue::value),
            get: property.get.as_ref().map(BmuxJsValue::value),
            set: property.set.as_ref().map(BmuxJsValue::value),
            writable: property.writable,
            enumerable: property.enumerable,
            configurable: property.configurable,
        };
        let r = self.with(|rt| rt.define_host_property(&o, key, host));
        self.lift(r)
    }

    fn keys(&self, object: &BmuxJsValue) -> JsResult<Vec<String>> {
        let o = self.object(object)?;
        let r = self.with(|rt| rt.own_enumerable_keys(&o));
        self.lift(r)
    }

    fn instance_of(&self, value: &BmuxJsValue, constructor: &BmuxJsValue) -> JsResult<bool> {
        let v = value.value();
        if !v.is_object() {
            return Ok(false);
        }
        let r = self.with(|rt| rt.instance_of(&v, &constructor.value()));
        self.lift(r)
    }

    fn new_function(
        &self,
        name: &str,
        length: u32,
        native: NativeFn<'js, Self>,
    ) -> JsResult<BmuxJsValue> {
        Ok(self.function(name, length, native))
    }

    fn new_bound_function(
        &self,
        name: &str,
        length: u32,
        f: BoundFn<'js, Self>,
        state: &BoundState,
        datum: u32,
    ) -> JsResult<BmuxJsValue> {
        let id = self.bound_id(f, state, datum);
        let v = self.with(|rt| rt.create_host_function(name, length, id));
        Ok(self.wrap(v))
    }

    fn define_bound_accessor(
        &self,
        target: &BmuxJsValue,
        key: &str,
        (get, set): (BoundFn<'js, Self>, BoundFn<'js, Self>),
        state: &BoundState,
        datum: u32,
    ) -> JsResult<()> {
        let Value::Object(g) = target.value() else {
            return Err(JsError::Message("bound accessors go on objects".into()));
        };
        let get = self.bound_id(get, state, datum);
        let set = self.bound_id(set, state, datum);
        self.with(|rt| rt.define_host_accessor(g, key, get, Some(set), false));
        Ok(())
    }

    fn define_bound_method(
        &self,
        target: &BmuxJsValue,
        key: &str,
        length: u32,
        f: BoundFn<'js, Self>,
        state: &BoundState,
        datum: u32,
    ) -> JsResult<()> {
        let Value::Object(g) = target.value() else {
            return Err(JsError::Message("bound methods go on objects".into()));
        };
        let id = self.bound_id(f, state, datum);
        self.with(|rt| rt.define_host_method(g, key, length, id));
        Ok(())
    }

    fn call(
        &self,
        function: &BmuxJsValue,
        this: BmuxJsValue,
        args: Vec<BmuxJsValue>,
    ) -> JsResult<BmuxJsValue> {
        let f = function.value();
        let args: Vec<Value> = args.iter().map(BmuxJsValue::value).collect();
        let r = self.with(|rt| {
            if rt.is_callable(&f) {
                Ok(rt.call_function(&f, &this.value(), &args))
            } else {
                Err(rt.new_error("TypeError", "not a function"))
            }
        });
        match r {
            Ok(Ok(v)) => Ok(self.wrap(v)),
            Ok(Err(e)) => Err(self.fail_host(e)),
            Err(e) => Err(self.fail(Throw::Value(e))),
        }
    }

    fn construct(
        &self,
        constructor: &BmuxJsValue,
        args: Vec<BmuxJsValue>,
    ) -> JsResult<BmuxJsValue> {
        let c = constructor.value();
        let args: Vec<Value> = args.iter().map(BmuxJsValue::value).collect();
        let r = self.with(|rt| rt.construct_function(&c, &args));
        Ok(self.wrap(self.lift(r)?))
    }

    fn define_class(&self, spec: ClassSpec<'js, Self>) -> JsResult<BmuxJsValue> {
        let prototype = self.new_object()?;
        let init = spec.constructor.map(|native| self.host_fn(native));
        let name = spec.name.clone();
        let constructor = {
            let v = self.with(|rt| {
                rt.create_constructor(&name, 0, move |rt, _this, args, new_target| {
                    let Some(new_target) = new_target else {
                        return Err(Throw::Value(rt.new_error(
                            "TypeError",
                            "Class constructor cannot be invoked without 'new'",
                        )));
                    };
                    let Some(init) = &init else {
                        return Err(Throw::Value(
                            rt.new_error("TypeError", "Illegal constructor"),
                        ));
                    };
                    let this = rt.create_from_constructor(new_target)?;
                    init(rt, &this, args)?;
                    Ok(this)
                })
            });
            self.wrap(v)
        };
        self.define(
            &constructor,
            "prototype",
            Property::value(prototype.clone()).hidden().frozen(),
        )?;
        self.define(
            &prototype,
            "constructor",
            Property::value(constructor.clone()).hidden(),
        )?;
        if let Some(parent) = spec.parent {
            let parent_proto = self.get(&parent, "prototype")?;
            let (p, pp, c, pv) = (
                prototype.value(),
                parent_proto.value(),
                constructor.value(),
                parent.value(),
            );
            let r = self.with(|rt| {
                rt.set_prototype(&p, Some(&pp))?;
                rt.set_prototype(&c, Some(&pv))
            });
            self.lift(r)?;
        }
        for (method, native) in spec.methods {
            let f = self.function(&method, 0, native);
            self.define(&prototype, &method, Property::value(f).hidden())?;
        }
        for (accessor, get, set) in spec.accessors {
            let get = get.map(|native| self.function(&format!("get {accessor}"), 0, native));
            let set = set.map(|native| self.function(&format!("set {accessor}"), 1, native));
            self.define(&prototype, &accessor, Property::accessor(get, set))?;
        }
        for (key, value) in spec.statics {
            self.define(&constructor, &key, Property::value(value).hidden())?;
        }
        Ok(constructor)
    }

    fn throw(&self, value: BmuxJsValue) -> JsError {
        self.fail(Throw::Value(value.value()))
    }

    fn throw_type_error(&self, message: &str) -> JsError {
        let e = self.with(|rt| rt.new_error("TypeError", message));
        self.fail(Throw::Value(e))
    }

    fn throw_dom_exception(&self, name: &str, message: &str) -> JsError {
        let global = self.global();
        let made = self.get(&global, "DOMException").ok().and_then(|ctor| {
            if self.kind(&ctor) != ValueKind::Function {
                return None;
            }
            let args = vec![self.string(message).ok()?, self.string(name).ok()?];
            self.construct(&ctor, args).ok()
        });
        let error = made.unwrap_or_else(|| {
            let e = self.wrap(self.with(|rt| rt.new_error("Error", message)));
            if let Ok(n) = self.string(name) {
                let _ = self.define(&e, "name", Property::value(n).hidden());
            }
            e
        });
        self.throw(error)
    }

    fn catch(&self, error: JsError) -> BmuxJsValue {
        match error {
            JsError::Exception => match self.shared.pending.borrow_mut().take() {
                Some(Pending::Thrown(v)) => self.wrap(v.value()),
                Some(Pending::Terminated(t)) => {
                    // The platform recognizes bounds by these messages (as QuickJS words them).
                    let message = match t {
                        Termination::HeapLimit => "out of memory",
                        Termination::StepLimit | Termination::Interrupted => "interrupted",
                    };
                    self.wrap(self.with(|rt| rt.new_error("InternalError", message)))
                }
                None => self.undefined(),
            },
            JsError::Message(message) => self.wrap(self.with(|rt| rt.new_error("Error", &message))),
        }
    }

    fn new_promise(&self) -> JsResult<PromiseCapability<BmuxJsValue>> {
        let (promise, resolve, reject) = self.with(Runtime::new_pending_promise);
        Ok(PromiseCapability {
            promise: self.wrap(promise),
            resolve: self.wrap(resolve),
            reject: self.wrap(reject),
        })
    }

    fn promise_state(&self, value: &BmuxJsValue) -> Option<PromiseState<BmuxJsValue>> {
        let state = self.with(|rt| rt.promise_state_of(&value.value()))?;
        Some(match state {
            SettledState::Pending => PromiseState::Pending,
            SettledState::Fulfilled(v) => PromiseState::Fulfilled(self.wrap(v)),
            SettledState::Rejected(v) => PromiseState::Rejected(self.wrap(v)),
        })
    }

    fn enqueue_microtask(&self, function: &BmuxJsValue) -> JsResult<()> {
        let f = function.value();
        let queued = self.with(|rt| {
            if rt.is_callable(&f) {
                rt.enqueue_callback(f, Vec::new());
                true
            } else {
                false
            }
        });
        if queued {
            Ok(())
        } else {
            Err(self.throw_type_error("the microtask is not a function"))
        }
    }

    fn perform_microtask_checkpoint(&self) -> Vec<BmuxJsValue> {
        let (result, errors) = self.with(|rt| {
            let r = rt.run_jobs();
            (r, rt.take_job_errors())
        });
        let mut thrown: Vec<BmuxJsValue> = errors.into_iter().map(|e| self.wrap(e)).collect();
        if let Err(e) = result {
            let error = self.fail_host(e);
            thrown.push(self.catch(error));
        }
        thrown
    }

    fn take_rejections(&self) -> Vec<Rejection<BmuxJsValue>> {
        let tracked = self.with(Runtime::take_rejections);
        tracked
            .into_iter()
            .map(|r| Rejection {
                promise: self.wrap(r.promise),
                reason: self.wrap(r.reason),
                handled: r.handled,
            })
            .collect()
    }

    fn persist(&self, value: BmuxJsValue) -> BmuxJsPersistent {
        match value.handle {
            Handle::Root(root) => BmuxJsPersistent(root),
            _ => BmuxJsPersistent(self.shared.roots.root(value.value())),
        }
    }

    fn restore(&self, handle: &BmuxJsPersistent) -> JsResult<BmuxJsValue> {
        if !handle.0.belongs_to(&self.shared.roots) {
            return Err(JsError::Message(
                "the handle belongs to another engine".to_string(),
            ));
        }
        Ok(BmuxJsValue {
            value: handle.0.value(),
            handle: Handle::Root(handle.0.clone()),
        })
    }

    fn eval_script(&self, source: &str, name: &str) -> JsResult<BmuxJsValue> {
        let r = self.with(|rt| eval_cached(rt, source, name));
        match r {
            Ok(v) => Ok(self.wrap(v)),
            Err(e) => Err(self.fail_host(e)),
        }
    }

    fn eval_module(&self, source: &str, name: &str) -> JsResult<BmuxJsValue> {
        let r = self.with(|rt| rt.eval_module(source, name));
        if let Err(e) = r {
            return Err(self.fail_host(e));
        }
        let capability = self.new_promise()?;
        self.call(
            &capability.resolve,
            self.undefined(),
            vec![self.undefined()],
        )?;
        Ok(capability.promise)
    }

    fn json_stringify(&self, value: &BmuxJsValue) -> JsResult<Option<String>> {
        let stringify = self.global_function(&["JSON", "stringify"])?;
        let text = self.call(&stringify, self.undefined(), vec![value.clone()])?;
        if self.kind(&text) == ValueKind::Undefined {
            return Ok(None);
        }
        self.to_string(&text).map(Some)
    }

    fn json_parse(&self, text: &str) -> JsResult<BmuxJsValue> {
        let parse = self.global_function(&["JSON", "parse"])?;
        let text = self.string(text)?;
        self.call(&parse, self.undefined(), vec![text])
    }

    fn create_realm(&self) -> Option<RealmId> {
        let hook = self.shared.compile_hook.borrow().clone();
        let realm = self.with(|rt| {
            let realm = rt.create_realm();
            if let Some(hook) = hook {
                rt.with_realm(realm, |rt| rt.set_compile_hook(Some(hook)));
            }
            realm
        });
        Some(RealmId(realm.index()))
    }

    fn enter_realm(&self, realm: RealmId) -> RealmId {
        let previous = self.with(|rt| rt.enter_realm(bmux_js::Realm::from_index(realm.0)));
        RealmId(previous.index())
    }

    fn current_realm(&self) -> RealmId {
        RealmId(self.with(|rt| rt.current_realm().index()))
    }

    fn caller_realm(&self) -> RealmId {
        RealmId(self.with(|rt| rt.caller_realm().index()))
    }

    fn caller_place(&self) -> Option<(String, u32)> {
        self.with(|rt| rt.caller_place("bmux:"))
    }

    fn get_by(&self, object: &BmuxJsValue, key: &BmuxJsValue) -> JsResult<BmuxJsValue> {
        let o = self.object(object)?;
        let key = key.value();
        let r = self.with(|rt| rt.get_by_value(&o, &key));
        Ok(self.wrap(self.lift(r)?))
    }

    fn define_hidden(
        &self,
        object: &BmuxJsValue,
        key: &BmuxJsValue,
        value: BmuxJsValue,
    ) -> JsResult<()> {
        let o = self.object(object)?;
        let key = key.value();
        let r = self.with(|rt| rt.define_hidden(&o, &key, value.value()));
        self.lift(r)
    }

    fn copy(
        &self,
        object: &BmuxJsValue,
        own: &BmuxJsValue,
        refuse: &BmuxJsValue,
    ) -> JsResult<Option<BmuxJsValue>> {
        let args = [object, own, refuse].map(BmuxJsValue::value);
        let copy = self.with(|rt| bmux_js::wire::copy(rt, &args));
        Ok(Some(self.wrap(self.lift(copy)?)))
    }

    fn same_value(&self, a: &BmuxJsValue, b: &BmuxJsValue) -> bool {
        let (a, b) = (a.value(), b.value());
        self.with(|rt| rt.same_value(&a, &b))
    }

    fn new_object_with_proto(&self, proto: &BmuxJsValue) -> JsResult<BmuxJsValue> {
        let proto = proto.value();
        let v = self.with(|rt| rt.new_object_with_proto(Some(&proto)));
        Ok(self.wrap(v))
    }

    fn has_wrapper_table(&self) -> bool {
        true
    }

    fn definitions_done(&self, bindings: &crate::bindings::Bindings, hosts_events: bool) {
        // Diagnostics: what a realm image of the definitions would still decline on (a full
        // collection; benchmarks and tests only).
        static REPORT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *REPORT.get_or_init(|| std::env::var_os("BMUX_JS_IMAGE_DECLINES").is_some()) {
            let declines = self.with(Runtime::realm_image_declines);
            eprintln!("bmux_js image declines: {declines:?}");
        }
        let key = self.shared.key(hosts_events);
        if self.shared.defined.is_some() || !definitions::wanted(&key) {
            return;
        }
        // Only a realm at rest on the base (not a frame's, which has a realm of its own) is
        // worth a capture's collection.
        if self.with(|rt| rt.realm_image_state()).is_err() {
            return;
        }
        let Some(bindings) = bindings.export(|p: &BmuxJsPersistent| p.0.value()) else {
            return;
        };
        match self.with(Runtime::capture_realm_image) {
            Ok(realm) => definitions::keep(definitions::Definitions {
                key,
                realm,
                bindings,
            }),
            // Bodies compiled from source (the bytes lacked them) or anything else: a later
            // document tries again, a few times.
            Err(_) => definitions::attempted(),
        }
    }

    fn adopt_definitions(
        &self,
        state: &BoundState,
        bindings: &crate::bindings::Bindings,
    ) -> JsResult<()> {
        let Some(defined) = &self.shared.defined else {
            return Err(JsError::Message(
                "the engine has no definitions to adopt".into(),
            ));
        };
        // The natives read this document's state from the realm's host data (as
        // `bound_id` sets it when the natives are made).
        let realm = Rc::new(BoundRealm {
            shared: Rc::clone(&self.shared),
            state: Rc::clone(state),
        });
        self.with(|rt| rt.set_realm_host_data(realm));
        let roots = &self.shared.roots;
        bindings.import(&defined.bindings, |v: &Value| {
            BmuxJsPersistent(roots.root(v.clone()))
        });
        Ok(())
    }

    fn new_host_object(&self, proto: &BmuxJsValue, data: u64) -> Option<BmuxJsValue> {
        let proto = proto.value();
        let v = self.with(|rt| rt.new_host_object(Some(&proto), HOST_NODE, data));
        Some(self.wrap(v))
    }

    fn new_list(
        &self,
        proto: &BmuxJsValue,
        list: ListSpec<'_, BmuxJsValue>,
    ) -> Option<BmuxJsValue> {
        let items = list.items.and_then(|items| self.array_items(items).ok());
        let list = bmux_js::NewList {
            proto: Some(proto.value()),
            items: (items.iter().flatten()).map(BmuxJsValue::value).collect(),
            source: list.source.map(BmuxJsValue::value),
            names: list.names.map(BmuxJsValue::value),
            clock: list.clock,
        };
        let v = self.with(|rt| rt.new_list(list));
        Some(self.wrap(v))
    }

    fn is_list(&self, value: &BmuxJsValue) -> bool {
        self.with(|rt| rt.is_list(&value.value()))
    }

    fn host_data(&self, value: &BmuxJsValue) -> Option<u64> {
        match self.with(|rt| rt.host_object(&value.value())) {
            Some((HOST_NODE, data)) => Some(data),
            _ => None,
        }
    }

    fn wrapper(&self, key: u64) -> Option<BmuxJsValue> {
        self.with(|rt| rt.host_wrapper(key)).map(|v| self.wrap(v))
    }

    fn set_wrapper(&self, key: u64, value: &BmuxJsValue) {
        let value = value.value();
        self.with(|rt| rt.set_host_wrapper(key, &value));
    }

    fn take_freed_wrappers(&self) -> Vec<u64> {
        self.with(Runtime::take_freed_host_keys)
    }
}

/// The host object class of DOM wrappers.
const HOST_NODE: u32 = 1;

/// The atom table of a platform setup (the process's second), which later engines start from.
static ATOM_BASE: std::sync::OnceLock<std::sync::Arc<bmux_js::atoms::AtomBase>> =
    std::sync::OnceLock::new();

/// The process-wide cache of compiled `bmux_js` scripts.
fn code_cache() -> &'static crate::code_cache::CodeCache {
    static CACHE: std::sync::OnceLock<crate::code_cache::CodeCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(crate::code_cache::CodeCache::default)
}

/// The longest source [`compile_ahead`] compiles: all of its functions are, and most of those of
/// a very large script never run.
const MAX_AHEAD_SOURCE: usize = 8 * 1024 * 1024;

/// Compiles a script that a page will run, on the calling thread, into the process's code cache.
///
/// The page's own thread then only loads the code. Nothing of the script runs, and one that does
/// not compile is left to the page, which reports it. The thread must have told the engine how
/// much stack it has ([`set_thread_stack`]).
pub fn compile_ahead(source: &str, name: &str, is_module: bool) {
    let cache = code_cache();
    if !bmux_js::ModuleCodeCache::accepts(&ModuleCache, source)
        || source.len() > MAX_AHEAD_SOURCE
        || cache.limit() == 0
        || cache.lookup(source).is_some()
    {
        return;
    }
    let source = std::sync::Arc::from(source);
    if let Some(bytes) = bmux_js::code_cache::compile_shared(&source, name, is_module) {
        bmux_js::ModuleCodeCache::store_blob(&ModuleCache, &source, bytes);
    }
}

/// The bytes the process's `bmux_js` code cache holds, as its bound ([`code_cache_limit`])
/// counts them (diagnostics and benchmarks).
///
/// That is code, the decoded code kept with it, sources and bookkeeping; the least recently
/// used entries over the bound are evicted.
#[must_use]
pub fn code_cache_bytes() -> usize {
    code_cache().bytes()
}

/// The most bytes the process's `bmux_js` code cache keeps
/// (192 MiB unless a host set another with [`set_code_cache_limit`]).
#[must_use]
pub fn code_cache_limit() -> usize {
    code_cache().limit()
}

/// Bounds the process's `bmux_js` code cache to `bytes` (code, the decoded code kept with it,
/// sources and bookkeeping).
///
/// The least recently used entries over it are evicted now. A long-lived host with many
/// documents sets it from its memory policy; `0` turns caching off (every document compiles
/// its scripts).
pub fn set_code_cache_limit(bytes: usize) {
    code_cache().set_limit(bytes);
}

/// `BMUX_JS_GC_STRESS=<bytes>`, read once: a test knob that collects after every that many
/// allocated bytes in every document's runtime and protects the heap's uncommitted regions,
/// so a value held across an allocation without a root faults at once. It makes pages many
/// times slower; never set it outside tests.
fn gc_stress() -> Option<usize> {
    static STRESS: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *STRESS.get_or_init(|| {
        std::env::var("BMUX_JS_GC_STRESS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&bytes| bytes > 0)
    })
}

/// Evaluates a classic script. The runtime reuses (or fills) the code cache for large sources
/// so a page that loads the same bundle again skips parsing and compiling it.
fn eval_cached(rt: &mut Runtime, source: &str, name: &str) -> Result<Value, bmux_js::JsError> {
    rt.eval_script(source, name)
}

/// The code cache as `bmux_js`'s module and script code cache.
struct ModuleCache;

impl bmux_js::ModuleCodeCache for ModuleCache {
    fn accepts(&self, source: &str) -> bool {
        source.len() >= crate::code_cache::MIN_CACHED_BMUX_JS_SOURCE
    }

    fn lookup(&self, source: &str) -> Option<std::sync::Arc<[u8]>> {
        code_cache().lookup(source)
    }

    fn store(&self, source: &str, bytes: Vec<u8>) {
        code_cache().store(source, bytes);
    }

    fn lookup_shared(&self, source: &str) -> Option<(std::sync::Arc<[u8]>, std::sync::Arc<str>)> {
        code_cache().lookup_shared(source)
    }

    fn store_shared(&self, source: &std::sync::Arc<str>, bytes: Vec<u8>) {
        code_cache().store_shared(source, bytes);
    }

    fn store_blob(&self, source: &std::sync::Arc<str>, bytes: std::sync::Arc<[u8]>) {
        let kept = bmux_js::code_cache::KeptCode::of_bytes(&bytes);
        code_cache().store_keeping(source, bytes, Some(Box::new(kept)));
    }

    fn latest(&self, source: &std::sync::Arc<str>) -> Option<std::sync::Arc<[u8]>> {
        code_cache().latest_shared(source)
    }

    fn keep_code(
        &self,
        source: &std::sync::Arc<str>,
        bytes: &std::sync::Arc<[u8]>,
        code: bmux_js::code_cache::KeptCode,
    ) {
        code_cache().keep(source, bytes, Box::new(code));
    }

    fn code_grew(&self, source: &std::sync::Arc<str>) {
        code_cache().recount(source);
    }
}

impl crate::code_cache::Kept for bmux_js::code_cache::KeptCode {
    fn bytes(&self) -> usize {
        Self::bytes(self)
    }

    fn trimmed(&self) -> Box<dyn crate::code_cache::Kept> {
        Box::new(self.without_code())
    }
}
