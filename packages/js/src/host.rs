//! Embedding helpers for hosts that hold values outside the engine.
//!
//! A [`RootTable`] keeps values alive while Rust code (closures, handles in host data
//! structures) holds them; [`Rooted`] is a reference-counted slot in it. Its locals are a
//! handle scope stack: a value pushed there (see [`RootTable::local`]) stays alive until the
//! host releases the scope it was made in, and costs one stack slot, no allocation. The other helpers
//! expose the pieces of the object model an embedding layer needs (property definition,
//! promises, byte buffers, constructors that see `new.target`, deadlines).

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use crate::object::{NativeImpl, ObjectKind, PromiseState, TaKind, TypedArrayData};
use crate::runtime::Runtime;
use crate::runtime::ops::PropDesc;
use crate::shared::SharedBytes;
use crate::value::{JsResult, PropertyKey, Value};

/// Values held by the host; the collector marks every occupied slot.
#[derive(Debug, Default)]
pub struct RootTable {
    slots: RefCell<Vec<Option<Value>>>,
    free: RefCell<Vec<usize>>,
    locals: RefCell<Vec<(Value, u32)>>,
    serial: std::cell::Cell<u32>,
    peak: std::cell::Cell<usize>,
}

/// A value on the handle scope stack: its slot and the serial number it was pushed with
/// (which tells a handle from a released scope apart from the value now in its slot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalSlot {
    slot: u32,
    serial: u32,
}

impl RootTable {
    /// Roots `value` until the returned handle (and all its clones) are dropped.
    #[must_use]
    pub fn root(self: &Rc<Self>, value: Value) -> Rooted {
        let index = if let Some(i) = self.free.borrow_mut().pop() {
            self.slots.borrow_mut()[i] = Some(value);
            i
        } else {
            let mut slots = self.slots.borrow_mut();
            slots.push(Some(value));
            slots.len() - 1
        };
        Rooted(Rc::new(Slot {
            table: Rc::clone(self),
            index,
        }))
    }

    /// The number of occupied slots.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.borrow().len() - self.free.borrow().len()
    }

    /// Whether no value is rooted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pushes `value` on the handle scope stack. It stays alive (and the slot holds it,
    /// wherever the collector moves it) until a [`Self::release_locals`] to a mark at or
    /// below the slot.
    ///
    /// # Panics
    ///
    /// * More than `u32::MAX` locals are live.
    #[must_use]
    pub fn local(&self, value: Value) -> LocalSlot {
        let mut locals = self.locals.borrow_mut();
        let slot = u32::try_from(locals.len()).expect("too many local handles");
        let serial = self.serial.get().wrapping_add(1);
        self.serial.set(serial);
        locals.push((value, serial));
        self.peak.set(self.peak.get().max(locals.len()));
        LocalSlot { slot, serial }
    }

    /// The value of a local handle; `None` once the scope it was made in has ended.
    #[must_use]
    pub fn local_value(&self, local: LocalSlot) -> Option<Value> {
        self.locals
            .borrow()
            .get(local.slot as usize)
            .filter(|(_, serial)| *serial == local.serial)
            .map(|(value, _)| value.clone())
    }

    /// The current top of the handle scope stack, for [`Self::release_locals`].
    #[must_use]
    pub fn locals_mark(&self) -> usize {
        self.locals.borrow().len()
    }

    /// Ends the handle scopes above `mark`: their values are no longer rooted by them.
    pub fn release_locals(&self, mark: usize) {
        self.locals.borrow_mut().truncate(mark);
    }

    /// The most locals that were live at once (a measure of handle scope depth).
    #[must_use]
    pub const fn locals_peak(&self) -> usize {
        self.peak.get()
    }

    pub(crate) fn mark(&self, heap: &mut crate::heap::Heap) {
        for v in self.slots.borrow().iter().flatten() {
            heap.mark_value(v);
        }
        for (v, _) in self.locals.borrow().iter() {
            heap.mark_value(v);
        }
    }

    fn get(&self, index: usize) -> Value {
        self.slots.borrow()[index].clone().unwrap_or_default()
    }
}

