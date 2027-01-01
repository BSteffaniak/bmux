//! Objects: property storage (shapes, dictionaries, elements) and exotic object kinds.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use crate::bytecode::FunctionCode;
use crate::heap::external::BLOCK;
use crate::shape::{self, Attrs, ShapeId, Shapes, WEC};
use crate::shared::SharedBytes;
use crate::string::JsStr;
use crate::value::{Atom, Gc, PropertyKey, Val, Value};

/// A property's storage: a data value or an accessor pair.
#[derive(Clone, Debug)]
pub enum Slot {
    /// A data property.
    Data(Val),
    /// An accessor property.
    Accessor {
        /// `[[Get]]`
        get: Option<Gc>,
        /// `[[Set]]`
        set: Option<Gc>,
    },
    /// A function's `prototype` object, created on first access (see
    /// `Runtime::materialize_prototype`); a writable data property.
    LazyPrototype,
    /// A builtin method not created yet: the index of its entry in the runtime's lazy builtin
    /// table. Any observable access creates the function and stores it in the slot (see
    /// `Runtime::materialize_slot`), so it behaves exactly as if it had been created eagerly.
    LazyBuiltin(u32),
    /// A host accessor pair not created yet: the index of its entry in the runtime's lazy
    /// accessor table. It holds no heap value; any access that needs the functions (a get, a
    /// set, a descriptor read) creates them and stores the pair in the slot (see
    /// `Runtime::materialize_accessor`). Its attributes carry `ACCESSOR` from the start, so
    /// paths that only test attributes see an accessor.
    LazyAccessor(u32),
}

impl Slot {
    /// The data value (undefined for accessors).
    #[must_use]
    pub fn value(&self) -> Value {
        match self {
            Self::Data(v) => v.get(),
            Self::Accessor { .. }
            | Self::LazyPrototype
            | Self::LazyBuiltin(_)
            | Self::LazyAccessor(_) => Value::Undefined,
        }
    }
}

/// Named-property storage.
#[derive(Debug)]
pub enum Props {
    /// Shared hidden class plus slot values (in a slots cell, see `heap::slots`).
    Shaped(crate::heap::SlotVec),
    /// Dictionary mode after deletions or many properties.
    Dict(Box<Dict>),
}

/// Dictionary-mode properties in insertion order.
#[derive(Debug, Clone, Default)]
pub struct Dict {
    map: DictIndex,
    entries: Vec<Option<(Atom, Slot, Attrs)>>,
}

/// The key index of a [`Dict`]: entry positions by atom, in an open-addressing table with
/// linear probing (at most half full). Dictionary-mode objects are the bags of many keys that
/// keyed reads (`bag[k]`) hit hardest; a `BTreeMap` search over a few hundred keys cost
/// several times the instructions of a probe here.
#[derive(Debug, Clone, Default)]
struct DictIndex {
    /// `(atom, position)` pairs; an empty slot's position is `u32::MAX`.
    slots: Box<[(u32, u32)]>,
    len: usize,
}

impl DictIndex {
    const EMPTY: (u32, u32) = (0, u32::MAX);

    /// The home slot of `key` in a table of `cap` slots (a power of two).
    #[inline]
    const fn home(key: Atom, cap: usize) -> usize {
        // Fibonacci hashing: the product's top bits.
        let h = (key.0 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        #[allow(clippy::cast_possible_truncation)] // Below `cap`, which is a usize.
        let i = (h >> (64 - cap.trailing_zeros())) as usize;
        i
    }

    #[inline]
    fn get(&self, key: Atom) -> Option<usize> {
        let cap = self.slots.len();
        if cap == 0 {
            return None;
        }
        let mut i = Self::home(key, cap);
        loop {
            let (k, pos) = self.slots[i];
            if pos == u32::MAX {
                return None;
            }
            if k == key.0 {
                return Some(pos as usize);
            }
            i = (i + 1) & (cap - 1);
        }
    }

    /// Maps `key` to `pos` (replacing an earlier position).
    fn insert(&mut self, key: Atom, pos: usize) {
        if (self.len + 1) * 2 > self.slots.len() {
            self.grow();
        }
        let pos = u32::try_from(pos).unwrap_or(u32::MAX - 1);
        let cap = self.slots.len();
        let mut i = Self::home(key, cap);
        loop {
            let (k, p) = self.slots[i];
            if p == u32::MAX {
                self.slots[i] = (key.0, pos);
                self.len += 1;
                return;
            }
            if k == key.0 {
                self.slots[i].1 = pos;
                return;
            }
            i = (i + 1) & (cap - 1);
        }
    }

    #[cold]
    fn grow(&mut self) {
        let cap = (self.slots.len() * 2).max(8);
        let old = std::mem::replace(&mut self.slots, vec![Self::EMPTY; cap].into_boxed_slice());
        crate::heap::external::note_vec::<(u32, u32)>(old.len(), cap);
        self.len = 0;
        for &(k, p) in &*old {
            if p != u32::MAX {
                self.insert(Atom(k), p as usize);
            }
        }
    }

    /// Removes `key`, returning its position. Backward-shift deletion keeps every probe run
    /// unbroken, so lookups never need tombstones.
    fn remove(&mut self, key: Atom) -> Option<usize> {
        let cap = self.slots.len();
        if cap == 0 {
            return None;
        }
        let mask = cap - 1;
        let mut i = Self::home(key, cap);
        let pos = loop {
            let (k, p) = self.slots[i];
            if p == u32::MAX {
                return None;
            }
            if k == key.0 {
                break p as usize;
            }
            i = (i + 1) & mask;
        };
        let mut hole = i;
        let mut j = (i + 1) & mask;
        loop {
            let (k, p) = self.slots[j];
            if p == u32::MAX {
                break;
            }
            // The entry at `j` moves into the hole unless its home lies cyclically within
            // (hole, j], where it would no longer be reachable from its home.
            let start = Self::home(Atom(k), cap);
            if j.wrapping_sub(start) & mask >= j.wrapping_sub(hole) & mask {
                self.slots[hole] = self.slots[j];
                hole = j;
            }
            j = (j + 1) & mask;
        }
        self.slots[hole] = Self::EMPTY;
        self.len -= 1;
        Some(pos)
    }

    fn clear(&mut self) {
        self.slots.fill(Self::EMPTY);
        self.len = 0;
    }

    const fn len(&self) -> usize {
        self.len
    }

    /// The table's `malloc` bytes.
    const fn heap_bytes(&self) -> usize {
        self.slots.len() * std::mem::size_of::<(u32, u32)>()
    }
}

impl Dict {
    fn with_capacity(properties: usize) -> Self {
        let slots = vec![DictIndex::EMPTY; (properties * 2).next_power_of_two()];
        Self {
            map: DictIndex {
                slots: slots.into_boxed_slice(),
                len: 0,
            },
            entries: Vec::with_capacity(properties),
        }
    }

    /// All slots (for tracing).
    pub fn slots(&self) -> impl Iterator<Item = &Slot> {
        self.entries.iter().flatten().map(|(_, s, _)| s)
    }

    /// Entries, deleted ones included (for heap accounting).
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.entries.len()
    }

    /// The `malloc` bytes of the dictionary (its box, entries and index; see
    /// `heap::external`).
    #[must_use]
    pub const fn heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.entries.capacity() * std::mem::size_of::<Option<(Atom, Slot, Attrs)>>()
            + self.map.heap_bytes()
    }

    /// Appends an entry, noting the growth (see `heap::external`).
    fn push(&mut self, key: Atom, slot: Slot, attrs: Attrs) {
        let cap = self.entries.capacity();
        self.map.insert(key, self.entries.len());
        self.entries.push(Some((key, slot, attrs)));
        crate::heap::external::note_vec::<Option<(Atom, Slot, Attrs)>>(
            cap,
            self.entries.capacity(),
        );
    }

    /// The keys, in insertion order.
    pub fn keys(&self) -> impl Iterator<Item = Atom> + '_ {
        self.entries.iter().flatten().map(|(k, _, _)| *k)
    }

    fn compact(&mut self) {
        if self.entries.len() > 16 && self.map.len() * 2 < self.entries.len() {
            self.entries.retain(Option::is_some);
            self.map.clear();
            for (i, e) in self.entries.iter().enumerate() {
                if let Some((k, _, _)) = e {
                    self.map.insert(*k, i);
                }
            }
        }
    }
}

pub use crate::heap::{DenseVec, Elements, ElemsMut, ElemsRef};

/// Dense arrays grow up to this many holes past the end before switching to sparse storage.
const MAX_DENSE_GAP: u32 = 1024;

/// A native function implementation.
pub type NativeFnPtr =
    fn(&mut crate::Runtime, &Value, &[Value], Option<&Value>) -> crate::JsResult<Value>;

/// A host closure.
pub type HostFn = Rc<dyn Fn(&mut crate::Runtime, &Value, &[Value]) -> crate::JsResult<Value>>;

/// A host function by identity ([`HostId::call`]): `(runtime, key, datum, this, args)`.
pub type HostIdFn = fn(&mut crate::Runtime, usize, u32, &Value, &[Value]) -> crate::JsResult<Value>;

