//! Values, handles and completion types.

use crate::string::{JsBigInt, JsStr};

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
    BigInt(JsBigInt),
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

    /// The heap cell this value refers to (objects, strings and `BigInt`s), if any.
    #[must_use]
    pub const fn as_cell(&self) -> Option<Gc> {
        match self {
            Self::Object(g) | Self::String(JsStr(g)) | Self::BigInt(JsBigInt(g)) => Some(*g),
            _ => None,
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

impl From<JsBigInt> for Value {
    fn from(b: JsBigInt) -> Self {
        Self::BigInt(b)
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
/// | `0xFFFC` | string: the cell handle |
/// | `0xFFFD` | `BigInt`: the cell handle |
///
/// Every payload is plain data (strings and `BigInt`s are heap cells like objects), so copying
/// a value is copying eight bytes.
#[derive(Clone, PartialEq, Eq)]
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
/// The first of the four compact codes of the immediates (handles stay below it).
const COMPACT_IMM: u32 = (1 << 30) - 4;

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
    #[inline]
    #[must_use]
    pub const fn string(s: JsStr) -> Self {
        Self(TAG_STRING | s.0.0.get() as u64)
    }

    /// The value with raw bits `bits` (as [`Val::bits`] returned them).
    #[inline]
    #[must_use]
    pub(crate) const fn from_bits(bits: u64) -> Self {
        Self(bits)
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

    /// `typeof` as an index into `TYPEOF_NAMES` (undefined, object, boolean, number, string,
    /// symbol, bigint, function), except for objects, which need the heap (`None`).
    #[inline]
    #[must_use]
    pub const fn typeof_index(&self) -> Option<u8> {
        let b = self.0;
        if b < TAG_IMM {
            return Some(3);
        }
        Some(match b & TAG_MASK {
            TAG_IMM => match b & 7 {
                1 => 1,
                2 | 3 => 2,
                // `undefined`, and the hole marker as `undefined`.
                _ => 0,
            },
            TAG_STRING => 4,
            TAG_SYMBOL => 5,
            TAG_BIGINT => 6,
            TAG_OBJECT => return None,
            // NaN-boxed doubles above the tags (none are made: NaN is canonical).
            _ => 3,
        })
    }

    /// The symbol (or private name), if this is one.
    #[inline]
    #[must_use]
    pub const fn as_symbol(&self) -> Option<Atom> {
        if self.0 & TAG_MASK == TAG_SYMBOL {
            #[allow(clippy::cast_possible_truncation)] // Symbol payloads are 32-bit atoms.
            Some(Atom(self.0 as u32))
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

    /// The string, if this is one.
    #[inline]
    #[must_use]
    pub const fn as_str(&self) -> Option<JsStr> {
        if self.is_string() {
            match self.cell() {
                Some(g) => Some(JsStr(g)),
                None => None,
            }
        } else {
            None
        }
    }

    /// The heap cell this value refers to (objects, strings and `BigInt`s), if any.
    #[inline]
    #[must_use]
    pub const fn as_cell(&self) -> Option<Gc> {
        let tag = self.0 & TAG_MASK;
        if tag == TAG_OBJECT || tag == TAG_STRING || tag == TAG_BIGINT {
            self.cell()
        } else {
            None
        }
    }

    #[inline]
    const fn cell(&self) -> Option<Gc> {
        #[allow(clippy::cast_possible_truncation)] // Cell payloads are 32-bit handles.
        match std::num::NonZeroU32::new(self.0 as u32) {
            Some(n) => Some(Gc(n)),
            None => None,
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

    /// The value's 4-byte compact element code, if it has one (see [`Val::from_compact`]):
    /// a 31-bit integer, a hole, an object or string handle under `2^30 - 4`, or one of the
    /// four immediates. Other doubles (fractions, -0, NaN, large integers), symbols and
    /// `BigInt`s have none.
    #[inline]
    #[must_use]
    pub(crate) const fn to_compact(&self) -> Option<u32> {
        let b = self.0;
        if b < TAG_IMM {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let i = f64::from_bits(b) as i32;
            #[allow(clippy::cast_sign_loss)]
            let c = ((i as u32) << 1) | 1;
            // The code keeps `i` (31 bits), and `i` is the number exactly (not -0).
            #[allow(clippy::cast_possible_wrap)]
            return if (c as i32) >> 1 == i && (i as f64).to_bits() == b {
                Some(c)
            } else {
                None
            };
        }
        #[allow(clippy::cast_possible_truncation)] // Compared against 30-bit bounds first.
        let p = (b & PAYLOAD) as u32;
        let small = b & PAYLOAD < COMPACT_IMM as u64;
        match b & TAG_MASK {
            TAG_OBJECT if small => Some(p << 2),
            TAG_STRING if small => Some((p << 2) | 2),
            TAG_IMM if p < 4 => Some((COMPACT_IMM + p) << 2),
            TAG_IMM if p == 4 => Some(0),
            _ => None,
        }
    }

    /// The value of compact element code `c` (from [`Val::to_compact`]): low bit 1 a 31-bit
    /// integer; `..10` a string handle; `..00` an object handle, with 0 the hole and the four
    /// codes from `2^30 - 4` the immediates `undefined`, `null`, `false` and `true`.
    #[inline]
    #[must_use]
    pub(crate) const fn from_compact(c: u32) -> Self {
        if c & 1 != 0 {
            #[allow(clippy::cast_possible_wrap)]
            return Self(((c as i32 >> 1) as f64).to_bits());
        }
        let p = c >> 2;
        if c & 2 != 0 {
            Self(TAG_STRING | p as u64)
        } else if p.wrapping_sub(1) < COMPACT_IMM - 1 {
            Self(TAG_OBJECT | p as u64)
        } else if p == 0 {
            Self::EMPTY
        } else {
            Self(TAG_IMM | (p - COMPACT_IMM) as u64)
        }
    }

    /// The heap cell compact element code `c` refers to (an object or a string), if any.
    #[inline]
    #[must_use]
    pub(crate) const fn compact_cell(c: u32) -> Option<Gc> {
        let p = c >> 2;
        if c & 1 == 0 && (c & 2 != 0 || p.wrapping_sub(1) < COMPACT_IMM - 1) {
            Some(Gc::from_raw(p))
        } else {
            None
        }
    }

    /// `ToBoolean` when it needs no heap access (everything but strings and `BigInt`s).
    #[inline]
    #[must_use]
    pub fn truthy_fast(&self) -> Option<bool> {
        if let Some(n) = self.as_number() {
            return Some(!(n == 0.0 || n.is_nan()));
        }
        match self.0 & TAG_MASK {
            TAG_IMM => Some(self.0 == TAG_IMM | 3),
            TAG_STRING | TAG_BIGINT => None,
            _ => Some(true),
        }
    }

    /// `IsStrictlyEqual` when it needs no heap access: `None` for two strings or two
    /// `BigInt`s with different handles.
    #[inline]
    #[must_use]
    pub fn strict_equals_fast(&self, other: &Self) -> Option<bool> {
        if let (Some(a), Some(b)) = (self.as_number(), other.as_number()) {
            #[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
            return Some(a == b);
        }
        if self.0 == other.0 {
            return Some(true);
        }
        let tag = self.0 & TAG_MASK;
        if tag != other.0 & TAG_MASK {
            return Some(false);
        }
        match tag {
            TAG_STRING | TAG_BIGINT => None,
            _ => Some(false),
        }
    }

    /// `IsLooselyEqual` when it needs neither conversion nor heap access: both nullish, one
    /// nullish, two numbers, or two values of the same non-numeric type that compare by
    /// identity; `None` otherwise.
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
            return self.strict_equals_fast(other);
        }
        None
    }

    /// The value.
    #[inline]
    #[must_use]
    pub fn get(&self) -> Value {
        self.clone().into_value()
    }

    /// Converts into the value.
    #[must_use]
    pub fn into_value(self) -> Value {
        let bits = self.0;
        if bits < TAG_IMM {
            return Value::Number(f64::from_bits(bits));
        }
        let this = self;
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
            TAG_STRING => this
                .cell()
                .map_or(Value::Undefined, |g| Value::String(JsStr(g))),
            _ => this
                .cell()
                .map_or(Value::Undefined, |g| Value::BigInt(JsBigInt(g))),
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
            Value::BigInt(b) => Self(TAG_BIGINT | u64::from(b.0.0.get())),
            Value::Empty => Self::EMPTY,
        }
    }
}

impl From<&Value> for Val {
    #[inline]
    fn from(v: &Value) -> Self {
        Self::from(v.clone())
    }
}

impl From<Val> for Value {
    #[inline]
    fn from(v: Val) -> Self {
        v.into_value()
    }
}

#[cfg(test)]
mod val_tests {
    use super::{Gc, Val, Value};
    use crate::string::{JsBigInt, JsStr};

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
            Value::String(JsStr(Gc::new(11))),
            Value::BigInt(JsBigInt(Gc::new(13))),
        ] {
            let back = Val::from(v.clone()).into_value();
            assert_eq!(format!("{back:?}"), format!("{v:?}"));
            assert_eq!(Val::from(back).as_cell(), Val::from(v).as_cell());
        }
        let nan = Val::number(f64::from_bits(0xFFFF_0000_0000_0001));
        assert!(matches!(nan.get(), Value::Number(n) if n.is_nan()));
        assert_eq!(
            Val::string(JsStr(Gc::new(3))).as_str().map(|s| s.0),
            Some(Gc::new(3))
        );
        assert_eq!(std::mem::size_of::<Val>(), 8);
    }
}