#[derive(Debug)]
struct Slot {
    table: Rc<RootTable>,
    index: usize,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Ok(mut slots) = self.table.slots.try_borrow_mut() {
            slots[self.index] = None;
            self.table.free.borrow_mut().push(self.index);
        }
    }
}

/// A host-held, collector-visible reference to a value.
#[derive(Debug, Clone)]
pub struct Rooted(Rc<Slot>);

impl Rooted {
    /// The rooted value.
    #[must_use]
    pub fn value(&self) -> Value {
        self.0.table.get(self.0.index)
    }

    /// Whether this handle belongs to `table`.
    #[must_use]
    pub fn belongs_to(&self, table: &Rc<RootTable>) -> bool {
        Rc::ptr_eq(&self.0.table, table)
    }
}

/// A property to define with [`Runtime::define_host_property`].
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // The property attributes are independent flags.
pub struct HostProperty {
    /// The value of a data property.
    pub value: Option<Value>,
    /// The getter of an accessor property.
    pub get: Option<Value>,
    /// The setter of an accessor property.
    pub set: Option<Value>,
    /// `[[Writable]]` (data properties only).
    pub writable: bool,
    /// `[[Enumerable]]`.
    pub enumerable: bool,
    /// `[[Configurable]]`.
    pub configurable: bool,
}

/// The state of a promise, as the host sees it.
#[derive(Debug, Clone)]
pub enum SettledState {
    /// Not settled.
    Pending,
    /// Fulfilled with the value.
    Fulfilled(Value),
    /// Rejected with the reason.
    Rejected(Value),
}

/// A host constructor: receives `this` (undefined), the arguments and `new.target` (`None`
/// for a plain call).
pub type HostConstructor =
    Rc<dyn Fn(&mut Runtime, &Value, &[Value], Option<&Value>) -> JsResult<Value>>;

impl Runtime {
    /// The runtime's atom table frozen as a base for later runtimes of the process
    /// ([`crate::RuntimeOptions::atom_base`]): taken after a runtime set up what every runtime
    /// sets up (its realm, an embedder's prelude), the names they intern keep the same ids.
    #[must_use]
    pub fn freeze_atoms(&self) -> crate::atoms::AtomBase {
        self.atoms.freeze()
    }

    /// The table of host roots marked by every collection.
    #[must_use]
    pub fn root_table(&self) -> Rc<RootTable> {
        Rc::clone(&self.host_roots)
    }

    /// Interrupt scripts once `deadline` passes (checked every few thousand instructions).
    pub fn set_deadline(&self, deadline: Option<Instant>) {
        self.deadline.set(deadline);
    }

    /// The deadline cell, for hosts that set it without access to the runtime.
    #[must_use]
    pub fn deadline_handle(&self) -> Rc<std::cell::Cell<Option<Instant>>> {
        Rc::clone(&self.deadline)
    }

    /// Lets at least `bytes` (256 KiB, the default, to 8 MiB) be allocated between collections,
    /// and four times as many between those of the whole heap: less time for more memory.
    pub fn set_young_bytes(&mut self, bytes: usize) {
        self.heap.set_young_bytes(bytes);
    }

    /// Collects after every `bytes` allocated (a GC stress mode for finding rooting bugs);
    /// `None` restores the adaptive schedule.
    pub const fn set_gc_interval(&mut self, bytes: Option<usize>) {
        self.heap.gc_interval = bytes;
        if let Some(b) = bytes {
            self.heap.gc_threshold = b;
        }
    }

    /// Marks the start of a host operation: with no script running, the temporary roots of
    /// earlier operations are released (values the host keeps must be in a [`RootTable`]).
    pub fn host_safe_point(&mut self) {
        self.enter_host_call();
    }

    /// The property key for `name` (array indices become index keys).
    pub fn key(&mut self, name: &str) -> PropertyKey {
        self.atoms.key_str(name)
    }