/// A host function without a closure.
///
/// It is a function pointer, a key the host gives it (opaque to the engine, such as the
/// host's own function pointer) and a small datum (such as an index into a name table). The
/// state it reads lives with its realm
/// ([`crate::Runtime::set_realm_host_data`]), so functions like it can be created on first
/// access ([`crate::Runtime::define_host_method`]) and share no per-function allocation.
///
/// A realm image copies it verbatim into every runtime of the process, on any thread
/// ([`crate::Runtime::capture_realm_image`]): `call`, `key` and `datum` must mean the same in
/// all of them (function pointers and indexes into tables every runtime has alike, never an
/// address of one runtime's or one thread's data).
#[derive(Clone, Copy, Debug)]
pub struct HostId {
    /// The entry point.
    pub call: HostIdFn,
    /// Passed to `call`.
    pub key: usize,
    /// Passed to `call`.
    pub datum: u32,
}

/// How a native function is implemented.
#[derive(Clone)]
pub enum NativeImpl {
    /// A builtin function pointer.
    Builtin(NativeFnPtr),
    /// A host closure.
    Host(HostFn),
    /// A host constructor closure (sees `new.target`).
    HostCtor(crate::host::HostConstructor),
    /// A host function by identity.
    Id(HostId),
}

impl std::fmt::Debug for NativeImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Builtin(_) => f.write_str("Builtin"),
            Self::Host(_) => f.write_str("Host"),
            Self::HostCtor(_) => f.write_str("HostCtor"),
            Self::Id(_) => f.write_str("Id"),
        }
    }
}

/// A native function object.
#[derive(Debug, Clone)]
pub struct NativeFunction {
    /// The implementation.
    pub imp: NativeImpl,
    /// Captured values (traced by the collector).
    pub data: Vec<Value>,
    /// Whether `new` is allowed.
    pub constructor: bool,
    /// `[[Realm]]` (a [`crate::runtime::Realm`] index).
    pub realm: u32,
}

/// A bytecode function object.
///
/// Its code is its function's instance ([`FunctionCode`]), or, for a closure of a function
/// no call ran yet, the instance of the function its code is nested in and the constant
/// holding it: most functions a page defines never run, and those need no instance of their
/// own. The first call makes (or finds) the function's instance and keeps it.
#[derive(Debug, Clone)]
pub struct Closure {
    /// The function's instance, or the instance its code is nested in (see `nested`).
    code: Rc<FunctionCode>,
    /// The captured environment.
    pub env: Option<Gc>,
    /// `[[HomeObject]]` for `super` lookups.
    pub home: Option<Gc>,
    /// For class constructors with fields or private methods: what instances get (boxed:
    /// most functions have none, and the closure lives in every function object's cell).
    pub class: Option<Box<ClassElements>>,
    /// `[[ClassFieldInitializerName]]` / brand marker for private names.
    pub is_class_constructor: bool,
    /// `[[Realm]]` (a [`crate::runtime::Realm`] index).
    pub realm: u32,
    /// `READY` (0): `code` is the function's instance and compiled; `OWN` (`u16::MAX`): its
    /// instance, perhaps a placeholder still; else the function is constant `nested - 1` of
    /// `code` (in the closure's padding).
    nested: u16,
}

// Function objects' cells hold it.
const _: () = assert!(std::mem::size_of::<Closure>() <= 32);

/// [`Closure::nested`] for a closure whose code is its function's compiled instance.
const READY: u16 = 0;
/// [`Closure::nested`] for a closure whose code is its function's instance, perhaps a
/// placeholder.
const OWN: u16 = u16::MAX;

/// A closure's code (see [`Closure`]): its function's instance, or the instance its code is
/// nested in and the constant holding it.
#[derive(Debug, Clone)]
pub struct ClosureCode {
    code: Rc<FunctionCode>,
    nested: u16,
}

impl ClosureCode {
    /// The function's instance.
    #[must_use]
    pub fn instance(code: Rc<FunctionCode>) -> Self {
        let nested = if code.is_placeholder() { OWN } else { READY };
        Self { code, nested }
    }

    /// The function constant `index` of `parent` holds, without an instance of it; `None`
    /// when the constant is not a function (class constructors are made with their
    /// instances) or the index does not fit.
    #[must_use]
    pub fn nested_in(parent: &Rc<FunctionCode>, index: usize) -> Option<Self> {
        let nested = u16::try_from(index + 1).ok().filter(|&n| n != OWN)?;
        match parent.consts.get(index)? {
            crate::bytecode::Const::Function(f) if !f.is_class_constructor => {}
            _ => return None,
        }
        Some(Self {
            code: Rc::clone(parent),
            nested,
        })
    }

    /// The function's code.
    #[must_use]
    pub fn code(&self) -> &crate::bytecode::Code {
        resolve(&self.code, self.nested)
    }

    /// The function's code as the code around it holds it (a placeholder's, not the body its
    /// instance took).
    #[must_use]
    pub fn named(&self) -> &crate::bytecode::Code {
        match self.nested {
            READY | OWN => self.code.placeholder().unwrap_or(&self.code),
            _ => self.code(),
        }
    }

    /// The function's instance, if one was made.
    #[must_use]
    pub fn made(&self) -> Option<&Rc<FunctionCode>> {
        match self.nested {
            READY | OWN => Some(&self.code),
            n => self.code.nested_made(usize::from(n - 1)),
        }
    }
}

/// The code of a closure's function, given its `code` and `nested`.
#[inline]
fn resolve(code: &Rc<FunctionCode>, nested: u16) -> &crate::bytecode::Code {
    match nested {
        READY | OWN => code,
        n => code
            .nested_code(usize::from(n - 1))
            .map_or(&**code, |c| &**c),
    }
}

impl Closure {
    /// A closure of the function `code` is an instance of.
    #[must_use]
    pub fn new(code: Rc<FunctionCode>, env: Option<Gc>, home: Option<Gc>, realm: u32) -> Self {
        Self::of(ClosureCode::instance(code), env, home, realm)
    }

    /// A closure with the code `code`.
    #[must_use]
    pub fn of(code: ClosureCode, env: Option<Gc>, home: Option<Gc>, realm: u32) -> Self {
        Self {
            code: code.code,
            env,
            home,
            class: None,
            is_class_constructor: false,
            realm,
            nested: code.nested,
        }
    }

    /// The closure's code.
    #[must_use]
    pub fn closure_code(&self) -> ClosureCode {
        ClosureCode {
            code: Rc::clone(&self.code),
            nested: self.nested,
        }
    }

    /// Writes the code of a closure whose cell holds bits copied from another heap, which
    /// are overwritten without being read or dropped.
    ///
    /// # Safety
    ///
    /// `this` points to such a closure, valid for writes.
    pub unsafe fn write_code(this: *mut Self, code: &ClosureCode) {
        // SAFETY: the caller's contract.
        unsafe {
            std::ptr::addr_of_mut!((*this).code).write(Rc::clone(&code.code));
            std::ptr::addr_of_mut!((*this).nested).write(code.nested);
        }
    }

    /// The function's compiled instance, when the closure has it (calls take the fast way).
    #[inline]
    #[must_use]
    pub const fn ready(&self) -> Option<&Rc<FunctionCode>> {
        if self.nested == READY {
            Some(&self.code)
        } else {
            None
        }
    }

    /// The function's instance, when the closure has it (it may be a placeholder still).
    #[inline]
    #[must_use]
    pub const fn instance(&self) -> Option<&Rc<FunctionCode>> {
        if self.nested == READY || self.nested == OWN {
            Some(&self.code)
        } else {
            None
        }
    }

    /// For a closure without its function's instance: the instance its code is nested in and
    /// the constant's index.
    #[inline]
    #[must_use]
    pub const fn nested(&self) -> Option<(&Rc<FunctionCode>, usize)> {
        if self.nested == READY || self.nested == OWN {
            None
        } else {
            Some((&self.code, (self.nested - 1) as usize))
        }
    }

    /// The function's code (the placeholder's, or its body's once its instance took it).
    #[inline]
    #[must_use]
    pub fn code(&self) -> &crate::bytecode::Code {
        resolve(&self.code, self.nested)
    }

    /// Gives the closure its function's instance.
    pub fn set_instance(&mut self, code: Rc<FunctionCode>) {
        self.nested = if code.is_placeholder() { OWN } else { READY };
        self.code = code;
    }

    /// Whether a call may take the fast way, which a class constructor's never does: the
    /// function's flag, or for a closure without its instance (never a class constructor),
    /// the flag of the code it is nested in, which at worst sends the call the slow way.
    #[inline]
    #[must_use]
    pub fn may_call_fast(&self) -> bool {
        !self.code.is_class_constructor()
    }

    /// The function's compiled instance when the closure has it and it is a constructor.
    #[inline]
    #[must_use]
    pub fn ready_constructor(&self) -> Option<&Rc<FunctionCode>> {
        self.ready().filter(|c| c.is_constructor())
    }
}

