//! The engine-neutral JavaScript interface the web platform bindings are
//! written against.
//!
//! [`JsEngine`] is one isolated heap with its resource bounds; entering it
//! gives a [`JsRuntime`], the scope every value operation goes through. The
//! bindings in this crate name only these traits, so any engine that
//! implements them (`QuickJS` today, an owned engine later) runs the same web
//! platform unchanged.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

/// What kind of value a handle holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ValueKind {
    /// `undefined`.
    Undefined,
    /// `null`.
    Null,
    /// A boolean.
    Boolean,
    /// A number.
    Number,
    /// A string.
    String,
    /// A symbol.
    Symbol,
    /// A `BigInt`.
    BigInt,
    /// An array.
    Array,
    /// A callable object.
    Function,
    /// Any other object.
    Object,
}

/// A failed engine operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsError {
    /// A JavaScript exception is pending in the runtime; [`JsRuntime::catch`]
    /// takes it out. Returning this from a native callback rethrows it.
    Exception,
    /// The engine failed without a JavaScript exception. Returned from a
    /// native callback, it is thrown as an `Error` with this message.
    Message(String),
}

impl std::fmt::Display for JsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exception => f.write_str("a JavaScript exception is pending"),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for JsError {}

/// The result of an engine operation.
pub type JsResult<T> = Result<T, JsError>;

/// The receiver and arguments of a native call.
#[derive(Debug, Clone)]
pub struct Call<V> {
    /// The `this` value.
    pub this: V,
    /// The arguments, in order.
    pub args: Vec<V>,
}

impl<V: Clone> Call<V> {
    /// The argument at `index`, if it was passed.
    #[must_use]
    pub fn arg(&self, index: usize) -> Option<&V> {
        self.args.get(index)
    }
}

/// A native function: called with the runtime it runs in and its receiver
/// and arguments.
pub type NativeFn<'js, R> = Box<
    dyn Fn(&R, Call<<R as JsRuntime<'js>>::Value>) -> JsResult<<R as JsRuntime<'js>>::Value> + 'js,
>;

/// A native function without a closure ([`JsRuntime::new_bound_function`]): it gets the
/// state it was created with ([`BoundState`]) and a small datum instead of captures. The
/// call is lent, so an engine can reuse its argument storage from call to call.
pub type BoundFn<'js, R> = fn(
    &R,
    &BoundState,
    &Call<<R as JsRuntime<'js>>::Value>,
    u32,
) -> JsResult<<R as JsRuntime<'js>>::Value>;

/// The state a [`BoundFn`] reads: one per realm (the bindings' document state).
pub type BoundState = std::rc::Rc<dyn std::any::Any>;

/// A property to define with [`JsRuntime::define`]: a data property when
/// `value` is set, an accessor when `get` or `set` is.
#[derive(Debug, Clone)]
pub struct Property<V> {
    /// The value of a data property.
    pub value: Option<V>,
    /// The getter of an accessor property (a function).
    pub get: Option<V>,
    /// The setter of an accessor property (a function).
    pub set: Option<V>,
    /// Whether a data property can be assigned.
    pub writable: bool,
    /// Whether the property shows in enumerations.
    pub enumerable: bool,
    /// Whether the property can be redefined or deleted.
    pub configurable: bool,
}

impl<V> Property<V> {
    /// A writable, enumerable, configurable data property.
    #[must_use]
    pub const fn value(value: V) -> Self {
        Self {
            value: Some(value),
            get: None,
            set: None,
            writable: true,
            enumerable: true,
            configurable: true,
        }
    }

    /// A configurable accessor property (not enumerable, as on prototypes).
    #[must_use]
    pub const fn accessor(get: Option<V>, set: Option<V>) -> Self {
        Self {
            value: None,
            get,
            set,
            writable: false,
            enumerable: false,
            configurable: true,
        }
    }

    /// The same property, hidden from enumerations.
    #[must_use]
    pub const fn hidden(mut self) -> Self {
        self.enumerable = false;
        self
    }

    /// The same property, fixed (neither writable nor configurable).
    #[must_use]
    pub const fn frozen(mut self) -> Self {
        self.writable = false;
        self.configurable = false;
        self
    }
}

/// An accessor of a [`ClassSpec`]: its name, getter and setter.
pub type AccessorSpec<'js, R> = (String, Option<NativeFn<'js, R>>, Option<NativeFn<'js, R>>);

