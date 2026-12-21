//! Values, handles and completion types.

use std::rc::Rc;

use crate::bigint::BigInt;
use crate::string::JsStr;

/// A handle to a garbage-collected heap cell (object or environment).
///
/// The cell's 32-bit address in the heap (region and granule, never zero), so `Option<Gc>` takes
/// four bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Gc(pub(crate) std::num::NonZeroU32);

impl Gc {
    /// The handle of cell `index`.
    #[must_use]
    pub(crate) const fn new(index: u32) -> Self {
        match std::num::NonZeroU32::new(index.wrapping_add(1)) {
            Some(n) => Self(n),
            None => Self(std::num::NonZeroU32::MAX),
        }
    }

    /// A handle from its raw (non-zero) bits.
    #[must_use]
    pub(crate) const fn from_raw(raw: u32) -> Self {
        match std::num::NonZeroU32::new(raw) {
            Some(n) => Self(n),
            None => Self(std::num::NonZeroU32::MAX),
        }
    }

    /// The raw bits: the cell's address in the heap (see `heap::space`).
    #[must_use]
    pub(crate) const fn raw(self) -> u32 {
        self.0.get()
    }

    /// The cell's identity (stable for the cell's lifetime; `Gc::new` of it gives the handle
    /// back).
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0.get() - 1
    }
}

/// An interned property name or symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Atom(pub(crate) u32);

/// A symbol value (its atom).
pub type Sym = Atom;

/// An ECMAScript language value.
///
/// The discriminant is a full word so moves of a value are two word copies (a byte-sized tag
/// next to sub-word payloads made the compiler copy values piecewise).
#[derive(Clone, Debug, Default)]
#[repr(u64)]
pub enum Value {
    /// `undefined`
    #[default]
    Undefined,
    /// `null`
    Null,
    /// A boolean.
    Bool(bool),
    /// A number.
    Number(f64),
    /// A string.
    String(JsStr),
    /// A symbol.
    Symbol(Sym),
    /// A `BigInt`.
    BigInt(Rc<BigInt>),
    /// An object.
    Object(Gc),
    /// Internal marker for uninitialized bindings (TDZ) and array holes. Never observable.
    Empty,
}

impl Value {
    /// Whether the value is `undefined`.
    #[must_use]
    pub const fn is_undefined(&self) -> bool {
        matches!(self, Self::Undefined)
    }

    /// Whether this is the internal TDZ / hole marker.
    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Whether the value is `null` or `undefined`.
    #[must_use]
    pub const fn is_nullish(&self) -> bool {
        matches!(self, Self::Undefined | Self::Null)
    }

    /// The object handle, if this is an object.
    #[must_use]
    pub const fn as_object(&self) -> Option<Gc> {
        match self {
            Self::Object(g) => Some(*g),
            _ => None,
        }
    }

    /// Whether this is an object.
    #[must_use]
    pub const fn is_object(&self) -> bool {
        matches!(self, Self::Object(_))
    }

    /// Creates a string value.
    #[must_use]
    pub fn str(s: &str) -> Self {
        Self::String(JsStr::from(s))
    }

    /// `ToBoolean`.
    #[must_use]
    pub fn truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null | Self::Empty => false,
            Self::Bool(b) => *b,
            Self::Number(n) => !(*n == 0.0 || n.is_nan()),
            Self::String(s) => !s.is_empty(),
            Self::Symbol(_) | Self::Object(_) => true,
            Self::BigInt(b) => !b.is_zero(),
        }
    }

    /// `SameValue`.
    #[must_use]
    pub fn same_value(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => {
                if a.is_nan() && b.is_nan() {
                    return true;
                }
                a.to_bits() == b.to_bits()
            }
            _ => self.strict_equals(other),
        }
    }

    /// `SameValueZero`.
    #[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
    #[must_use]
    pub fn same_value_zero(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => (a.is_nan() && b.is_nan()) || a == b,
            _ => self.strict_equals(other),
        }
    }

    /// `IsStrictlyEqual`.
    #[must_use]
    pub fn strict_equals(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined)
            | (Self::Null, Self::Null)
            | (Self::Empty, Self::Empty) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            #[allow(clippy::float_cmp)]
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Symbol(a), Self::Symbol(b)) => a == b,
            (Self::BigInt(a), Self::BigInt(b)) => a == b,
            (Self::Object(a), Self::Object(b)) => a == b,
            _ => false,
        }
    }
}

impl From<f64> for Value {
    fn from(n: f64) -> Self {
        Self::Number(n)
    }
}