/// A class constructor's instance elements.
#[derive(Debug, Clone, Default)]
pub struct ClassElements {
    /// Instance field records in definition order.
    pub fields: Vec<FieldRecord>,
    /// The private methods/accessors to install on instances.
    pub private_methods: Vec<(Atom, PrivateElement)>,
}

impl Closure {
    /// Instance field records in definition order.
    #[must_use]
    pub fn fields(&self) -> &[FieldRecord] {
        self.class.as_ref().map_or(&[], |c| &c.fields)
    }

    /// The private methods/accessors to install on instances.
    #[must_use]
    pub fn private_methods(&self) -> &[(Atom, PrivateElement)] {
        self.class.as_ref().map_or(&[], |c| &c.private_methods)
    }

    /// The instance elements, created on first use.
    pub fn class_mut(&mut self) -> &mut ClassElements {
        self.class.get_or_insert_default()
    }
}

/// A class instance field.
#[derive(Debug, Clone)]
pub struct FieldRecord {
    /// The property key (string / symbol value) or private name symbol.
    pub key: Value,
    /// Whether the key is a private name.
    pub private: bool,
    /// The initializer function, called with the instance as `this`.
    pub init: Option<Gc>,
}

/// A private element stored on an object.
#[derive(Debug, Clone)]
pub enum PrivateElement {
    /// A private field.
    Field(Value),
    /// A private method (not writable).
    Method(Gc),
    /// A private accessor.
    Accessor {
        /// Getter.
        get: Option<Gc>,
        /// Setter.
        set: Option<Gc>,
    },
}

/// A bound function.
#[derive(Debug, Clone)]
pub struct BoundFunction {
    /// The target.
    pub target: Gc,
    /// The bound `this`.
    pub this: Value,
    /// Bound leading arguments.
    pub args: Vec<Value>,
}

impl BoundFunction {
    /// The `malloc` memory of its arguments (it lives in its object's cell).
    pub(crate) const fn heap_bytes(&self) -> usize {
        match self.args.capacity() {
            0 => 0,
            n => n * size_of::<Value>() + BLOCK,
        }
    }
}

/// Map / Set storage preserving insertion order with tombstones (for live iteration).
#[derive(Debug, Clone, Default)]
pub struct MapData {
    /// Entries in insertion order; `None` marks a deleted entry.
    pub entries: Vec<Option<(Value, Value)>>,
    /// Number of live entries.
    pub live: usize,
    /// Lookup index from a normalized key to entry positions.
    pub index: BTreeMap<MapKey, usize>,
    /// The sequence number of each entry, once entries were dropped (empty before: an entry's
    /// number is its position). Iterators hold these, so they stay in place.
    seqs: Vec<u64>,
    /// The sequence number of the next new entry, once entries were dropped.
    next_seq: u64,
    /// The `malloc` bytes of the text in `index`'s keys.
    key_text: usize,
}

/// A normalized key for Map/Set lookup (`SameValueZero`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum MapKey {
    /// `undefined`
    Undefined,
    /// `null`
    Null,
    /// booleans
    Bool(bool),
    /// numbers by canonical bits (NaN and -0 normalized)
    Number(u64),
    /// strings by content
    String(Vec<u16>),
    /// symbols
    Symbol(u32),
    /// `BigInt` by decimal text
    BigInt(String),
    /// objects by handle
    Object(u32),
}

impl MapKey {
    /// The `malloc` bytes of a text key.
    const fn heap_bytes(&self) -> usize {
        match self {
            Self::String(units) => units.capacity() * size_of::<u16>() + BLOCK,
            Self::BigInt(digits) => digits.capacity() + BLOCK,
            _ => 0,
        }
    }

    /// Normalizes a value.
    #[must_use]
    pub fn from_value(v: &Value, heap: &crate::heap::Heap) -> Self {
        match v {
            Value::Undefined | Value::Empty => Self::Undefined,
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => {
                let n = if *n == 0.0 { 0.0 } else { *n };
                Self::Number(if n.is_nan() {
                    f64::NAN.to_bits()
                } else {
                    n.to_bits()
                })
            }
            Value::String(s) => Self::String(heap.str_units(*s).iter().collect()),
            Value::Symbol(s) => Self::Symbol(s.0),
            Value::BigInt(b) => Self::BigInt(b.get(heap).to_string_radix(16)),
            Value::Object(g) => Self::Object(g.index()),
        }
    }
}

impl MapData {
    /// The `malloc` bytes of the entries and their index (see `heap::external`).
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Option<(Value, Value)>>()
            + self.seqs.capacity() * std::mem::size_of::<u64>()
            + self.index.len() * crate::heap::external::btree_entry::<MapKey, usize>()
            + self.key_text
    }

    /// Finds an entry position by its normalized key ([`MapKey::from_value`]).
    #[must_use]
    pub fn find(&self, key: &MapKey) -> Option<usize> {
        self.index.get(key).copied()
    }

    /// Inserts or updates; `mk` is `key`'s normalized form.
    pub fn set(&mut self, mk: MapKey, key: Value, value: Value) {
        let key = match key {
            Value::Number(n) if n.abs() < f64::MIN_POSITIVE && n == 0.0 => Value::Number(0.0),
            k => k,
        };
        if let Some(&i) = self.index.get(&mk) {
            if let Some(e) = self.entries[i].as_mut() {
                e.1 = value;
            }
            return;
        }
        let cap = self.entries.capacity();
        if self.entries.len() == cap && self.live * 2 <= cap && cap >= 16 {
            // Mostly deleted entries: drop those instead of growing, so a map used as a queue
            // or a cache takes what it holds, not what it ever held.
            self.compact();
        }
        let text = mk.heap_bytes();
        self.key_text += text;
        self.index.insert(mk, self.entries.len());
        self.entries.push(Some((key, value)));
        if self.next_seq > 0 {
            let cap = self.seqs.capacity();
            self.seqs.push(self.next_seq);
            self.next_seq += 1;
            crate::heap::external::note_vec::<u64>(cap, self.seqs.capacity());
        }
        self.live += 1;
        crate::heap::external::note_vec::<Option<(Value, Value)>>(cap, self.entries.capacity());
        crate::heap::external::note(crate::heap::external::btree_entry::<MapKey, usize>() + text);
    }

    /// Deletes; returns whether an entry existed.
    pub fn delete(&mut self, key: &MapKey) -> bool {
        if let Some((key, i)) = self.index.remove_entry(key) {
            self.key_text -= key.heap_bytes();
            self.entries[i] = None;
            self.live -= 1;
            return true;
        }
        false
    }

    /// Removes all entries (iterators go on with the ones added later).
    pub fn clear(&mut self) {
        self.index.clear();
        self.key_text = 0;
        self.live = 0;
        self.next_seq = self.end();
        self.entries.clear();
        self.seqs.clear();
    }

    /// The sequence number past the last entry.
    const fn end(&self) -> u64 {
        if self.next_seq > 0 {
            self.next_seq
        } else {
            self.entries.len() as u64
        }
    }

    /// Drops the deleted entries.
    fn compact(&mut self) {
        let end = self.end();
        let numbered = self.next_seq > 0;
        let mut places = vec![0_usize; self.entries.len()];
        let mut seqs = Vec::with_capacity(self.entries.capacity());
        for (at, entry) in self.entries.iter().enumerate() {
            if entry.is_some() {
                places[at] = seqs.len();
                seqs.push(if numbered { self.seqs[at] } else { at as u64 });
            }
        }
        self.entries.retain(Option::is_some);
        for at in self.index.values_mut() {
            *at = places[*at];
        }
        crate::heap::external::note_vec::<u64>(self.seqs.capacity(), seqs.capacity());
        self.seqs = seqs;
        self.next_seq = end;
    }

    /// The first entry an iterator at `seq` (0 to start) has not passed, moving it past that
    /// one; `None` at the end, where entries added later may still follow.
    pub fn next_from(&self, seq: &mut u64) -> Option<&(Value, Value)> {
        let mut at = if self.next_seq == 0 {
            usize::try_from(*seq).unwrap_or(usize::MAX)
        } else {
            // Without gaps since the first entry (a queue's), the place is known.
            let first = self.seqs.first().copied().unwrap_or(0);
            usize::try_from(seq.saturating_sub(first))
                .ok()
                .filter(|&at| self.seqs.get(at) == Some(seq))
                .unwrap_or_else(|| self.seqs.partition_point(|s| s < seq))
        };
        while let Some(entry) = self.entries.get(at) {
            if let Some(entry) = entry {
                *seq = 1 + if self.next_seq == 0 {
                    at as u64
                } else {
                    self.seqs[at]
                };
                return Some(entry);
            }
            at += 1;
        }
        None
    }
}

/// What an iterator helper does with its underlying iterator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperOp {
    /// `map(mapper)`.
    Map,
    /// `filter(predicate)`.
    Filter,
    /// `take(limit)`: `counter` holds what remains.
    Take,
    /// `drop(limit)`: `counter` holds what remains to skip.
    Drop,
    /// `flatMap(mapper)`.
    FlatMap,
    /// An `Iterator.from` wrapper (`%WrapForValidIteratorPrototype%`).
    Wrap,
}