    /// The string form of a property key.
    #[must_use]
    pub fn key_string(&self, key: PropertyKey) -> Option<String> {
        if self.key_is_symbol(key) {
            return None;
        }
        Some(self.key_name(key))
    }

    /// Whether `v` is an `Array` exotic object (`Array.isArray` without proxies).
    #[must_use]
    pub fn is_array_object(&self, v: &Value) -> bool {
        matches!(v, Value::Object(g) if matches!(self.heap.obj(*g).kind, ObjectKind::Array { .. }))
    }

    /// `Object.defineProperty(obj, key, desc)`.
    ///
    /// # Errors
    ///
    /// * The definition is rejected, or a proxy trap throws.
    pub fn define_host_property(
        &mut self,
        obj: &Value,
        key: &str,
        property: HostProperty,
    ) -> JsResult<()> {
        let Value::Object(g) = obj else {
            return self.type_error("Object.defineProperty called on non-object");
        };
        let accessor = property.get.is_some() || property.set.is_some();
        let desc = PropDesc {
            value: if accessor {
                None
            } else {
                Some(property.value.unwrap_or_default())
            },
            writable: if accessor {
                None
            } else {
                Some(property.writable)
            },
            get: property
                .get
                .or_else(|| accessor.then_some(Value::Undefined)),
            set: property
                .set
                .or_else(|| accessor.then_some(Value::Undefined)),
            enumerable: Some(property.enumerable),
            configurable: Some(property.configurable),
        };
        let k = self.key(key);
        self.define_property_or_throw(*g, k, desc)
    }

    /// The own enumerable string-keyed property names of `obj`.
    ///
    /// # Errors
    ///
    /// * A proxy trap throws.
    pub fn own_enumerable_keys(&mut self, obj: &Value) -> JsResult<Vec<String>> {
        let Value::Object(g) = obj else {
            return self.type_error("not an object");
        };
        let mut out = Vec::new();
        for k in self.own_property_keys(*g)? {
            if self.key_is_symbol(k) {
                continue;
            }
            if let Some(d) = self.get_own_property(*g, k)?
                && d.enumerable == Some(true)
            {
                out.push(self.key_name(k));
            }
        }
        Ok(out)
    }

    /// A function that runs `f`, constructible with `new` (`f` sees `new.target`).
    pub fn create_constructor(
        &mut self,
        name: &str,
        length: u32,
        f: impl Fn(&mut Self, &Value, &[Value], Option<&Value>) -> JsResult<Value> + 'static,
    ) -> Value {
        let hf: HostConstructor = Rc::new(f);
        Value::Object(self.native_fn_with(name, length, NativeImpl::HostCtor(hf), true, Vec::new()))
    }

    /// `OrdinaryCreateFromConstructor(newTarget, "%Object.prototype%")`, falling back to
    /// `fallback`'s `prototype` property when `new_target` has no object `prototype`.
    ///
    /// # Errors
    ///
    /// * Reading `prototype` throws.
    pub fn create_from_constructor(&mut self, new_target: &Value) -> JsResult<Value> {
        let op = self.intrinsics.object_prototype;
        let proto = self.proto_from_ctor(Some(new_target), op)?;
        Ok(Value::Object(
            self.new_object_with(Some(proto), ObjectKind::Ordinary),
        ))
    }

    /// Sets the `[[Prototype]]` of an object (`Object.setPrototypeOf`).
    ///
    /// # Errors
    ///
    /// * The object is not extensible, or a proxy trap throws.
    pub fn set_prototype(&mut self, obj: &Value, proto: Option<&Value>) -> JsResult<()> {
        let Value::Object(g) = obj else {
            return self.type_error("not an object");
        };
        let p = match proto {
            Some(Value::Object(p)) => Some(*p),
            _ => None,
        };
        if self.set_prototype_of(*g, p)? {
            Ok(())
        } else {
            self.type_error("cannot set prototype")
        }
    }