impl From<i32> for Value {
    fn from(n: i32) -> Self {
        Self::Number(f64::from(n))
    }
}

impl From<u32> for Value {
    fn from(n: u32) -> Self {
        Self::Number(f64::from(n))
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

impl From<JsStr> for Value {
    fn from(s: JsStr) -> Self {
        Self::String(s)
    }
}

impl From<Gc> for Value {
    fn from(g: Gc) -> Self {
        Self::Object(g)
    }
}

/// A property key: an array index or an interned string / symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PropertyKey {
    /// An array index (`0 ..= 2^32 - 2`).
    Index(u32),
    /// A string or symbol.
    Atom(Atom),
}

impl From<Atom> for PropertyKey {
    fn from(a: Atom) -> Self {
        Self::Atom(a)
    }
}

/// Why execution stopped without a catchable exception.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Termination {
    /// The CPU step budget ran out.
    StepLimit,
    /// The heap limit was exceeded.
    HeapLimit,
    /// The host requested an interrupt.
    Interrupted,
}

/// An abrupt completion: a thrown value or a termination.
#[derive(Clone, Debug)]
pub enum Throw {
    /// A JavaScript exception.
    Value(Value),
    /// An uncatchable termination.
    Terminate(Termination),
}

/// The result of an operation that may throw.
pub type JsResult<T> = Result<T, Throw>;

/// The compact (NaN-boxed) form of a [`Value`] that registers, environment slots, property
/// slots and dense elements store: eight bytes instead of sixteen.
///
/// Numbers are stored as their IEEE bits (every NaN as the canonical quiet NaN); everything
/// else lives in the negative quiet-NaN space with a 16-bit tag:
///
/// | top 16 bits | payload |
/// | --- | --- |
/// | `0xFFF9` | `undefined` 0, `null` 1, `false` 2, `true` 3, empty (TDZ / hole) 4 |
/// | `0xFFFA` | object: the cell handle |
/// | `0xFFFB` | symbol: the atom |
/// | `0xFFFC` | string: an `Rc` pointer owning one strong count |
/// | `0xFFFD` | `BigInt`: an `Rc` pointer owning one strong count |
///
/// Invariant: a value with a pointer tag owns exactly one strong count of its `Rc`, given
/// back by `Drop` and duplicated by `Clone`; pointers fit in 48 bits (checked when boxing).
#[repr(transparent)]
pub struct Val(u64);

const TAG_SHIFT: u32 = 48;
const TAG_IMM: u64 = 0xFFF9 << TAG_SHIFT;
const TAG_OBJECT: u64 = 0xFFFA << TAG_SHIFT;
const TAG_SYMBOL: u64 = 0xFFFB << TAG_SHIFT;
const TAG_STRING: u64 = 0xFFFC << TAG_SHIFT;
const TAG_BIGINT: u64 = 0xFFFD << TAG_SHIFT;
const TAG_MASK: u64 = 0xFFFF << TAG_SHIFT;
const PAYLOAD: u64 = (1 << TAG_SHIFT) - 1;
const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;

impl Val {
    /// `undefined`.
    pub const UNDEFINED: Self = Self(TAG_IMM);
    /// `null`.
    pub const NULL: Self = Self(TAG_IMM | 1);
    /// `false`.
    pub const FALSE: Self = Self(TAG_IMM | 2);
    /// `true`.
    pub const TRUE: Self = Self(TAG_IMM | 3);
    /// The TDZ / hole marker ([`Value::Empty`]).
    pub const EMPTY: Self = Self(TAG_IMM | 4);

    /// A number.
    #[inline]
    #[must_use]
    pub const fn number(n: f64) -> Self {
        if n.is_nan() {
            Self(CANONICAL_NAN)
        } else {
            Self(n.to_bits())
        }
    }

    /// A boolean.
    #[inline]
    #[must_use]
    pub const fn bool(b: bool) -> Self {
        if b { Self::TRUE } else { Self::FALSE }
    }

    /// An object.
    #[inline]
    #[must_use]
    pub const fn object(g: Gc) -> Self {
        Self(TAG_OBJECT | g.0.get() as u64)
    }

    /// A string.
    #[must_use]
    pub fn string(s: JsStr) -> Self {
        Self(TAG_STRING | pointer_bits(s.into_raw()))
    }

    /// The raw bits (identity comparisons for objects, symbols and immediates).
    #[inline]
    #[must_use]
    pub const fn bits(&self) -> u64 {
        self.0
    }

    /// Whether this is a number.
    #[inline]
    #[must_use]
    pub const fn is_number(&self) -> bool {
        self.0 < TAG_IMM
    }