/// An iterator helper's generator state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperState {
    /// Not started.
    Start,
    /// Suspended after producing a value.
    Yield,
    /// Running (`next` / `return` re-entered from a callback throws).
    Running,
    /// Completed.
    Done,
}

/// An iterator helper object's internal slots.
#[derive(Debug, Clone)]
pub struct IteratorHelperData {
    /// The operation.
    pub op: HelperOp,
    /// The generator state.
    pub state: HelperState,
    /// The underlying iterator and its `next` method.
    pub iterated: (Value, Value),
    /// The mapper or predicate.
    pub func: Value,
    /// The callback index, or the remaining limit for `take` / `drop`.
    pub counter: f64,
    /// `flatMap`'s current inner iterator and its `next` method.
    pub inner: Option<(Value, Value)>,
}

/// Promise state.
#[derive(Debug, Clone)]
pub enum PromiseState {
    /// Pending with reactions.
    Pending {
        /// Fulfill reactions.
        fulfill: Vec<Reaction>,
        /// Reject reactions.
        reject: Vec<Reaction>,
    },
    /// Fulfilled.
    Fulfilled(Value),
    /// Rejected.
    Rejected(Value),
}

/// A promise reaction handler.
#[derive(Debug, Clone)]
pub enum ReactionHandler {
    /// A JavaScript callable (or `None` for the identity / thrower default).
    Callable(Option<Value>),
    /// Resume a suspended coroutine (await).
    Resume {
        /// The coroutine object.
        coroutine: Gc,
        /// Resume by throwing.
        throw: bool,
    },
}

/// A promise reaction record.
#[derive(Debug, Clone)]
pub struct Reaction {
    /// The derived promise capability (promise, resolve, reject), if any.
    pub capability: Option<(Value, Value, Value)>,
    /// Whether this is a fulfill reaction.
    pub fulfill: bool,
    /// The async context the handler runs in (see [`crate::Runtime::async_context`]).
    pub context: Option<Gc>,
    /// The handler.
    pub handler: ReactionHandler,
}

// Every `await` makes two: the context has to fit where there was padding.
const _: () = assert!(size_of::<Reaction>() <= 72);

/// Promise data.
#[derive(Debug, Clone)]
pub struct PromiseData {
    /// State.
    pub state: PromiseState,
    /// `[[PromiseIsHandled]]`.
    pub handled: bool,
}

impl PromiseData {
    /// The `malloc` memory of its reactions (it lives in its object's cell).
    pub(crate) const fn heap_bytes(&self) -> usize {
        match &self.state {
            PromiseState::Pending { fulfill, reject } if fulfill.capacity() > 0 => {
                (fulfill.capacity() + reject.capacity()) * size_of::<Reaction>() + 2 * BLOCK
            }
            _ => 0,
        }
    }
}

/// A suspended execution frame (generators, async functions).
#[derive(Debug, Clone)]
pub struct SavedFrame {
    /// The function's code.
    pub code: Rc<FunctionCode>,
    /// Program counter to resume at.
    pub pc: usize,
    /// Register values.
    pub(crate) regs: Vec<crate::value::Val>,
    /// Current environment.
    pub env: Option<Gc>,
    /// Number of pushed environments (for exception unwinding).
    pub env_depth: u32,
    /// `this`.
    pub(crate) this: crate::value::Val,
    /// The callee function.
    pub callee: Option<Gc>,
    /// `new.target`.
    pub(crate) new_target: crate::value::Val,
    /// The number of actual arguments saved at the start of `regs` (before the registers).
    pub argc: u32,
    /// Register receiving the value sent on resume.
    pub resume_reg: u16,
    /// The realm the frame runs in.
    pub realm: u32,
}

/// Generator / coroutine state.
#[derive(Debug, Clone)]
pub enum GenState {
    /// Created, not started (frame saved at the start of the body).
    SuspendedStart,
    /// Suspended at a `yield` / `await`.
    SuspendedYield,
    /// Running.
    Executing,
    /// Finished.
    Completed,
}

/// A generator or coroutine.
#[derive(Debug, Clone)]
pub struct GeneratorData {
    /// State.
    pub state: GenState,
    /// The suspended frame.
    pub frame: Option<Box<SavedFrame>>,
    /// For async functions / async generators: the result promise.
    pub promise: Option<Gc>,
    /// Async generator request queue: (completion kind, value, promise capability).
    pub queue: Vec<AsyncGenRequest>,
    /// The kind of coroutine.
    pub kind: CoroutineKind,
}

/// What a coroutine object drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoroutineKind {
    /// `function*`
    Generator,
    /// `async function`
    Async,
    /// `async function*`
    AsyncGenerator,
}

/// A queued async generator request.
#[derive(Debug, Clone)]
pub struct AsyncGenRequest {
    /// 0 = next, 1 = throw, 2 = return.
    pub kind: u8,
    /// The value.
    pub value: Value,
    /// The promise to settle.
    pub promise: Gc,
}

/// Proxy data.
#[derive(Debug, Clone, Copy)]
pub struct ProxyData {
    /// The target (`None` once revoked).
    pub target: Option<Gc>,
    /// The handler (`None` once revoked).
    pub handler: Option<Gc>,
    /// Whether the target is callable.
    pub callable: bool,
    /// Whether the target is a constructor.
    pub constructor: bool,
}

/// Iterator kinds for builtin iterators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IterKind {
    /// Keys.
    Keys,
    /// Values.
    Values,
    /// `[key, value]` pairs.
    Entries,
}

/// `for-in` iteration state.
#[derive(Debug, Clone)]
pub struct ForInData {
    /// The object being enumerated (changes as the prototype chain is walked).
    pub object: Option<Gc>,
    /// String keys of the current object.
    pub pending: Vec<PropertyKey>,
    /// How many of them were visited.
    pub at: usize,
    /// Keys of the objects before (to skip shadowed names).
    pub visited: std::collections::BTreeSet<PropertyKey>,
    /// The shape of the current object when its keys were loaded, if it says that all those with
    /// a name are enumerable.
    pub shape: Option<ShapeId>,
    /// Whether the current object's keys have been loaded.
    pub loaded: bool,
}

impl ForInData {
    /// The `malloc` memory of its key lists (it lives in its object's cell).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.pending.capacity() * size_of::<PropertyKey>()
            + self.visited.len() * 2 * size_of::<PropertyKey>()
    }
}

/// A `FinalizationRegistry`'s cleanup callback and registered cells.
#[derive(Debug, Clone, Default)]
pub struct RegistryData {
    /// The cleanup callback (traced strongly).
    pub cleanup: Value,
    /// `(target, held value, unregister token)`: targets and tokens are traced weakly.
    pub cells: Vec<(Value, Value, Value)>,
}

impl RegistryData {
    /// Its `malloc` memory.
    pub(crate) const fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.cells.capacity() * size_of::<(Value, Value, Value)>() + 2 * BLOCK
    }
}

/// How a [`Resource`] is disposed of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposal {
    /// `method` is called on the value.
    Method,
    /// As `Method`, with the `Symbol.dispose` method of an asynchronous resource: its result
    /// is not waited for.
    SyncMethod,
    /// `method` is called with the value.
    Argument,
    /// `method` is called without the value.
    Callback,
    /// There is nothing to call (`null` in an `await using`).
    Nothing,
}

/// A `DisposableResource`.
#[derive(Debug, Clone)]
pub struct Resource {
    /// The value.
    pub value: Value,
    /// What disposes of it.
    pub method: Value,
    /// How `method` is called.
    pub disposal: Disposal,
    /// The result is waited for.
    pub asynchronous: bool,
}

/// The resources of a `DisposableStack`, an `AsyncDisposableStack` or a scope with `using`
/// declarations, and how far disposing of them is.
#[derive(Debug, Default)]
#[allow(clippy::struct_excessive_bools)] // Independent facts.
pub struct DisposableStack {
    /// The resources, disposed of from the last one on.
    pub resources: Vec<Resource>,
    /// An `AsyncDisposableStack`.
    pub asynchronous: bool,
    /// Disposed of, or its resources moved.
    pub disposed: bool,
    /// What the scope or a disposal threw so far.
    pub failure: Option<Value>,
    /// Something that is to be waited for had nothing to wait for (`needsAwait`).
    pub must_wait: bool,
    /// A disposal was waited for (`hasAwaited`).
    pub waited: bool,
}

impl DisposableStack {
    /// Its `malloc` memory.
    pub(crate) const fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.resources.capacity() * size_of::<Resource>() + 2 * BLOCK
    }
}

/// `ArrayBuffer` / `SharedArrayBuffer` storage.
#[derive(Debug, Clone, Default)]
pub struct BufferData {
    /// The bytes (empty once detached, and for a `SharedArrayBuffer`).
    pub bytes: Vec<u8>,
    /// Detached (transferred or detached by the host).
    pub detached: bool,
    /// `maxByteLength` for resizable / growable buffers.
    pub max_len: Option<usize>,
    /// The memory of a `SharedArrayBuffer`, which runtimes on other threads may have, too.
    pub shared: Option<Arc<SharedBytes>>,
}