/// A class-like interface: a constructor with a prototype, as Web IDL
/// interfaces are exposed.
pub struct ClassSpec<'js, R: JsRuntime<'js>> {
    /// The interface name (the constructor's `name`).
    pub name: String,
    /// Runs for `new Name(...)` with the new instance as `this`; `None` makes
    /// the constructor throw (an interface objects cannot be created from).
    pub constructor: Option<NativeFn<'js, R>>,
    /// The parent interface's constructor (`class Name extends Parent`).
    pub parent: Option<R::Value>,
    /// Methods on the prototype.
    pub methods: Vec<(String, NativeFn<'js, R>)>,
    /// Accessors on the prototype: name, getter, setter.
    pub accessors: Vec<AccessorSpec<'js, R>>,
    /// Static members of the constructor.
    pub statics: Vec<(String, R::Value)>,
}

impl<'js, R: JsRuntime<'js>> ClassSpec<'js, R> {
    /// An interface with no members yet.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            constructor: None,
            parent: None,
            methods: Vec::new(),
            accessors: Vec::new(),
            statics: Vec::new(),
        }
    }
}

/// The settled state of a promise.
#[derive(Debug, Clone)]
pub enum PromiseState<V> {
    /// Not settled yet.
    Pending,
    /// Fulfilled with a value.
    Fulfilled(V),
    /// Rejected with a reason.
    Rejected(V),
}

/// A new promise and the functions that settle it.
#[derive(Debug, Clone)]
pub struct PromiseCapability<V> {
    /// The promise.
    pub promise: V,
    /// Fulfils it (a function of one argument).
    pub resolve: V,
    /// Rejects it (a function of one argument).
    pub reject: V,
}

/// A promise rejection the engine tracked (HTML's `HostPromiseRejectionTracker`).
#[derive(Debug, Clone)]
pub struct Rejection<V> {
    /// The promise.
    pub promise: V,
    /// Its rejection reason.
    pub reason: V,
    /// `false` for a rejection without a handler ("reject"), `true` for a handler added to
    /// a promise that was rejected without one ("handle").
    pub handled: bool,
}

/// What a list of host objects has, which scripts read as they do an array.
pub struct ListSpec<'a, V> {
    /// An array of its items, if they stay.
    pub items: Option<&'a V>,
    /// A function that returns an array of the items there are now.
    pub source: Option<&'a V>,
    /// A function that gives what the list has for a name that nothing else of it has, or
    /// `undefined`.
    pub names: Option<&'a V>,
    /// The source is asked again when this gives another number; without it, each time.
    pub clock: Option<std::rc::Rc<dyn Fn() -> u64>>,
}

/// One entered scope of a JavaScript engine. Values live as long as the
/// scope (`'js`); [`JsRuntime::persist`] keeps one beyond it.
pub trait JsRuntime<'js>: Sized + 'js {
    /// A value handle valid within the scope.
    type Value: Clone + 'js;
    /// A handle that keeps a value alive across scopes (a GC root).
    type Persistent: Clone + 'static;

    /// `undefined`.
    fn undefined(&self) -> Self::Value;
    /// `null`.
    fn null(&self) -> Self::Value;
    /// A boolean.
    fn boolean(&self, value: bool) -> Self::Value;
    /// A number.
    fn number(&self, value: f64) -> Self::Value;
    /// A string.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it.
    fn string(&self, value: &str) -> JsResult<Self::Value>;

    /// The kind of `value`.
    fn kind(&self, value: &Self::Value) -> ValueKind;
    /// `ToBoolean(value)`.
    fn to_bool(&self, value: &Self::Value) -> bool;
    /// `ToNumber(value)`.
    ///
    /// # Errors
    ///
    /// * The conversion throws (a symbol, or a throwing `valueOf`).
    fn to_number(&self, value: &Self::Value) -> JsResult<f64>;
    /// `ToString(value)`.
    ///
    /// # Errors
    ///
    /// * The conversion throws (a symbol, or a throwing `toString`).
    fn to_string(&self, value: &Self::Value) -> JsResult<String>;
    /// Calls `f` with `ToString(value)`, without allocating a Rust string where the engine
    /// can lend the text (short ASCII strings on `bmux_js`).
    ///
    /// # Errors
    ///
    /// * The conversion throws (a symbol, or a throwing `toString`).
    fn with_str<T>(&self, value: &Self::Value, f: impl FnOnce(&str) -> T) -> JsResult<T> {
        self.to_string(value).map(|text| f(&text))
    }