    /// The number, if this is one.
    #[inline]
    #[must_use]
    pub const fn as_number(&self) -> Option<f64> {
        if self.0 < TAG_IMM {
            Some(f64::from_bits(self.0))
        } else {
            None
        }
    }

    /// The object handle, if this is an object.
    #[inline]
    #[must_use]
    pub const fn as_object(&self) -> Option<Gc> {
        if self.0 & TAG_MASK == TAG_OBJECT {
            #[allow(clippy::cast_possible_truncation)] // Object payloads are 32-bit handles.
            match std::num::NonZeroU32::new(self.0 as u32) {
                Some(n) => Some(Gc(n)),
                None => None,
            }
        } else {
            None
        }
    }

    /// Whether this is a string.
    #[inline]
    #[must_use]
    pub const fn is_string(&self) -> bool {
        self.0 & TAG_MASK == TAG_STRING
    }

    /// Borrows the string, if this is one.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> Option<StrRef<'_>> {
        if self.is_string() {
            // SAFETY: a string-tagged value owns a strong count of the pointer it carries (type
            // invariant); the borrowed handle is never dropped (`ManuallyDrop`) and cannot outlive
            // `self`, so that count keeps the string alive for the borrow.
            let s = unsafe { JsStr::from_raw(self.ptr()) };
            Some(StrRef(
                std::mem::ManuallyDrop::new(s),
                std::marker::PhantomData,
            ))
        } else {
            None
        }
    }

    /// Whether this is `undefined`.
    #[inline]
    #[must_use]
    pub const fn is_undefined(&self) -> bool {
        self.0 == TAG_IMM
    }

    /// Whether this is `null` or `undefined`.
    #[inline]
    #[must_use]
    pub const fn is_nullish(&self) -> bool {
        self.0 == TAG_IMM || self.0 == TAG_IMM | 1
    }

    /// Whether this is the TDZ / hole marker.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0 == TAG_IMM | 4
    }

    /// `ToBoolean`.
    #[inline]
    #[must_use]
    pub fn truthy(&self) -> bool {
        if let Some(n) = self.as_number() {
            return !(n == 0.0 || n.is_nan());
        }
        match self.0 & TAG_MASK {
            TAG_IMM => self.0 == TAG_IMM | 3,
            TAG_STRING => self.as_str().is_some_and(|s| !s.is_empty()),
            TAG_BIGINT => self.get().truthy(),
            _ => true,
        }
    }

    /// `IsStrictlyEqual`.
    #[inline]
    #[must_use]
    pub fn strict_equals(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (self.as_number(), other.as_number()) {
            #[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
            return a == b;
        }
        if self.0 == other.0 {
            return true;
        }
        let tag = self.0 & TAG_MASK;
        if tag != other.0 & TAG_MASK {
            return false;
        }
        match tag {
            TAG_STRING | TAG_BIGINT => self.get().strict_equals(&other.get()),
            _ => false,
        }
    }

    /// `IsLooselyEqual` when it needs no conversion: both nullish, one nullish, two
    /// numbers, or two values of the same non-numeric type; `None` otherwise.
    #[inline]
    #[must_use]
    pub fn loose_equals_fast(&self, other: &Self) -> Option<bool> {
        if let (Some(a), Some(b)) = (self.as_number(), other.as_number()) {
            #[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
            return Some(a == b);
        }
        let (an, bn) = (self.is_nullish(), other.is_nullish());
        if an || bn {
            return Some(an && bn);
        }
        let tag = self.0 & TAG_MASK;
        if self.0 >= TAG_IMM && tag == other.0 & TAG_MASK {
            return Some(self.strict_equals(other));
        }
        None
    }

    /// The value (cloning a string or `BigInt` handle).
    #[inline]
    #[must_use]
    pub fn get(&self) -> Value {
        if self.0 < TAG_IMM {
            return Value::Number(f64::from_bits(self.0));
        }
        self.clone().into_value()
    }

    /// Converts into the value, moving a string or `BigInt` handle.
    #[must_use]
    pub fn into_value(self) -> Value {
        let bits = self.0;
        if bits < TAG_IMM {
            return Value::Number(f64::from_bits(bits));
        }
        let this = std::mem::ManuallyDrop::new(self);
        match bits & TAG_MASK {
            TAG_IMM => match bits & PAYLOAD {
                0 => Value::Undefined,
                1 => Value::Null,
                2 => Value::Bool(false),
                3 => Value::Bool(true),
                _ => Value::Empty,
            },
            TAG_OBJECT => this.as_object().map_or(Value::Undefined, Value::Object),
            #[allow(clippy::cast_possible_truncation)] // Symbol payloads are 32-bit atoms.
            TAG_SYMBOL => Value::Symbol(Atom(bits as u32)),
            // SAFETY: the value owned one strong count (type invariant) and is not dropped
            // (`ManuallyDrop`), so the count moves into the returned handle.
            TAG_STRING => Value::String(unsafe { JsStr::from_raw(this.ptr()) }),
            // SAFETY: as above, for an `Rc<BigInt>` pointer.
            _ => Value::BigInt(unsafe { Rc::from_raw(this.ptr().cast::<BigInt>()) }),
        }
    }

    #[inline]
    const fn ptr(&self) -> *const () {
        (self.0 & PAYLOAD) as usize as *const ()
    }

    const fn has_pointer(&self) -> bool {
        self.0 >= TAG_STRING
    }
}