impl BufferData {
    /// How many bytes it has now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shared
            .as_ref()
            .map_or(self.bytes.len(), |shared| shared.len())
    }

    /// Whether it has none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes that it keeps in memory.
    #[must_use]
    pub fn held(&self) -> usize {
        self.shared
            .as_ref()
            .map_or(self.bytes.len(), |shared| shared.held())
    }

    /// The bytes of `range`, if they are there; a copy if they are shared.
    #[must_use]
    pub fn get(&self, range: Range<usize>) -> Option<Cow<'_, [u8]>> {
        let Some(shared) = &self.shared else {
            return self.bytes.get(range).map(Cow::Borrowed);
        };
        let mut bytes = vec![0; range.len()];
        shared
            .read(range.start, &mut bytes)
            .then_some(Cow::Owned(bytes))
    }

    /// Replaces the bytes from `at` on, if they are there.
    pub fn put(&mut self, at: usize, bytes: &[u8]) -> bool {
        if let Some(shared) = &self.shared {
            return shared.write(at, bytes);
        }
        let place = self.bytes.get_mut(at..at + bytes.len());
        place.map(|place| place.copy_from_slice(bytes)).is_some()
    }

    /// Has `change` change the bytes of `range`, if they are there; in a copy if they are shared,
    /// which is then written back.
    pub fn change<T>(
        &mut self,
        range: Range<usize>,
        change: impl FnOnce(&mut [u8]) -> T,
    ) -> Option<T> {
        let Some(shared) = &self.shared else {
            return self.bytes.get_mut(range).map(change);
        };
        let mut bytes = vec![0; range.len()];
        if !shared.read(range.start, &mut bytes) {
            return None;
        }
        let before = bytes.clone();
        let made = change(&mut bytes);
        // What stayed is left alone: another thread may have changed it meanwhile.
        let mut at = range.start;
        for (new, old) in bytes.chunks(8).zip(before.chunks(8)) {
            let differs = |(new, old): (&u8, &u8)| new != old;
            if let Some(first) = new.iter().zip(old).position(differs)
                && let Some(last) = new.iter().zip(old).rposition(differs)
            {
                shared.write(at + first, &new[first..=last]);
            }
            at += new.len();
        }
        Some(made)
    }
}

/// Typed array element types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum TaKind {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    BigInt64,
    BigUint64,
    Float16,
    Float32,
    Float64,
}

impl TaKind {
    /// Every kind, in constructor order.
    pub const ALL: [Self; 12] = [
        Self::Int8,
        Self::Uint8,
        Self::Uint8Clamped,
        Self::Int16,
        Self::Uint16,
        Self::Int32,
        Self::Uint32,
        Self::BigInt64,
        Self::BigUint64,
        Self::Float16,
        Self::Float32,
        Self::Float64,
    ];

    /// Bytes per element.
    #[must_use]
    pub const fn size(self) -> usize {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 1,
            Self::Int16 | Self::Uint16 | Self::Float16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            Self::BigInt64 | Self::BigUint64 | Self::Float64 => 8,
        }
    }

    /// The constructor name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Int8 => "Int8Array",
            Self::Uint8 => "Uint8Array",
            Self::Uint8Clamped => "Uint8ClampedArray",
            Self::Int16 => "Int16Array",
            Self::Uint16 => "Uint16Array",
            Self::Int32 => "Int32Array",
            Self::Uint32 => "Uint32Array",
            Self::BigInt64 => "BigInt64Array",
            Self::BigUint64 => "BigUint64Array",
            Self::Float16 => "Float16Array",
            Self::Float32 => "Float32Array",
            Self::Float64 => "Float64Array",
        }
    }

    /// Whether elements are `BigInt`s.
    #[must_use]
    pub const fn is_bigint(self) -> bool {
        matches!(self, Self::BigInt64 | Self::BigUint64)
    }

    /// Index into [`Self::ALL`].
    #[must_use]
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|k| *k == self).unwrap_or(0)
    }
}

/// A typed array's view onto its buffer.
#[derive(Debug, Clone)]
pub struct TypedArrayData {
    /// Element type.
    pub kind: TaKind,
    /// The buffer.
    pub buffer: Gc,
    /// Byte offset into the buffer.
    pub offset: usize,
    /// Element count, or `None` when tracking a resizable buffer's length.
    pub length: Option<usize>,
}

impl TypedArrayData {
    /// How many elements it has now that its buffer is `buffer`; `None` when that is detached or
    /// too short for the view.
    #[must_use]
    #[inline]
    pub fn length_in(&self, buffer: &BufferData) -> Option<usize> {
        let size = self.kind.size();
        // (Only then are the bytes here: those that are shared are elsewhere.)
        if let Some(length) = self.length
            && let Some(room) = buffer.bytes.len().checked_sub(self.offset)
            && length * size <= room
            && !buffer.detached
        {
            return Some(length);
        }
        self.other_length_in(buffer)
    }

    /// The same, for what [`Self::length_in`] does not know at once.
    #[inline(never)]
    fn other_length_in(&self, buffer: &BufferData) -> Option<usize> {
        if buffer.detached {
            return None;
        }
        let size = self.kind.size();
        let room = buffer.len().checked_sub(self.offset)?;
        match self.length {
            Some(length) if length * size <= room => Some(length),
            Some(_) => None,
            None => Some(room / size),
        }
    }
}

/// A `DataView`'s window onto its buffer.
#[derive(Debug, Clone)]
pub struct ViewData {
    /// The buffer.
    pub buffer: Gc,
    /// Byte offset.
    pub offset: usize,
    /// Byte length, or `None` when tracking a resizable buffer.
    pub length: Option<usize>,
}

/// A `RegExp` string iterator (`matchAll`).
#[derive(Debug, Clone)]
pub struct RegExpStringIteratorData {
    /// The regexp.
    pub regexp: Value,
    /// The string.
    pub string: JsStr,
    /// Global flag.
    pub global: bool,
    /// Unicode flag.
    pub unicode: bool,
    /// Finished.
    pub done: bool,
}

/// Exotic and internal object kinds.
#[derive(Debug)]
pub enum ObjectKind {
    /// An ordinary object.
    Ordinary,
    /// A host object: an ordinary object with an internal slot the embedder reads (a DOM
    /// wrapper's node id), see [`crate::Runtime::new_host_object`].
    Host {
        /// The embedder's class of the object.
        class: u32,
        /// The internal slot.
        data: u64,
    },
    /// An ordinary object for whose properties a function of the host decides what is stored
    /// (see [`crate::Runtime::new_guarded_object`]). It reads as any other. Its shapes start at
    /// [`shape::GUARDED_ROOT`].
    Guarded(Gc),
    /// A list of the host's objects, which may follow something that changes (see
    /// [`crate::Runtime::new_list`]).
    List(Box<crate::runtime::list::ListData>),
    /// An Array exotic object.
    Array {
        /// The `length`.
        length: u32,
        /// Whether `length` is writable.
        length_writable: bool,
    },
    /// A bytecode function.
    Function(crate::heap::CellBox<Closure>),
    /// A native function.
    Native(crate::heap::CellBox<NativeFunction>),
    /// A bound function.
    Bound(crate::heap::CellBox<BoundFunction>),
    /// An Error instance, with its captured stack trace.
    Error(Option<Box<crate::runtime::diagnostics::ErrorStack>>),
    /// A call, for `Error.prepareStackTrace`.
    CallSite(Box<crate::runtime::call_sites::CallSite>),
    /// A Boolean wrapper.
    Boolean(bool),
    /// A Number wrapper.
    Number(f64),
    /// A String wrapper.
    String(JsStr),
    /// A Symbol wrapper.
    Symbol(Atom),
    /// A `BigInt` wrapper.
    BigInt(crate::string::JsBigInt),
    /// A Date.
    Date(f64),
    /// A regular expression.
    RegExp(Box<crate::regexp::RegExpObject>),
    /// A Map.
    Map(Box<MapData>),
    /// A Set.
    Set(Box<MapData>),
    /// A `WeakMap` (keys are objects; entries are traced weakly).
    WeakMap(Box<MapData>),
    /// A `WeakSet`.
    WeakSet(Box<MapData>),
    /// A `WeakRef` (the target is traced weakly; undefined once collected).
    WeakRef(Box<Value>),
    /// A `FinalizationRegistry`.
    FinalizationRegistry(Box<RegistryData>),
    /// A `DisposableStack` or `AsyncDisposableStack`, or the resources of a scope (which no
    /// script sees).
    DisposableStack(Box<DisposableStack>),
    /// A Promise.
    Promise(crate::heap::CellBox<PromiseData>),
    /// A Proxy.
    Proxy(ProxyData),
    /// The global object of a context, which shows this object (see `runtime::context`).
    Context(Gc),
    /// A generator, async generator or async function coroutine.
    Generator(crate::heap::CellBox<GeneratorData>),
    /// An arguments object (mapped when `env` is set).
    Arguments {
        /// The function environment for mapped arguments.
        env: Option<Gc>,
        /// Environment slot for each mapped index.
        map: Box<Vec<Option<u32>>>,
    },
    /// An Array iterator.
    ArrayIterator {
        /// The iterated object (`None` when exhausted).
        target: Option<Gc>,
        /// Next index.
        index: u32,
        /// What to produce.
        kind: IterKind,
    },
    /// A Map or Set iterator.
    MapIterator {
        /// The map or set (`None` when exhausted).
        target: Option<Gc>,
        /// The sequence number of the next entry (see [`MapData::next_from`]).
        index: u64,
        /// What to produce.
        kind: IterKind,
    },
    /// A String iterator: the string (`None` when exhausted) and the next code unit index.
    StringIterator(Box<(Option<JsStr>, usize)>),
    /// A `RegExp` string iterator (`matchAll`).
    RegExpStringIterator(Box<RegExpStringIteratorData>),
    /// An async-from-sync iterator wrapper: the sync iterator and its `next` method.
    AsyncFromSyncIterator(Box<(Value, Value)>),
    /// An iterator helper (`Iterator.prototype.map`, ...) or an `Iterator.from` wrapper.
    IteratorHelper(Box<IteratorHelperData>),
    /// An `Intl` service object (or a `Segments` object or segment iterator).
    Intl(Box<crate::intl::IntlObject>),
    /// `for-in` state.
    ForIn(crate::heap::CellBox<ForInData>),
    /// A module namespace object.
    Namespace(Box<crate::module::NamespaceData>),
    /// An `ArrayBuffer` or `SharedArrayBuffer`.
    ArrayBuffer(Box<BufferData>),
    /// A typed array view.
    TypedArray(Box<TypedArrayData>),
    /// A `DataView`.
    DataView(Box<ViewData>),
}