    /// A new `Uint8Array` holding a copy of `bytes`.
    ///
    /// # Errors
    ///
    /// * The allocation exceeds the buffer limit.
    pub fn new_uint8_array(&mut self, bytes: &[u8]) -> JsResult<Value> {
        let proto = self.intrinsics.typed_arrays[TaKind::Uint8.index()].1;
        self.new_uint8_array_with(&Value::Object(proto), bytes)
    }

    /// [`Self::new_uint8_array`] with another prototype, which the caller keeps rooted.
    ///
    /// # Errors
    ///
    /// * The allocation exceeds the buffer limit, or `proto` is no object.
    pub fn new_uint8_array_with(&mut self, proto: &Value, bytes: &[u8]) -> JsResult<Value> {
        let Value::Object(proto) = proto else {
            return self.type_error("not an object");
        };
        let g = self.allocate_typed_array(TaKind::Uint8, *proto, bytes.len() as u64)?;
        if let Some(TypedArrayData { buffer, .. }) = self.typed_array(g)
            && let Some(b) = self.buffer_mut(buffer)
        {
            b.bytes.copy_from_slice(bytes);
        }
        Ok(Value::Object(g))
    }

    /// [`Self::new_uint8_array`] of bytes that are given away, which spares the copy.
    ///
    /// # Errors
    ///
    /// * They exceed the buffer limit.
    pub fn new_uint8_array_of(&mut self, bytes: Vec<u8>) -> JsResult<Value> {
        let proto = self.intrinsics.typed_arrays[TaKind::Uint8.index()].1;
        let g = self.typed_array_of(proto, bytes)?;
        Ok(Value::Object(g))
    }

    /// An `ArrayBuffer` of bytes that are given away. It can be resized if it has a `max`.
    ///
    /// # Errors
    ///
    /// * They exceed the buffer limit.
    pub fn new_array_buffer_of(&mut self, bytes: Vec<u8>, max: Option<usize>) -> JsResult<Value> {
        let buffer = self.buffer_of(bytes)?;
        if let Some(b) = self.buffer_mut(buffer) {
            b.max_len = max;
        }
        Ok(Value::Object(buffer))
    }

    /// The bytes of an `ArrayBuffer`, and up to where it can be resized, which it then has no
    /// longer: it is detached. `None` for what is none, is shared or was detached before.
    pub fn take_array_buffer(&mut self, value: &Value) -> Option<(Vec<u8>, Option<usize>)> {
        let Value::Object(g) = value else {
            return None;
        };
        let buffer = self
            .buffer_mut(*g)
            .filter(|b| b.shared.is_none() && !b.detached)?;
        buffer.detached = true;
        Some((std::mem::take(&mut buffer.bytes), buffer.max_len))
    }

    /// The bytes viewed by a typed array or `DataView`, or held by an `ArrayBuffer`.
    #[must_use]
    pub fn view_bytes(&self, value: &Value) -> Option<Vec<u8>> {
        self.bytes_of(value).map(Cow::into_owned)
    }