/// The address bits of a heap pointer, which must fit in the 48-bit payload.
fn pointer_bits(p: *const ()) -> u64 {
    let bits = p as usize as u64;
    assert!(
        bits & !PAYLOAD == 0,
        "heap pointer outside the 48-bit range"
    );
    bits
}

impl Clone for Val {
    #[inline]
    fn clone(&self) -> Self {
        if self.has_pointer() {
            if self.is_string() {
                // SAFETY: `self` owns a count of this string (type invariant); the copy owns
                // the count added here.
                unsafe { JsStr::increment_raw(self.ptr()) };
            } else {
                // SAFETY: as above, for an `Rc<BigInt>` pointer.
                unsafe { Rc::increment_strong_count(self.ptr().cast::<BigInt>()) };
            }
        }
        Self(self.0)
    }
}

impl Drop for Val {
    #[inline]
    fn drop(&mut self) {
        if self.has_pointer() {
            drop(std::mem::replace(self, Self::UNDEFINED).into_value());
        }
    }
}

impl Default for Val {
    fn default() -> Self {
        Self::UNDEFINED
    }
}

impl std::fmt::Debug for Val {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(f)
    }
}

impl From<Value> for Val {
    #[inline]
    fn from(v: Value) -> Self {
        match v {
            Value::Number(n) => Self::number(n),
            Value::Undefined => Self::UNDEFINED,
            Value::Null => Self::NULL,
            Value::Bool(b) => Self::bool(b),
            Value::Object(g) => Self::object(g),
            Value::Symbol(a) => Self(TAG_SYMBOL | u64::from(a.0)),
            Value::String(s) => Self::string(s),
            Value::BigInt(b) => Self(TAG_BIGINT | pointer_bits(Rc::into_raw(b).cast())),
            Value::Empty => Self::EMPTY,
        }
    }
}

impl From<&Value> for Val {
    #[inline]
    fn from(v: &Value) -> Self {
        match v {
            Value::Number(n) => Self::number(*n),
            Value::Object(g) => Self::object(*g),
            _ => Self::from(v.clone()),
        }
    }
}

impl From<Val> for Value {
    #[inline]
    fn from(v: Val) -> Self {
        v.into_value()
    }
}

/// A borrowed string inside a [`Val`].
pub struct StrRef<'a>(
    std::mem::ManuallyDrop<JsStr>,
    std::marker::PhantomData<&'a Val>,
);

impl std::ops::Deref for StrRef<'_> {
    type Target = JsStr;
    fn deref(&self) -> &JsStr {
        &self.0
    }
}

#[cfg(test)]
mod val_tests {
    use super::{Gc, Val, Value};
    use crate::string::JsStr;

    #[test]
    fn round_trips() {
        for v in [
            Value::Undefined,
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Empty,
            Value::Number(-0.0),
            Value::Number(f64::NEG_INFINITY),
            Value::Number(1.5),
            Value::Object(Gc::new(7)),
            Value::Symbol(super::Atom(9)),
            Value::str("hello"),
        ] {
            let back = Val::from(v.clone()).into_value();
            assert!(back.same_value(&v), "{v:?} -> {back:?}");
        }
        let nan = Val::number(f64::from_bits(0xFFFF_0000_0000_0001));
        assert!(matches!(nan.get(), Value::Number(n) if n.is_nan()));
        let v = Val::string(JsStr::from("abc"));
        let w = v.clone();
        drop(v);
        assert_eq!(
            w.as_str().map(|s| s.to_rust_string()),
            Some("abc".to_string())
        );
        assert!(w.strict_equals(&Val::string(JsStr::from("abc"))));
        assert_eq!(std::mem::size_of::<Val>(), 8);
    }
}