/// An object.
#[derive(Debug)]
pub struct Object {
    /// `[[Prototype]]`
    pub proto: Option<Gc>,
    /// The hidden class, `[[Extensible]]` and the prototype flag in one word.
    meta: Meta,
    /// Named properties.
    pub props: Props,
    /// Indexed properties.
    pub elements: Elements,
    /// Exotic behavior and internal slots.
    pub kind: ObjectKind,
}

/// An object's hidden class (while its properties are shaped) and two flags, packed into one
/// word so the object cell stays small.
#[derive(Debug, Clone, Copy)]
struct Meta(u32);

const META_EXTENSIBLE: u32 = 1 << 31;
const META_PROTO: u32 = 1 << 30;
/// The object has private elements (named properties with the `PRIVATE` attribute).
const META_PRIVATE: u32 = 1 << 29;
const META_SHAPE: u32 = META_PRIVATE - 1;

impl Meta {
    const fn shape(self) -> ShapeId {
        self.0 & META_SHAPE
    }

    fn set_shape(&mut self, shape: ShapeId) {
        assert!(shape <= META_SHAPE, "too many hidden classes");
        self.0 = (self.0 & !META_SHAPE) | shape;
    }

    const fn is(self, flag: u32) -> bool {
        self.0 & flag != 0
    }

    const fn set(&mut self, flag: u32, on: bool) {
        if on {
            self.0 |= flag;
        } else {
            self.0 &= !flag;
        }
    }
}

/// A property found on an object.
#[derive(Debug, Clone)]
pub struct OwnProperty {
    /// The storage.
    pub slot: Slot,
    /// Attributes.
    pub attrs: Attrs,
}

impl Object {
    /// Every field that can own memory outside the cell space, for a realm image's capture:
    /// destructured exhaustively, so a new field must be considered there (`proto` is a cell
    /// handle and `meta` plain bits).
    pub(crate) const fn image_parts(&self) -> (&Props, &crate::heap::Elements, &ObjectKind) {
        let Self {
            proto: _,
            meta: _,
            props,
            elements,
            kind,
        } = self;
        (props, elements, kind)
    }

    /// Creates an object.
    #[must_use]
    pub const fn new(proto: Option<Gc>, kind: ObjectKind) -> Self {
        Self {
            proto,
            meta: Meta(META_EXTENSIBLE | shape::ROOT),
            props: Props::Shaped(crate::heap::SlotVec::EMPTY),
            elements: Elements::EMPTY,
            kind,
        }
    }

    /// The hidden class (meaningful while the properties are shaped).
    #[must_use]
    pub const fn shape_id(&self) -> ShapeId {
        self.meta.shape()
    }

    /// Sets the hidden class directly, for builtins that build an object's slots and shape in one
    /// step (the shape must describe exactly the slots the object holds).
    pub(crate) fn set_shape_id(&mut self, shape: ShapeId) {
        self.meta.set_shape(shape);
    }

    /// `[[Extensible]]`.
    #[must_use]
    pub const fn extensible(&self) -> bool {
        self.meta.is(META_EXTENSIBLE)
    }

    /// Sets `[[Extensible]]`.
    pub const fn set_extensible(&mut self, extensible: bool) {
        self.meta.set(META_EXTENSIBLE, extensible);
    }

    /// Whether the object is (or was) some object's prototype: layout changes start a new
    /// prototype epoch (see [`Shapes::bump_epoch`]).
    #[must_use]
    pub const fn is_proto(&self) -> bool {
        self.meta.is(META_PROTO)
    }

    /// Flags the object as used as a prototype.
    pub const fn set_is_proto(&mut self) {
        self.meta.set(META_PROTO, true);
    }

    /// Whether dropping the object frees anything (`malloc` memory or reference counts): an
    /// ordinary object or array with no element storage and shaped properties owns nothing.
    #[inline]
    #[must_use]
    pub const fn owns_memory(&self) -> bool {
        !(matches!(self.kind, ObjectKind::Ordinary | ObjectKind::Array { .. })
            && self.elements.is_unallocated()
            && matches!(self.props, Props::Shaped(_)))
    }

    /// Whether the object has private elements (named properties with the `PRIVATE` attribute).
    #[must_use]
    pub const fn has_private(&self) -> bool {
        self.meta.is(META_PRIVATE)
    }

    /// Records that the object has private elements.
    pub(crate) const fn set_has_private(&mut self) {
        self.meta.set(META_PRIVATE, true);
    }

    /// Whether the object is callable.
    #[must_use]
    pub const fn is_callable(&self) -> bool {
        match &self.kind {
            ObjectKind::Function(_) | ObjectKind::Native(_) | ObjectKind::Bound(_) => true,
            ObjectKind::Proxy(p) => p.callable,
            _ => false,
        }
    }

    /// The shape id, when in shaped mode.
    #[must_use]
    pub const fn shape(&self) -> Option<ShapeId> {
        match &self.props {
            Props::Shaped(_) => Some(self.meta.shape()),
            Props::Dict(_) => None,
        }
    }

    /// Whether it has room for named properties (or some already).
    pub(crate) const fn has_storage(&self) -> bool {
        match &self.props {
            Props::Shaped(slots) => slots.capacity() > 0,
            Props::Dict(_) => true,
        }
    }

    /// Reads a slot by index (shaped mode, for inline caches).
    #[must_use]
    pub fn slot_at(&self, i: u32) -> Option<Slot> {
        match &self.props {
            Props::Shaped(slots) => slots.get(i as usize),
            Props::Dict(_) => None,
        }
    }

    /// A data slot's value by index (shaped mode, for inline cache hits).
    #[inline]
    #[must_use]
    pub fn data_at(&self, i: u32) -> Option<Val> {
        match &self.props {
            Props::Shaped(slots) => slots.data(i as usize),
            Props::Dict(_) => None,
        }
    }

    /// A dictionary-mode data slot's value by index when its key is `key` (for inline cache
    /// hits).
    #[inline]
    #[must_use]
    pub fn dict_data_at(&self, i: u32, key: Atom) -> Option<Val> {
        match &self.props {
            Props::Dict(d) => match d.entries.get(i as usize) {
                Some(Some((k, Slot::Data(v), _))) if *k == key => Some(v.clone()),
                _ => None,
            },
            Props::Shaped(_) => None,
        }
    }

    /// A dictionary-mode entry by index when its key is `key` (for inline caches).
    pub fn dict_entry_mut(&mut self, i: u32, key: Atom) -> Option<(&mut Slot, &mut Attrs)> {
        match &mut self.props {
            Props::Dict(d) => match d.entries.get_mut(i as usize) {
                Some(Some((name, slot, attrs))) if *name == key => Some((slot, attrs)),
                _ => None,
            },
            Props::Shaped(_) => None,
        }
    }

    /// Appends a data slot and moves to `shape` (an inline-cached property addition).
    pub fn push_slot(&mut self, shape: ShapeId, v: Val) {
        if let Props::Shaped(slots) = &mut self.props {
            slots.push(crate::heap::PackedSlot::data(v));
            self.meta.set_shape(shape);
        }
    }