    /// The global object.
    fn global(&self) -> Self::Value;
    /// A new plain object.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it.
    fn new_object(&self) -> JsResult<Self::Value>;
    /// A new array of `items`.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it.
    fn new_array(&self, items: Vec<Self::Value>) -> JsResult<Self::Value>;
    /// The elements of an array (or array-like object), in order.
    ///
    /// # Errors
    ///
    /// * `value` is not an object, or reading it throws.
    fn array_items(&self, value: &Self::Value) -> JsResult<Vec<Self::Value>>;
    /// The elements of an array (or array-like object), in order, each converted with
    /// `ToNumber`.
    ///
    /// # Errors
    ///
    /// * `value` is not an object, or reading it or a conversion throws.
    fn array_numbers(&self, value: &Self::Value) -> JsResult<Vec<f64>> {
        self.array_items(value)?
            .iter()
            .map(|item| self.to_number(item))
            .collect()
    }
    /// A new `Uint8Array` holding a copy of `bytes`.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it.
    fn new_bytes(&self, bytes: &[u8]) -> JsResult<Self::Value>;
    /// The bytes of a typed array, `DataView` or `ArrayBuffer`; `None` for
    /// anything else.
    fn bytes(&self, value: &Self::Value) -> Option<Vec<u8>>;

    /// `object[key]`.
    ///
    /// # Errors
    ///
    /// * `object` is not an object, or a getter throws.
    fn get(&self, object: &Self::Value, key: &str) -> JsResult<Self::Value>;
    /// The value of `object`'s own data property `key`, else `undefined`. An engine that cannot
    /// tell gives `object[key]`.
    ///
    /// # Errors
    ///
    /// * `object` is not an object, or a getter throws.
    fn own_value(&self, object: &Self::Value, key: &str) -> JsResult<Self::Value> {
        self.get(object, key)
    }
    /// `object[key] = value`.
    ///
    /// # Errors
    ///
    /// * `object` is not an object, or a setter throws.
    fn set(&self, object: &Self::Value, key: &str, value: Self::Value) -> JsResult<()>;
    /// `Object.defineProperty(object, key, property)`.
    ///
    /// # Errors
    ///
    /// * `object` is not an object, or the definition is rejected.
    fn define(
        &self,
        object: &Self::Value,
        key: &str,
        property: Property<Self::Value>,
    ) -> JsResult<()>;
    /// The object's own enumerable string keys.
    ///
    /// # Errors
    ///
    /// * `object` is not an object, or a proxy trap throws.
    fn keys(&self, object: &Self::Value) -> JsResult<Vec<String>>;
    /// `value instanceof constructor`.
    ///
    /// # Errors
    ///
    /// * `constructor` is not callable, or `Symbol.hasInstance` throws.
    fn instance_of(&self, value: &Self::Value, constructor: &Self::Value) -> JsResult<bool>;