    /// [`Self::view_bytes`] without a copy, but for memory that threads share.
    #[must_use]
    pub fn bytes_of(&self, value: &Value) -> Option<Cow<'_, [u8]>> {
        let (buffer, range) = self.viewed(value)?;
        self.buffer(buffer)?.get(range)
    }

    /// `part` of these bytes, if it is there.
    #[must_use]
    pub fn part_of(&self, value: &Value, part: std::ops::Range<usize>) -> Option<Cow<'_, [u8]>> {
        let (buffer, range) = self.viewed(value)?;
        let part = range.start + part.start..range.start.checked_add(part.end)?;
        (part.end <= range.end)
            .then(|| self.buffer(buffer)?.get(part))
            .flatten()
    }

    /// Replaces the bytes from `at` on of those of [`Self::bytes_of`], if they are there.
    pub fn write_bytes_of(&mut self, value: &Value, at: usize, bytes: &[u8]) -> bool {
        let part = at..at.saturating_add(bytes.len());
        self.change_bytes_of(value, part, |into| into.copy_from_slice(bytes))
            .is_some()
    }

    /// How many bytes [`Self::bytes_of`] gives; 0 if none.
    #[must_use]
    pub fn count_bytes_of(&self, value: &Value) -> usize {
        self.viewed(value).map_or(0, |(_, range)| range.len())
    }

    /// Has `change` change `part` of the bytes of [`Self::bytes_of`]; `None` if they are not
    /// there. In memory that threads share, what it wrote is there when it is done.
    pub fn change_bytes_of<T>(
        &mut self,
        value: &Value,
        part: std::ops::Range<usize>,
        change: impl FnOnce(&mut [u8]) -> T,
    ) -> Option<T> {
        let (buffer, range) = self.viewed(value)?;
        if part.end > range.len() {
            return None;
        }
        let part = range.start + part.start..range.start + part.end;
        self.buffer_mut(buffer)?.change(part, change)
    }

    /// The memory of a `SharedArrayBuffer`, for a runtime on another thread.
    #[must_use]
    pub fn shared_bytes_of(&self, value: &Value) -> Option<Arc<SharedBytes>> {
        let Value::Object(g) = value else {
            return None;
        };
        self.buffer(*g)?.shared.clone()
    }

    /// Another `SharedArrayBuffer` with the memory of one.
    ///
    /// # Errors
    ///
    /// * It exceeds the heap bound.
    pub fn new_shared_array_buffer(&mut self, shared: Arc<SharedBytes>) -> JsResult<Value> {
        self.check_heap_room(shared.held())?;
        let proto = self.intrinsics.shared_array_buffer_prototype;
        Ok(Value::Object(self.buffer_with(proto, shared)))
    }

    /// The buffer and the part of it that `value` views; `None` for what views nothing, or no
    /// longer.
    fn viewed(&self, value: &Value) -> Option<(crate::Gc, std::ops::Range<usize>)> {
        let Value::Object(obj) = value else {
            return None;
        };
        match &self.heap.obj(*obj).kind {
            ObjectKind::ArrayBuffer(data) => Some((*obj, 0..data.len())),
            ObjectKind::TypedArray(view) => {
                let len = self.ta_length(*obj)? * view.kind.size();
                Some((view.buffer, view.offset..view.offset + len))
            }
            ObjectKind::DataView(view) => {
                let data = self.buffer(view.buffer)?;
                let end = view
                    .length
                    .map_or_else(|| data.len(), |len| view.offset + len);
                (view.offset <= end).then_some((view.buffer, view.offset..end))
            }
            _ => None,
        }
    }

    /// Whether `value` is a typed array or `DataView` whose part of the buffer is not there any
    /// more, so that scripts see it with a length of 0: [`Self::bytes_of`] gives nothing then.
    #[must_use]
    pub fn is_lost_view(&self, value: &Value) -> bool {
        let Value::Object(obj) = value else {
            return false;
        };
        let (buffer, end) = match &self.heap.obj(*obj).kind {
            ObjectKind::TypedArray(view) => {
                let length = view.length.unwrap_or(0) * view.kind.size();
                (view.buffer, view.offset + length)
            }
            ObjectKind::DataView(view) => (view.buffer, view.offset + view.length.unwrap_or(0)),
            _ => return false,
        };
        // What has a buffer of another kind is not lost, but out of reach.
        self.buffer(buffer)
            .is_some_and(|data| data.detached || end > data.len())
    }

    /// A `Uint8Array` with prototype `proto`, which the caller keeps rooted, of bytes that are given
    /// away.
    ///
    /// # Errors
    ///
    /// * They exceed the buffer limit, or `proto` is no object.
    pub fn new_uint8_array_of_with(&mut self, proto: &Value, bytes: Vec<u8>) -> JsResult<Value> {
        let Value::Object(proto) = proto else {
            return self.type_error("not an object");
        };
        Ok(Value::Object(self.typed_array_of(*proto, bytes)?))
    }

    /// Takes the bytes out of an `ArrayBuffer` for a moment, until [`Self::return_bytes`]; without
    /// them it looks as if it had none. `None` for what is none, or is shared.
    pub fn lend_bytes(&mut self, buffer: &Value) -> Option<Vec<u8>> {
        let buffer = self.buffer_mut(buffer.as_object()?)?;
        buffer
            .shared
            .is_none()
            .then(|| std::mem::take(&mut buffer.bytes))
    }

    /// Gives the bytes back that [`Self::lend_bytes`] took.
    pub fn return_bytes(&mut self, buffer: &Value, bytes: Vec<u8>) {
        if let Some(buffer) = buffer
            .as_object()
            .and_then(|buffer| self.buffer_mut(buffer))
        {
            buffer.bytes = bytes;
        }
    }

    /// Up to where an `ArrayBuffer` can be resized, if it can.
    #[must_use]
    pub fn most_of_buffer(&self, buffer: &Value) -> Option<usize> {
        self.buffer(buffer.as_object()?)?.max_len
    }

    /// The buffer of a view, and the part of it that the view shows; of an `ArrayBuffer`, all.
    #[must_use]
    pub fn buffer_of_view(&self, view: &Value) -> Option<(Value, std::ops::Range<usize>)> {
        let (buffer, part) = self.viewed(view)?;
        Some((Value::Object(buffer), part))
    }

    /// Whether an `ArrayBuffer`, or the one of a view, is detached.
    #[must_use]
    pub fn was_moved(&self, value: &Value) -> bool {
        let Some(object) = value.as_object() else {
            return false;
        };
        let buffer = match &self.heap.obj(object).kind {
            ObjectKind::TypedArray(view) => view.buffer,
            ObjectKind::DataView(view) => view.buffer,
            _ => object,
        };
        self.buffer(buffer).is_some_and(|buffer| buffer.detached)
    }

    /// What kind of view `value` is.
    #[must_use]
    pub fn view_kind(&self, value: &Value) -> Option<crate::wire::View> {
        match &self.heap.obj(value.as_object()?).kind {
            ObjectKind::TypedArray(view) => Some(crate::wire::View::Array(view.kind)),
            ObjectKind::DataView(_) => Some(crate::wire::View::Data),
            _ => None,
        }
    }

    /// Whether `value` inherits from `proto`, without running script: a proxy ends the search.
    #[must_use]
    pub fn inherits_from(&self, value: &Value, proto: &Value) -> bool {
        let (Value::Object(object), Value::Object(proto)) = (value, proto) else {
            return false;
        };
        let mut at = self.heap.obj(*object).proto;
        while let Some(holder) = at {
            if holder == *proto {
                return true;
            }
            at = self.heap.obj(holder).proto;
        }
        false
    }

    /// The code units of a string in the form it has, one byte each if all are below 256.
    #[must_use]
    pub fn string_parts(&self, s: crate::JsStr) -> crate::heap::StrUnits<'_> {
        self.heap.str_units(s)
    }

    /// A string whose code units are `bytes` (rooted as for [`Runtime::string_value`]).
    pub fn string_from_latin1(&mut self, bytes: &[u8]) -> Value {
        Value::String(crate::JsStr(self.heap.alloc_ascii(bytes)))
    }

    /// The bytes held for scripts, by a rough count: dead objects are in it until they are
    /// collected.
    #[must_use]
    pub fn memory_in_use(&self) -> usize {
        self.used_bytes()
    }

    /// Fails if `bytes` more do not fit under the heap bound, before a host allocates them, even
    /// after a collection. Every value the caller holds must be rooted; a native function's
    /// arguments are.
    ///
    /// # Errors
    ///
    /// * They do not, which stops the script.
    pub fn want_room(&mut self, bytes: usize) -> JsResult<()> {
        self.reserve_heap(bytes)
    }

    /// `Symbol.for(key)`.
    pub fn registered_symbol(&mut self, key: &str) -> Value {
        let key: Vec<u16> = key.encode_utf16().collect();
        let key = crate::string::ConstStr::from_slice(&key);
        Value::Symbol(self.atoms.symbol_for(&key))
    }

    /// A new pending promise and its resolve / reject functions.
    pub fn new_pending_promise(&mut self) -> (Value, Value, Value) {
        let p = self.new_promise_object();
        let (resolve, reject) = self.create_resolving_functions(p);
        (Value::Object(p), resolve, reject)
    }

    /// The state of a promise; `None` for anything else.
    #[must_use]
    pub fn promise_state_of(&self, v: &Value) -> Option<SettledState> {
        let Value::Object(g) = v else { return None };
        match &self.heap.obj(*g).kind {
            ObjectKind::Promise(d) => Some(match &d.state {
                PromiseState::Fulfilled(v) => SettledState::Fulfilled(v.clone()),
                PromiseState::Rejected(v) => SettledState::Rejected(v.clone()),
                PromiseState::Pending { .. } => SettledState::Pending,
            }),
            _ => None,
        }
    }

    /// Whether jobs are queued.
    #[must_use]
    pub fn has_pending_jobs(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Constructs with `new` from the host.
    ///
    /// # Errors
    ///
    /// * The value is not a constructor, or the constructor throws.
    pub fn construct_function(&mut self, f: &Value, args: &[Value]) -> JsResult<Value> {
        self.enter_host_call();
        self.scratch.push(f.clone());
        self.scratch.extend(args.iter().cloned());
        let r = self.construct(f, args, None)?;
        self.scratch.push(r.clone());
        Ok(r)
    }

    /// A new error object from the named global constructor (`Error` when it is missing).
    /// A host object of the embedder's `class` holding `data` in its internal slot, with
    /// prototype `proto` (an ordinary object otherwise).
    pub fn new_host_object(&mut self, proto: Option<&Value>, class: u32, data: u64) -> Value {
        let proto = proto.and_then(Value::as_object);
        let g = self.alloc(crate::object::Object::new(
            proto,
            crate::object::ObjectKind::Host { class, data },
        ));
        Value::Object(g)
    }

    /// An object with `properties` for which `guard` decides what is stored in it: whenever a
    /// script or the host sets a property of the object itself, it is called with the name and the
    /// value, and what it returns is stored; if it throws, nothing is. Defining a property (as
    /// `Object.defineProperty` does) has a third argument, the descriptor. All properties are
    /// writable, enumerable and configurable, and the object stays extensible.
    ///
    /// Otherwise it is an ordinary object, for scripts too, and reading from it is as fast.
    ///
    /// # Panics
    ///
    /// Panics if `guard` is no function.
    pub fn new_guarded_object<'a>(
        &mut self,
        guard: &Value,
        properties: impl IntoIterator<Item = (&'a str, Value)>,
    ) -> Value {
        assert!(
            self.is_callable(guard),
            "the guard of an object is a function"
        );
        let guard = guard.as_object().expect("functions are objects");
        let proto = Some(self.intrinsics.object_prototype);
        let kind = crate::object::ObjectKind::Guarded(guard);
        let g = self.alloc(crate::object::Object::new(proto, kind));
        let empty = crate::shape::GUARDED_ROOT;
        self.heap.obj_mut(g).set_shape_id(empty);
        for (name, value) in properties {
            let key = self.key(name);
            self.define_value(g, key, value, crate::shape::WEC);
        }
        Value::Object(g)
    }

    /// `obj[key]` for a key that is a value (a symbol, or converted with `ToPropertyKey`).
    ///
    /// # Errors
    ///
    /// * The key conversion or a getter throws.
    pub fn get_by_value(&mut self, obj: &Value, key: &Value) -> JsResult<Value> {
        let k = self.to_property_key(key)?;
        self.get_v(obj, k)
    }

    /// The object that goes with the code that runs, and with all that it starts: what `await`,
    /// promise reactions and queued callbacks continue has the one that was current when it was
    /// set up. `undefined` if there is none. It is any object of the host's, and opaque here
    /// (Node's `AsyncLocalStorage` keeps its stores in one; compare the proposal for
    /// `AsyncContext`).
    #[must_use]
    pub fn async_context(&self) -> Value {
        self.async_context.map_or(Value::Undefined, Value::Object)
    }

    /// Makes `context` the current one, or none if it is not an object, and returns what was
    /// current. The host does so around callbacks of its own, and puts back what was there. The
    /// value returned is no root (see [`crate::host::RootTable`]).
    pub fn set_async_context(&mut self, context: &Value) -> Value {
        let former = std::mem::replace(&mut self.async_context, context.as_object());
        former.map_or(Value::Undefined, Value::Object)
    }

    /// Defines `obj[key]` as a hidden data property (writable, configurable, not enumerable).
    ///
    /// # Errors
    ///
    /// * `obj` is not an object, the key conversion throws or the definition is rejected.
    pub fn define_hidden(&mut self, obj: &Value, key: &Value, value: Value) -> JsResult<()> {
        let Value::Object(g) = obj else {
            return self.type_error("Object.defineProperty called on non-object");
        };
        let k = self.to_property_key(key)?;
        let desc = crate::runtime::ops::PropDesc {
            value: Some(value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        };
        self.define_own_property(*g, k, desc).map(|_| ())
    }

    /// `SameValue(a, b)` (`Object.is`).
    #[must_use]
    pub fn same_value(&self, a: &Value, b: &Value) -> bool {
        self.heap.same_value(a, b)
    }

    /// An ordinary object with prototype `proto` (`Object.create(proto)`).
    pub fn new_object_with_proto(&mut self, proto: Option<&Value>) -> Value {
        let proto = proto.and_then(Value::as_object);
        let g = self.alloc(crate::object::Object::new(
            proto,
            crate::object::ObjectKind::Ordinary,
        ));
        Value::Object(g)
    }

    /// The class and internal slot of a host object ([`Runtime::new_host_object`]).
    #[must_use]
    pub fn host_object(&self, value: &Value) -> Option<(u32, u64)> {
        match value {
            Value::Object(g) => match self.heap.obj(*g).kind {
                crate::object::ObjectKind::Host { class, data } => Some((class, data)),
                _ => None,
            },
            _ => None,
        }
    }

    /// The object the embedder's weak table holds under `key` (a DOM node's wrapper), if a
    /// collection has not freed it. The table does not keep its objects alive.
    #[must_use]
    pub fn host_wrapper(&self, key: u64) -> Option<Value> {
        self.heap.host_weak(key).map(Value::Object)
    }

    /// Holds `value` (an object) weakly under `key` in the embedder's weak table; other
    /// values remove the entry.
    pub fn set_host_wrapper(&mut self, key: u64, value: &Value) {
        match value {
            Value::Object(g) => self.heap.set_host_weak(key, *g),
            _ => self.heap.remove_host_weak(key),
        }
    }

    /// Removes `key` from the embedder's weak table.
    pub fn remove_host_wrapper(&mut self, key: u64) {
        self.heap.remove_host_weak(key);
    }

    /// The keys whose objects collections freed from the embedder's weak table since the
    /// last call (the embedder releases what they named).
    pub fn take_freed_host_keys(&mut self) -> Vec<u64> {
        self.heap.take_freed_host_keys()
    }

    pub fn new_error(&mut self, name: &str, message: &str) -> Value {
        let proto = match name {
            "EvalError" => self.intrinsics.eval_error_prototype,
            "TypeError" => self.intrinsics.type_error_prototype,
            "RangeError" => self.intrinsics.range_error_prototype,
            "SyntaxError" => self.intrinsics.syntax_error_prototype,
            "ReferenceError" => self.intrinsics.reference_error_prototype,
            _ => self.intrinsics.error_prototype,
        };
        self.make_error(proto, message)
    }
}