    /// Reads a dictionary-mode slot by index when its key is `key` (for inline caches).
    #[must_use]
    pub fn dict_slot_at(&self, i: u32, key: Atom) -> Option<Slot> {
        match &self.props {
            Props::Dict(d) => match d.entries.get(i as usize) {
                Some(Some((k, s, _))) if *k == key => Some(s.clone()),
                _ => None,
            },
            Props::Shaped(_) => None,
        }
    }

    /// Writes a data slot by index (shaped mode, for inline caches).
    pub fn set_slot_at(&mut self, i: u32, v: Val) {
        if let Props::Shaped(slots) = &mut self.props {
            slots.set(i as usize, crate::heap::PackedSlot::data(v));
        }
    }

    /// Finds an own named property.
    ///
    /// # Panics
    ///
    /// Panics if a shape entry has no slot (a broken invariant).
    #[must_use]
    pub fn get_named(&self, shapes: &Shapes, key: Atom) -> Option<(u32, OwnProperty)> {
        match &self.props {
            Props::Shaped(slots) => shapes.lookup(self.meta.shape(), key).map(|(i, attrs)| {
                (
                    i,
                    OwnProperty {
                        slot: slots.get(i as usize).expect("a slot per shape entry"),
                        attrs,
                    },
                )
            }),
            Props::Dict(d) => d.map.get(key).and_then(|i| {
                d.entries[i].as_ref().map(|(_, slot, attrs)| {
                    (
                        u32::try_from(i).unwrap_or(u32::MAX),
                        OwnProperty {
                            slot: slot.clone(),
                            attrs: *attrs,
                        },
                    )
                })
            }),
        }
    }

    /// An object without properties that is a dictionary from the start, with room for
    /// `properties`.
    pub(crate) fn new_dict(proto: Option<Gc>, properties: usize) -> Self {
        let mut o = Self::new(proto, ObjectKind::Ordinary);
        let d = Dict::with_capacity(properties);
        crate::heap::external::note(d.heap_bytes());
        o.props = Props::Dict(Box::new(d));
        o
    }

    fn make_dict(&mut self, shapes: &Shapes) {
        if let Props::Shaped(slots) = &mut self.props {
            let keys = shapes.keys(self.meta.shape());
            let mut d = Dict::default();
            for ((k, a), s) in keys.into_iter().zip(slots.take()) {
                d.push(k, s, a);
            }
            crate::heap::external::note(std::mem::size_of::<Dict>());
            self.props = Props::Dict(Box::new(d));
        }
    }

    /// Adds or replaces an own named property with the given storage and attributes. Adding a
    /// shaped property needs reserved slot capacity: call `Heap::put_named`, which reserves it.
    ///
    /// # Panics
    ///
    /// Panics for an accessor slot in shaped mode (pack it with `Heap::pack` and use
    /// `put_named_packed`).
    pub(crate) fn put_named(&mut self, shapes: &mut Shapes, key: Atom, slot: Slot, attrs: Attrs) {
        if let Props::Dict(_) = &self.props {
            self.put_dict(shapes, key, slot, attrs);
        } else {
            self.put_named_packed(shapes, key, crate::heap::PackedSlot::plain(&slot), attrs);
        }
    }

    /// [`Object::put_named_packed`] for a name the object is known not to have (the caller
    /// looked it up): adds the property without looking it up again. Adding a shaped property
    /// needs reserved slot capacity (see `Heap::put_new_named`).
    pub(crate) fn put_new_named_packed(
        &mut self,
        shapes: &mut Shapes,
        key: Atom,
        slot: crate::heap::PackedSlot,
        attrs: Attrs,
    ) {
        debug_assert!(self.get_named(shapes, key).is_none(), "an existing name");
        if self.meta.is(META_PROTO) {
            shapes.bump_epoch();
        }
        if let Props::Shaped(_) = &self.props
            && shapes.count(self.meta.shape()) >= 64
        {
            self.make_dict(shapes);
        }
        match &mut self.props {
            Props::Shaped(slots) => {
                self.meta
                    .set_shape(shapes.add(self.meta.shape(), key, attrs));
                slots.push(slot);
            }
            Props::Dict(d) => d.push(key, slot.unpack(), attrs),
        }
    }

    /// [`Object::put_named`] with the slot already packed (an accessor has its pair cell).
    pub(crate) fn put_named_packed(
        &mut self,
        shapes: &mut Shapes,
        key: Atom,
        slot: crate::heap::PackedSlot,
        attrs: Attrs,
    ) {
        match &mut self.props {
            Props::Shaped(slots) => {
                let shape = self.meta.shape();
                if let Some((i, old)) = shapes.lookup(shape, key) {
                    if old == attrs {
                        slots.set(i as usize, slot);
                        return;
                    }
                    if self.meta.is(META_PROTO) {
                        shapes.bump_epoch();
                    }
                    self.make_dict(shapes);
                    self.put_dict(shapes, key, slot.unpack(), attrs);
                    return;
                }
                if self.meta.is(META_PROTO) {
                    shapes.bump_epoch();
                }
                if shapes.count(shape) >= 64 {
                    self.make_dict(shapes);
                    self.put_dict(shapes, key, slot.unpack(), attrs);
                    return;
                }
                self.meta.set_shape(shapes.add(shape, key, attrs));
                slots.push(slot);
            }
            Props::Dict(_) => self.put_dict(shapes, key, slot.unpack(), attrs),
        }
    }

    fn put_dict(&mut self, shapes: &Shapes, key: Atom, slot: Slot, attrs: Attrs) {
        match &mut self.props {
            Props::Shaped(_) => unreachable!("put_dict on a shaped object"),
            Props::Dict(d) => {
                if let Some(i) = d.map.get(key)
                    && let Some(e) = d.entries[i].as_mut()
                {
                    if self.meta.is(META_PROTO) && e.2 != attrs {
                        shapes.bump_epoch();
                    }
                    e.1 = slot;
                    e.2 = attrs;
                    return;
                }
                if self.meta.is(META_PROTO) {
                    shapes.bump_epoch();
                }
                d.push(key, slot, attrs);
            }
        }
    }

    /// Number of own named properties.
    #[must_use]
    pub fn named_len(&self) -> usize {
        match &self.props {
            Props::Shaped(s) => s.len(),
            Props::Dict(d) => d.map.len(),
        }
    }

    /// Whether adding a named property needs a bigger slots cell first (see
    /// `Heap::reserve_slots`).
    #[must_use]
    pub const fn slots_full(&self) -> bool {
        match &self.props {
            Props::Shaped(s) => s.len() == s.capacity(),
            Props::Dict(_) => false,
        }
    }

    /// Releases most spare capacity of the element storage (survivors of a collection rarely
    /// keep growing; property slots are sized from the allocation site instead). An eighth of
    /// the length stays as room: an array still growing would otherwise reallocate on its next
    /// append after every collection, and each reallocation, counted as allocation, would bring
    /// the next collection forward.
    pub fn trim(&mut self) {
        if let Some(v) = self.elements.dense_mut() {
            let (len, cap) = (v.len(), v.capacity());
            if len == 0 {
                v.shrink_to_fit();
            } else if cap > len + len / 8 {
                v.shrink_to(len + len / 8);
            }
        }
    }

    /// Replaces the storage of an existing own named property, keeping its attributes.
    ///
    /// # Panics
    ///
    /// Panics for an accessor slot in shaped mode.
    pub fn replace_named(&mut self, shapes: &Shapes, key: Atom, slot: Slot) {
        let shape = self.meta.shape();
        match &mut self.props {
            Props::Shaped(slots) => {
                if let Some((i, _)) = shapes.lookup(shape, key) {
                    slots.set(i as usize, crate::heap::PackedSlot::plain(&slot));
                }
            }
            Props::Dict(d) => {
                if let Some(i) = d.map.get(key)
                    && let Some(e) = d.entries[i].as_mut()
                {
                    e.1 = slot;
                }
            }
        }
    }

    /// Removes an own named property; returns whether it existed.
    pub fn remove_named(&mut self, shapes: &Shapes, key: Atom) -> bool {
        if self.meta.is(META_PROTO) {
            shapes.bump_epoch();
        }
        if let Props::Shaped(slots) = &mut self.props {
            let shape = self.meta.shape();
            if shapes.lookup(shape, key).is_none() {
                return false;
            }
            // Deleting the most recently added property just steps back to the parent shape.
            if shapes.last_key(shape) == Some(key) {
                self.meta.set_shape(shapes.parent(shape));
                slots.pop();
                return true;
            }
            self.make_dict(shapes);
        }
        if let Props::Dict(d) = &mut self.props
            && let Some(i) = d.map.remove(key)
        {
            d.entries[i] = None;
            d.compact();
            return true;
        }
        false
    }

    /// Own named keys in insertion order (private elements are not property keys).
    #[must_use]
    pub fn named_keys(&self, shapes: &Shapes) -> Vec<(Atom, Attrs)> {
        let mut keys = match &self.props {
            Props::Shaped(_) => shapes.keys(self.meta.shape()),
            Props::Dict(d) => d
                .entries
                .iter()
                .flatten()
                .map(|(k, _, a)| (*k, *a))
                .collect(),
        };
        if self.has_private() {
            keys.retain(|&(_, a)| a & shape::PRIVATE == 0);
        }
        keys
    }

