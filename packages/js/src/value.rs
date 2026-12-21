//! Values, handles and completion types.

use std::rc::Rc;

use crate::bigint::BigInt;
use crate::string::JsStr;

/// A handle to a garbage-collected heap cell (object or environment).
///
/// Stored as the cell index + 1 so `Option<Gc>` takes four bytes.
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

    /// The cell index (stable for the cell's lifetime).
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0.get() - 1
    }

    /// The cell index as a `usize`.
    #[must_use]
    pub(crate) const fn idx(self) -> usize {
        (self.0.get() - 1) as usize
    }
}

/// An interned property name or symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Atom(pub(crate) u32);

/// A symbol value (its atom).
pub type Sym = Atom;

/// An ECMAScript language value.
#[derive(Clone, Debug, Default)]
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