    /// A function that runs `native` when called.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it.
    fn new_function(
        &self,
        name: &str,
        length: u32,
        native: NativeFn<'js, Self>,
    ) -> JsResult<Self::Value>;
    /// A native function calling `f` with `state` and `datum`. Engines that can identify a
    /// native by a function pointer make it without a closure; `state` must be the same for
    /// every bound function of the realm. The default wraps it in a closure.
    ///
    /// # Errors
    ///
    /// * The function cannot be created.
    fn new_bound_function(
        &self,
        name: &str,
        length: u32,
        f: BoundFn<'js, Self>,
        state: &BoundState,
        datum: u32,
    ) -> JsResult<Self::Value> {
        let state = std::rc::Rc::clone(state);
        self.new_function(
            name,
            length,
            Box::new(move |rt: &Self, call| f(rt, &state, &call, datum)),
        )
    }
    /// Defines accessor `key` of `target` (configurable, not enumerable) whose getter and
    /// setter are bound functions ([`JsRuntime::new_bound_function`]) of `datum`, named `key`
    /// (lengths 0 and 1). Engines may create the functions on first access; the property is
    /// an accessor either way.
    ///
    /// # Errors
    ///
    /// * The functions cannot be created or defined.
    fn define_bound_accessor(
        &self,
        target: &Self::Value,
        key: &str,
        (get, set): (BoundFn<'js, Self>, BoundFn<'js, Self>),
        state: &BoundState,
        datum: u32,
    ) -> JsResult<()> {
        let get = self.new_bound_function(key, 0, get, state, datum)?;
        let set = self.new_bound_function(key, 1, set, state, datum)?;
        self.define(target, key, Property::accessor(Some(get), Some(set)))
    }
    /// Defines method `key` of `target` (writable, configurable, non-enumerable) as a bound
    /// function ([`JsRuntime::new_bound_function`]). Engines may create its function object on
    /// first access; the property is a data property either way.
    ///
    /// # Errors
    ///
    /// * The function cannot be created or defined.
    fn define_bound_method(
        &self,
        target: &Self::Value,
        key: &str,
        length: u32,
        f: BoundFn<'js, Self>,
        state: &BoundState,
        datum: u32,
    ) -> JsResult<()> {
        let function = self.new_bound_function(key, length, f, state, datum)?;
        self.define(
            target,
            key,
            Property {
                value: Some(function),
                get: None,
                set: None,
                writable: true,
                enumerable: false,
                configurable: true,
            },
        )
    }
    /// Call `function` with `this` and `args`.
    ///
    /// # Errors
    ///
    /// * `function` is not callable, or it throws ([`JsError::Exception`]).
    fn call(
        &self,
        function: &Self::Value,
        this: Self::Value,
        args: Vec<Self::Value>,
    ) -> JsResult<Self::Value>;
    /// `new constructor(...args)`.
    ///
    /// # Errors
    ///
    /// * `constructor` is not a constructor, or it throws.
    fn construct(&self, constructor: &Self::Value, args: Vec<Self::Value>)
    -> JsResult<Self::Value>;
    /// Define a class-like interface; returns its constructor.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it, or `parent` is not a constructor.
    fn define_class(&self, spec: ClassSpec<'js, Self>) -> JsResult<Self::Value>;

    /// Throw `value`; return the error from the native callback.
    fn throw(&self, value: Self::Value) -> JsError;
    /// Throw a `TypeError`.
    fn throw_type_error(&self, message: &str) -> JsError;
    /// Throw a `DOMException` named `name` (falls back to an `Error` with
    /// that name when the page has no `DOMException`).
    fn throw_dom_exception(&self, name: &str, message: &str) -> JsError;
    /// Take the pending exception of `error` out of the runtime (an `Error`
    /// object for [`JsError::Message`]).
    fn catch(&self, error: JsError) -> Self::Value;

    /// A new pending promise with its resolving functions.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it.
    fn new_promise(&self) -> JsResult<PromiseCapability<Self::Value>>;
    /// The state of a promise; `None` when `value` is not a promise.
    fn promise_state(&self, value: &Self::Value) -> Option<PromiseState<Self::Value>>;
    /// Queue `function` as a microtask (`queueMicrotask`).
    ///
    /// # Errors
    ///
    /// * `function` is not callable.
    fn enqueue_microtask(&self, function: &Self::Value) -> JsResult<()>;
    /// Run queued microtasks until the queue is empty (or the turn's CPU
    /// budget interrupts them). Returns what failing jobs threw.
    fn perform_microtask_checkpoint(&self) -> Vec<Self::Value>;
    /// The promise rejections tracked since the last call, in order. Engines without a
    /// rejection tracker return none (the default), so unhandled rejections go unreported.
    fn take_rejections(&self) -> Vec<Rejection<Self::Value>> {
        Vec::new()
    }

    /// Keep `value` alive beyond this scope.
    fn persist(&self, value: Self::Value) -> Self::Persistent;
    /// The value a persistent handle holds.
    ///
    /// # Errors
    ///
    /// * The handle belongs to another engine.
    fn restore(&self, handle: &Self::Persistent) -> JsResult<Self::Value>;

    /// Evaluate a classic script in the global scope; `name` is its URL.
    ///
    /// # Errors
    ///
    /// * It fails to compile or throws ([`JsError::Exception`]).
    fn eval_script(&self, source: &str, name: &str) -> JsResult<Self::Value>;
    /// Evaluate a module script whose URL is `name`, loading its imports
    /// through the engine's [`ModuleLoader`]. Returns the evaluation promise.
    ///
    /// # Errors
    ///
    /// * It or an import fails to load or compile.
    fn eval_module(&self, source: &str, name: &str) -> JsResult<Self::Value>;
    /// `JSON.stringify(value)`; `None` for `undefined` and functions.
    ///
    /// # Errors
    ///
    /// * The value is cyclic, or a `toJSON` throws.
    fn json_stringify(&self, value: &Self::Value) -> JsResult<Option<String>>;
    /// `JSON.parse(text)`.
    ///
    /// # Errors
    ///
    /// * `text` is not JSON.
    fn json_parse(&self, text: &str) -> JsResult<Self::Value>;

    /// Create a realm (a new global object and builtins in this heap; see [`RealmId`]), or
    /// `None` when the engine has a single realm.
    fn create_realm(&self) -> Option<RealmId> {
        None
    }

    /// Make `realm` current (what [`JsRuntime::global`], scripts and new objects use) and
    /// return the realm that was. Functions keep their realm: calling another realm's
    /// function runs it there. See [`in_realm`].
    fn enter_realm(&self, realm: RealmId) -> RealmId {
        let _ = realm;
        RealmId::MAIN
    }

    /// The current realm.
    fn current_realm(&self) -> RealmId {
        RealmId::MAIN
    }

    /// The realm whose code called the running native (HTML's incumbent realm): another
    /// realm when the call crossed realms, else the current one.
    fn caller_realm(&self) -> RealmId {
        self.current_realm()
    }

    /// The name and line of the page's script that called the running native, at whatever depth:
    /// scripts named `bmux:` are not the page's. `None` if there is none, or the engine does not
    /// tell.
    fn caller_place(&self) -> Option<(String, u32)> {
        None
    }

    /// `object[key]` for a key that is a script value (a symbol).
    ///
    /// # Errors
    ///
    /// * `object` is not an object, or a getter throws.
    fn get_by(&self, object: &Self::Value, key: &Self::Value) -> JsResult<Self::Value> {
        let reflect = self.get(&self.global(), "Reflect")?;
        let get = self.get(&reflect, "get")?;
        self.call(&get, reflect, vec![object.clone(), key.clone()])
    }

    /// A copy of an object as `structuredClone` makes it, for a native function. Of an object of a
    /// class that is not the engine's, `own(object)` gives a copy or nothing, and `refuse()` makes
    /// the error for what cannot be copied. `None` if the engine does not copy.
    ///
    /// # Errors
    ///
    /// * Something in it cannot be copied, or a getter throws.
    fn copy(
        &self,
        _object: &Self::Value,
        _own: &Self::Value,
        _refuse: &Self::Value,
    ) -> JsResult<Option<Self::Value>> {
        Ok(None)
    }

    /// Defines `object[key]` (a script value key) as a hidden data property: writable and
    /// configurable, not enumerable.
    ///
    /// # Errors
    ///
    /// * `object` is not an object, or the definition is rejected.
    fn define_hidden(
        &self,
        object: &Self::Value,
        key: &Self::Value,
        value: Self::Value,
    ) -> JsResult<()> {
        let descriptor = self.new_object()?;
        self.set(&descriptor, "value", value)?;
        self.set(&descriptor, "writable", self.boolean(true))?;
        self.set(&descriptor, "configurable", self.boolean(true))?;
        let object_ctor = self.get(&self.global(), "Object")?;
        let define = self.get(&object_ctor, "defineProperty")?;
        self.call(
            &define,
            object_ctor,
            vec![object.clone(), key.clone(), descriptor],
        )
        .map(|_| ())
    }

    /// `Object.is(a, b)`.
    fn same_value(&self, a: &Self::Value, b: &Self::Value) -> bool {
        let is = self
            .get(&self.global(), "Object")
            .and_then(|object| Ok((self.get(&object, "is")?, object)))
            .and_then(|(is, object)| self.call(&is, object, vec![a.clone(), b.clone()]));
        is.is_ok_and(|v| self.to_bool(&v))
    }

    /// `Object.create(proto)`.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it.
    fn new_object_with_proto(&self, proto: &Self::Value) -> JsResult<Self::Value> {
        let object = self.get(&self.global(), "Object")?;
        let create = self.get(&object, "create")?;
        self.call(&create, object, vec![proto.clone()])
    }

    /// Whether the engine has host objects ([`JsRuntime::new_host_object`]) and a weak
    /// wrapper table ([`JsRuntime::wrapper`]); without them the platform keeps its wrappers
    /// in script (`WeakRef`s and a `FinalizationRegistry`).
    fn has_wrapper_table(&self) -> bool {
        false
    }

    /// The prelude's definitions stage finished (its attach stage comes next): what every
    /// document of the process sets up alike is in the realm now, with what the native
    /// bindings recorded of it. An engine may keep it for later documents of the process
    /// ([`JsEngine::new_document`]); `hosts_events` is the document's
    /// [`crate::WebHost::hosts_events`], which the definitions read.
    fn definitions_done(&self, bindings: &crate::bindings::Bindings, hosts_events: bool) {
        let _ = (bindings, hosts_events);
    }

    /// In an engine made with the prelude's definitions already in its realm
    /// ([`JsEngine::new_document`]), gives them this document: its state behind the native
    /// bindings (`state`) and the bindings' record of the definitions.
    ///
    /// # Errors
    ///
    /// * The engine was not made with the definitions.
    fn adopt_definitions(
        &self,
        state: &BoundState,
        bindings: &crate::bindings::Bindings,
    ) -> JsResult<()> {
        let _ = (state, bindings);
        Err(JsError::Message(
            "the engine has no definitions to adopt".into(),
        ))
    }

    /// A host object with prototype `proto` whose internal slot holds `data` (a DOM
    /// wrapper's node), or `None` when the engine has none.
    fn new_host_object(&self, proto: &Self::Value, data: u64) -> Option<Self::Value> {
        let _ = (proto, data);
        None
    }

    /// A list with prototype `proto`, or `None` when the engine has none (see [`ListSpec`]).
    fn new_list(
        &self,
        proto: &Self::Value,
        list: ListSpec<'_, Self::Value>,
    ) -> Option<Self::Value> {
        let _ = (proto, list);
        None
    }

    /// Whether [`JsRuntime::new_list`] made `value`.
    fn is_list(&self, value: &Self::Value) -> bool {
        let _ = value;
        false
    }

    /// The internal slot of a host object made by [`JsRuntime::new_host_object`].
    fn host_data(&self, value: &Self::Value) -> Option<u64> {
        let _ = value;
        None
    }

    /// The object the weak wrapper table holds under `key`, unless a collection freed it.
    fn wrapper(&self, key: u64) -> Option<Self::Value> {
        let _ = key;
        None
    }

    /// Holds `value` weakly under `key` in the wrapper table (a non-object removes it).
    fn set_wrapper(&self, key: u64, value: &Self::Value) {
        let _ = (key, value);
    }

    /// The keys whose objects collections freed from the wrapper table since the last call.
    fn take_freed_wrappers(&self) -> Vec<u64> {
        Vec::new()
    }
}

/// Resolves and loads module scripts for an engine.
pub trait ModuleLoader {
    /// The URL `specifier` refers to when imported from the module or script
    /// at `base`.
    ///
    /// # Errors
    ///
    /// * The specifier cannot be resolved (a bare name without an import map
    ///   entry, or an invalid URL).
    fn resolve(&self, base: &str, specifier: &str) -> Result<String, String>;
    /// The source text of the module at `url`.
    ///
    /// # Errors
    ///
    /// * The module cannot be fetched (for example, the page policy denies
    ///   it).
    fn load(&self, url: &str) -> Result<String, String>;
    /// [`ModuleLoader::resolve`] for code of `realm` (a frame resolves through its own
    /// document's import maps). Engines with realms call this one.
    ///
    /// # Errors
    ///
    /// * As [`ModuleLoader::resolve`].
    fn resolve_in(&self, realm: RealmId, base: &str, specifier: &str) -> Result<String, String> {
        let _ = realm;
        self.resolve(base, specifier)
    }
    /// [`ModuleLoader::load`] for `realm` (under its document's policy).
    ///
    /// # Errors
    ///
    /// * As [`ModuleLoader::load`].
    fn load_in(&self, realm: RealmId, url: &str) -> Result<String, String> {
        let _ = realm;
        self.load(url)
    }
    /// Whether the module at `url` and what it imports can be had without waiting for the
    /// network (asking starts to load them beside the page). An `import()` of one that cannot
    /// waits until [`JsEngine::retry_imports`]. The default never waits. Only `bmux_js` asks:
    /// `QuickJS` needs the source at once, so there an `import()` holds the page until it is loaded.
    fn is_ready_in(&self, realm: RealmId, url: &str) -> bool {
        let _ = (realm, url);
        true
    }
}

/// A realm of an engine heap: its own global object and builtins (an iframe's window), sharing
/// the heap and job queue with the others. [`RealmId::MAIN`] is the one the engine starts
/// with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RealmId(pub u32);

impl RealmId {
    /// The realm an engine starts with.
    pub const MAIN: Self = Self(0);
}

/// Runs `body` with `realm` current, then makes the previous realm current again.
pub fn in_realm<'js, R: JsRuntime<'js>, T>(rt: &R, realm: RealmId, body: impl FnOnce() -> T) -> T {
    let previous = rt.enter_realm(realm);
    let result = body();
    rt.enter_realm(previous);
    result
}

/// Resource bounds of one engine heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineLimits {
    /// The most heap memory, in bytes.
    pub memory_bytes: u64,
    /// The most native stack the engine may use, in bytes.
    pub stack_bytes: usize,
}