    /// Whether an own property is enumerable, or may be: one whose key is a symbol counts, and so
    /// does any with an index.
    #[must_use]
    pub fn has_enumerable(&self, shapes: &Shapes) -> bool {
        let has_elements = match self.elements.view() {
            ElemsRef::Dense(v) => !v.is_empty(),
            ElemsRef::Sparse(m) => !m.is_empty(),
        };
        let is_one = |attrs: Attrs| attrs & shape::ENUMERABLE != 0;
        has_elements
            || match &self.props {
                Props::Shaped(_) => shapes.any(self.meta.shape(), is_one),
                Props::Dict(d) => (d.entries.iter().flatten()).any(|&(_, _, attrs)| is_one(attrs)),
            }
    }

    /// The shape, if it says what the properties with a name are and all of them are enumerable.
    #[must_use]
    pub fn enumerable_shape(&self, shapes: &Shapes) -> Option<ShapeId> {
        let id = self.meta.shape();
        let is_not = |attrs: Attrs| attrs & shape::ENUMERABLE == 0;
        (matches!(self.props, Props::Shaped(_)) && !shapes.any(id, is_not)).then_some(id)
    }

    /// Whether the shape is still `id`.
    #[must_use]
    pub const fn is_shaped(&self, id: ShapeId) -> bool {
        matches!(self.props, Props::Shaped(_)) && self.meta.shape() == id
    }

    /// Own private element `name` (a private name's atom): its index, as for `get_named`, and
    /// the property.
    #[must_use]
    pub fn get_private(&self, shapes: &Shapes, name: Atom) -> Option<(u32, OwnProperty)> {
        if !self.has_private() {
            return None;
        }
        self.get_named(shapes, name)
            .filter(|(_, p)| p.attrs & shape::PRIVATE != 0)
    }

    /// Finds an own indexed property.
    #[must_use]
    pub fn get_element(&self, i: u32) -> Option<OwnProperty> {
        match self.elements.view() {
            ElemsRef::Dense(v) => v.get(i as usize).and_then(|e| {
                (!e.is_empty()).then_some(OwnProperty {
                    slot: Slot::Data(e),
                    attrs: WEC,
                })
            }),
            ElemsRef::Sparse(m) => m.get(&i).map(|(s, a)| OwnProperty {
                slot: s.clone(),
                attrs: *a,
            }),
        }
    }

    fn make_sparse(&mut self) {
        if let Some(v) = self.elements.dense_mut() {
            let mut m = BTreeMap::new();
            for (i, e) in std::mem::replace(v, DenseVec::EMPTY).iter().enumerate() {
                if !e.is_empty() {
                    m.insert(u32::try_from(i).unwrap_or(u32::MAX), (Slot::Data(e), WEC));
                }
            }
            crate::heap::external::note(m.len() * crate::heap::SPARSE_ENTRY);
            self.elements = Elements::sparse(Box::new(m));
        }
    }

    /// Adds or replaces an own indexed property.
    pub fn put_element(&mut self, i: u32, slot: Slot, attrs: Attrs) {
        if let Some(v) = self.elements.dense_mut() {
            if attrs == WEC
                && let Slot::Data(val) = &slot
            {
                let idx = i as usize;
                if idx < v.len() {
                    v.set(idx, val.clone());
                    return;
                }
                // Past the dense limit, the elements go sparse.
                if i - u32::try_from(v.len()).unwrap_or(u32::MAX) <= MAX_DENSE_GAP
                    && idx < DenseVec::MAX_LEN
                {
                    if idx > v.len() {
                        v.resize_holes(idx);
                    }
                    if v.try_push(val.clone()) {
                        return;
                    }
                }
            }
            self.make_sparse();
        }
        if let Some(m) = self.elements.sparse_mut()
            && m.insert(i, (slot, attrs)).is_none()
        {
            crate::heap::external::note(crate::heap::SPARSE_ENTRY);
        }
    }

    /// Fast path: writes an existing dense element or appends; returns false when not possible.
    /// Element slots in use (dense length or sparse entries), for heap accounting.
    #[must_use]
    pub fn element_slots(&self) -> usize {
        match self.elements.view() {
            ElemsRef::Dense(v) => v.len(),
            ElemsRef::Sparse(m) => m.len() * 4,
        }
    }

    pub fn try_put_dense(&mut self, i: u32, v: Val) -> bool {
        let extensible = self.meta.is(META_EXTENSIBLE);
        if let Some(vec) = self.elements.dense_mut() {
            let idx = i as usize;
            if vec.set_present(idx, v.clone()) {
                return true;
            }
            if idx < vec.len() {
                if extensible {
                    vec.set(idx, v);
                    return true;
                }
            } else if idx == vec.len() && extensible {
                return vec.try_push(v);
            }
        }
        false
    }

    /// Removes an own indexed property.
    pub fn remove_element(&mut self, i: u32) -> bool {
        match self.elements.view_mut() {
            ElemsMut::Dense(v) => {
                let idx = i as usize;
                if v.get(idx).is_some_and(|e| !e.is_empty()) {
                    v.set(idx, Val::EMPTY);
                    if idx + 1 == v.len() {
                        while v.last().is_some_and(|e| e.is_empty()) {
                            v.pop();
                        }
                    }
                    true
                } else {
                    false
                }
            }
            ElemsMut::Sparse(m) => m.remove(&i).is_some(),
        }
    }

    /// Own index keys in ascending order.
    #[must_use]
    pub fn element_keys(&self) -> Vec<u32> {
        match self.elements.view() {
            ElemsRef::Dense(v) if v.is_packed() => {
                (0..u32::try_from(v.len()).unwrap_or(0)).collect()
            }
            ElemsRef::Dense(v) => v
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.is_empty())
                .map(|(i, _)| u32::try_from(i).unwrap_or(u32::MAX))
                .collect(),
            ElemsRef::Sparse(m) => m.keys().copied().collect(),
        }
    }

    /// Makes all elements use explicit attribute storage (for freeze / seal / defineProperty).
    pub fn ensure_sparse(&mut self) {
        self.make_sparse();
    }

    /// Truncates elements at or above `len` (array length shrinking); returns the first index
    /// that could not be deleted (non-configurable), if any.
    pub fn truncate_elements(&mut self, len: u32) -> Option<u32> {
        match self.elements.view_mut() {
            ElemsMut::Dense(v) => {
                if (len as usize) < v.len() {
                    v.truncate(len as usize);
                }
            }
            ElemsMut::Sparse(m) => {
                let keys: Vec<u32> = m.range(len..).rev().map(|(k, _)| *k).collect();
                for k in keys {
                    if m.get(&k).is_some_and(|(_, a)| a & shape::CONFIGURABLE == 0) {
                        return Some(k);
                    }
                    m.remove(&k);
                }
            }
        }
        None
    }

    /// Dense element vector, if the elements are dense.
    #[must_use]
    pub const fn dense(&self) -> Option<&DenseVec> {
        match self.elements.view() {
            ElemsRef::Dense(v) => Some(v),
            ElemsRef::Sparse(_) => None,
        }
    }

    /// Whether the object has no elements. An object never given element storage (the
    /// intrinsic prototypes, typically) answers from one word; storage emptied but kept
    /// answers from the storage.
    #[inline]
    #[must_use]
    pub fn has_no_elements(&self) -> bool {
        self.elements.is_unallocated() || self.dense().is_some_and(DenseVec::is_empty)
    }

    /// Generic own property lookup for any key.
    #[must_use]
    pub fn get_own(&self, shapes: &Shapes, key: PropertyKey) -> Option<OwnProperty> {
        match key {
            PropertyKey::Index(i) => self.get_element(i),
            PropertyKey::Atom(a) => self.get_named(shapes, a).map(|(_, p)| p),
        }
    }
}

#[cfg(test)]
mod dict_index_tests {
    use super::{Atom, BTreeMap, DictIndex};

    #[test]
    fn matches_a_btree_map_through_inserts_and_removals() {
        // A deterministic mix of inserts, overwrites and removals over keys that collide in
        // small tables, checked against a BTreeMap after every step.
        let mut index = DictIndex::default();
        let mut model = BTreeMap::new();
        let mut x = 0x2545_f491_u32;
        for step in 0..20_000_usize {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let key = Atom(x % 97 * 64);
            if x.is_multiple_of(3) {
                assert_eq!(index.remove(key), model.remove(&key), "step {step}");
            } else {
                index.insert(key, step);
                model.insert(key, step);
            }
            assert_eq!(index.len(), model.len());
            if step % 97 == 0 {
                for k in 0..97 {
                    let key = Atom(k * 64);
                    assert_eq!(index.get(key), model.get(&key).copied(), "step {step}");
                }
            }
        }
        index.clear();
        assert_eq!(index.len(), 0);
        assert_eq!(index.get(Atom(0)), None);
    }
}
