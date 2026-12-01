//! The TOML value model.

// simulation-safe: HashMap is only a conversion source; entries land in a sorted table.
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::Hash;
use std::ops;

use crate::Datetime;
use crate::write::{write_float, write_key, write_string};

/// A table: keys in sorted order.
pub type Table = BTreeMap<String, Value>;

/// An array of values.
pub type Array = Vec<Value>;

/// Any TOML value.
#[derive(PartialEq, Clone, Debug)]
pub enum Value {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Datetime(Datetime),
    Array(Array),
    Table(Table),
}

impl Value {
    /// The value at a table key or array index, if this is a table or array that has it.
    pub fn get<I: Index>(&self, index: I) -> Option<&Self> {
        index.index(self)
    }

    /// Mutable [`Value::get`].
    pub fn get_mut<I: Index>(&mut self, index: I) -> Option<&mut Self> {
        index.index_mut(self)
    }

    #[must_use]
    pub const fn as_integer(&self) -> Option<i64> {
        match *self {
            Self::Integer(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_integer(&self) -> bool {
        self.as_integer().is_some()
    }

    #[must_use]
    pub const fn as_float(&self) -> Option<f64> {
        match *self {
            Self::Float(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_float(&self) -> bool {
        self.as_float().is_some()
    }

    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match *self {
            Self::Boolean(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_bool(&self) -> bool {
        self.as_bool().is_some()
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_str(&self) -> bool {
        self.as_str().is_some()
    }

    #[must_use]
    pub const fn as_datetime(&self) -> Option<&Datetime> {
        match self {
            Self::Datetime(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_datetime(&self) -> bool {
        self.as_datetime().is_some()
    }

    #[must_use]
    pub const fn as_array(&self) -> Option<&Array> {
        match self {
            Self::Array(value) => Some(value),
            _ => None,
        }
    }

    pub const fn as_array_mut(&mut self) -> Option<&mut Array> {
        match self {
            Self::Array(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_array(&self) -> bool {
        self.as_array().is_some()
    }

    #[must_use]
    pub const fn as_table(&self) -> Option<&Table> {
        match self {
            Self::Table(value) => Some(value),
            _ => None,
        }
    }

    pub const fn as_table_mut(&mut self) -> Option<&mut Table> {
        match self {
            Self::Table(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_table(&self) -> bool {
        self.as_table().is_some()
    }

    /// Whether both values are the same kind (both strings, both tables, ...).
    #[must_use]
    pub fn same_type(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    /// The kind's name: `string`, `integer`, `float`, `boolean`, `datetime`, `array` or `table`.
    #[must_use]
    pub const fn type_str(&self) -> &'static str {
        match self {
            Self::String(..) => "string",
            Self::Integer(..) => "integer",
            Self::Float(..) => "float",
            Self::Boolean(..) => "boolean",
            Self::Datetime(..) => "datetime",
            Self::Array(..) => "array",
            Self::Table(..) => "table",
        }
    }
}

/// Spells the value inline, as it would appear after `key = `.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        write_inline(&mut out, self);
        f.write_str(&out)
    }
}

pub(crate) fn write_inline(out: &mut String, value: &Value) {
    match value {
        Value::String(text) => write_string(out, text),
        Value::Integer(number) => out.push_str(&number.to_string()),
        // A NaN's sign is rarely intended; `-nan` would surprise readers.
        Value::Float(number) => write_float(
            out,
            if number.is_nan() {
                number.abs()
            } else {
                *number
            },
        ),
        Value::Boolean(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Datetime(datetime) => out.push_str(&datetime.to_string()),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                write_inline(out, item);
            }
            out.push(']');
        }
        Value::Table(table) => {
            out.push('{');
            for (index, (key, item)) in table.iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                out.push(' ');
                write_key(out, key);
                out.push_str(" = ");
                write_inline(out, item);
            }
            if !table.is_empty() {
                out.push(' ');
            }
            out.push('}');
        }
    }
}

impl<I: Index> ops::Index<I> for Value {
    type Output = Self;

    fn index(&self, index: I) -> &Self {
        self.get(index).expect("index not found")
    }
}

impl<I: Index> ops::IndexMut<I> for Value {
    fn index_mut(&mut self, index: I) -> &mut Self {
        self.get_mut(index).expect("index not found")
    }
}

/// Positions a [`Value`] can be indexed by: `usize` into arrays, strings into tables.
pub trait Index: private::Sealed {
    #[doc(hidden)]
    fn index<'v>(&self, value: &'v Value) -> Option<&'v Value>;
    #[doc(hidden)]
    fn index_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value>;
}

mod private {
    pub trait Sealed {}
    impl Sealed for usize {}
    impl Sealed for str {}
    impl Sealed for String {}
    impl<T: Sealed + ?Sized> Sealed for &T {}
}

impl Index for usize {
    fn index<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        value.as_array().and_then(|items| items.get(*self))
    }

    fn index_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value> {
        value.as_array_mut().and_then(|items| items.get_mut(*self))
    }
}

impl Index for str {
    fn index<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        value.as_table().and_then(|table| table.get(self))
    }

    fn index_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value> {
        value.as_table_mut().and_then(|table| table.get_mut(self))
    }
}

impl Index for String {
    fn index<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        self.as_str().index(value)
    }

    fn index_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value> {
        self.as_str().index_mut(value)
    }
}

impl<T: Index + ?Sized> Index for &T {
    fn index<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        (**self).index(value)
    }

    fn index_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value> {
        (**self).index_mut(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl<V: Into<Self>> From<Vec<V>> for Value {
    fn from(values: Vec<V>) -> Self {
        Self::Array(values.into_iter().map(Into::into).collect())
    }
}

impl<K: Into<String>, V: Into<Self>> From<BTreeMap<K, V>> for Value {
    fn from(entries: BTreeMap<K, V>) -> Self {
        Self::Table(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        )
    }
}

impl<K: Into<String> + Hash + Eq, V: Into<Self>> From<HashMap<K, V>> for Value {
    fn from(entries: HashMap<K, V>) -> Self {
        Self::Table(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        )
    }
}

macro_rules! from_scalar {
    ($($variant:ident: $source:ty),* $(,)?) => {
        $(impl From<$source> for Value {
            fn from(value: $source) -> Self {
                Self::$variant(value.into())
            }
        })*
    };
}

from_scalar!(
    String: String,
    Integer: i64,
    Integer: i32,
    Integer: i8,
    Integer: u8,
    Integer: u32,
    Float: f64,
    Float: f32,
    Boolean: bool,
    Datetime: Datetime,
);