/// One isolated JavaScript heap.
pub trait JsEngine: Sized {
    /// The scope entered with [`JsEngine::enter`].
    type Runtime<'js>: JsRuntime<'js>;

    /// A new engine with `limits`.
    ///
    /// # Errors
    ///
    /// * The engine cannot be created.
    fn new(limits: EngineLimits) -> Result<Self, String>;
    /// A new engine for a document's platform, and whether its realm already holds the
    /// prelude's definitions (kept by [`JsRuntime::definitions_done`] of an earlier document
    /// of the process whose definitions read what this one's would: `hosts_events` is the
    /// document's [`crate::WebHost::hosts_events`]). The platform then gives them the document
    /// ([`JsRuntime::adopt_definitions`]) instead of installing its natives and running the
    /// definitions. The default always installs.
    ///
    /// # Errors
    ///
    /// * The engine cannot be created.
    fn new_document(limits: EngineLimits, hosts_events: bool) -> Result<(Self, bool), String> {
        let _ = hosts_events;
        Ok((Self::new(limits)?, false))
    }
    /// Interrupt running scripts once `deadline` passes (`None`: never).
    fn set_deadline(&self, deadline: Option<Instant>);
    /// The deadline, to interrupt scripts from within a call they make.
    fn deadline(&self) -> Rc<Cell<Option<Instant>>>;
    /// Resolve and load module scripts through `loader`.
    fn set_module_loader(&self, loader: Rc<dyn ModuleLoader>);
    /// Run `body` in the engine.
    fn enter<T>(&self, body: impl for<'js> FnOnce(&Self::Runtime<'js>) -> T) -> T;
    /// Collect garbage.
    fn collect_garbage(&self);
    /// Ask the page before compiling strings (`HostEnsureCanCompileStrings` and
    /// `HostGetCodeForEval`): every `eval` and function constructor calls the global
    /// `__bmux.compileStrings(code, kind, args)` (`kind`: `direct`, `indirect` or
    /// `function`; `args`: a function constructor's arguments), which returns the code to
    /// evaluate (`undefined`: `eval` returns its argument as it is) or throws to refuse.
    /// Only while `active` is set: otherwise strings compile as the language has them, with
    /// no call into the page. Returns whether the engine supports it; the default does not
    /// (the page then guards `eval` and the function constructors by wrapping them).
    fn hook_compile_strings(&self, active: Rc<std::cell::Cell<bool>>) -> bool {
        let _ = active;
        false
    }
    /// Has the `import()`s that wait for their modules ([`ModuleLoader::is_ready_in`]) look
    /// again, as jobs. Engines whose imports never wait have nothing to do (the default).
    fn retry_imports(&self) {}
    /// Whether `import()`s wait for modules.
    fn has_waiting_imports(&self) -> bool {
        false
    }
    /// The platform finished what every document sets up (its natives and prelude): the
    /// engine may keep what later engines of the process can start from (`bmux_js`: its atom
    /// table, see `bmux_js::atoms::AtomBase`).
    fn setup_done(&self) {}

    /// Count instruction samples by script name (for profiles); engines that cannot ignore
    /// it.
    fn set_script_profile(&self, on: bool) {
        let _ = on;
    }
    /// The instruction samples counted since profiling started, by script name.
    fn take_script_profile(&self) -> Vec<(String, u64)> {
        Vec::new()
    }
    /// Offers the code compiled since the engine's scripts were loaded or last offered to the
    /// process's code cache now, instead of when the engine drops (which a long-lived document
    /// may not do for long), when at least `min_bytes` of source was compiled since. Returns
    /// whether it offered; the default has no such cache.
    fn offer_code(&self, min_bytes: usize) -> bool {
        let _ = min_bytes;
        false
    }
}
