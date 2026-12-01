//! Editing TOML documents in place.
//!
//! A parsed [`Document`] keeps the text around every key and value (whitespace, comments,
//! the exact spelling of numbers and strings), so writing it back reproduces the input and
//! an edit changes only what it touches. New keys, values and tables get a conventional
//! layout: `key = value` lines, a blank line before each new `[table]`, and values spelled
//! the way [`crate::to_string`] spells them.
//!
//! Carriage returns in whitespace and comments are dropped when writing, so edited files
//! end lines with `\n`.

mod encode;
mod parse;

use std::fmt;
use std::str::FromStr;

use crate::{Datetime, Error};

/// The text before and after a key, value or table header. `None` means the conventional
/// spacing for where the item is written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Decor {
    prefix: Option<String>,
    suffix: Option<String>,
}

impl Decor {
    const EMPTY: Self = Self {
        prefix: None,
        suffix: None,
    };

    const fn new(prefix: String, suffix: String) -> Self {
        Self {
            prefix: Some(prefix),
            suffix: Some(suffix),
        }
    }
}

/// A key as written: its name, original spelling and surrounding text.
#[derive(Clone, Debug)]
struct Key {
    name: String,
    /// The original spelling (quotes and escapes); `None` for keys added by edits.
    repr: Option<String>,
    /// Text around the whole key path when this key is its last part.
    leaf_decor: Decor,
    /// Text around this part of a dotted key path.
    dotted_decor: Decor,
}

impl Key {
    fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            repr: None,
            leaf_decor: Decor::EMPTY,
            dotted_decor: Decor::EMPTY,
        }
    }

    /// Forgets the original spelling and spacing.
    fn reset_format(&mut self) {
        self.repr = None;
        self.leaf_decor = Decor::EMPTY;
        self.dotted_decor = Decor::EMPTY;
    }
}

/// A scalar with its original spelling and surrounding text.
#[derive(Clone, Debug)]
pub struct Formatted<T> {
    value: T,
    /// The original spelling; `None` for values added by edits.
    repr: Option<String>,
    decor: Decor,
}

impl<T> Formatted<T> {
    const fn new(value: T) -> Self {
        Self {
            value,
            repr: None,
            decor: Decor::EMPTY,
        }
    }

    /// The decoded value.
    pub const fn value(&self) -> &T {
        &self.value
    }
}

/// A value that can appear after `key = `.
#[derive(Clone, Debug)]
pub enum Value {
    String(Formatted<String>),
    Integer(Formatted<i64>),
    Float(Formatted<f64>),
    Boolean(Formatted<bool>),
    Datetime(Formatted<Datetime>),
    Array(Array),
    InlineTable(InlineTable),
}

impl Value {
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value.value()),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(value.value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_float(&self) -> Option<f64> {
        match self {
            Self::Float(value) => Some(value.value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Boolean(value) => Some(value.value),
            _ => None,
        }
    }

    /// The kind's name, as error messages use it.
    const fn type_name(&self) -> &'static str {
        match self {
            Self::String(..) => "string",
            Self::Integer(..) => "integer",
            Self::Float(..) => "float",
            Self::Boolean(..) => "boolean",
            Self::Datetime(..) => "datetime",
            Self::Array(..) => "array",
            Self::InlineTable(..) => "inline table",
        }
    }

    const fn decor(&self) -> &Decor {
        match self {
            Self::String(value) => &value.decor,
            Self::Integer(value) => &value.decor,
            Self::Float(value) => &value.decor,
            Self::Boolean(value) => &value.decor,
            Self::Datetime(value) => &value.decor,
            Self::Array(value) => &value.decor,
            Self::InlineTable(value) => &value.decor,
        }
    }

    const fn decor_mut(&mut self) -> &mut Decor {
        match self {
            Self::String(value) => &mut value.decor,
            Self::Integer(value) => &mut value.decor,
            Self::Float(value) => &mut value.decor,
            Self::Boolean(value) => &mut value.decor,
            Self::Datetime(value) => &mut value.decor,
            Self::Array(value) => &mut value.decor,
            Self::InlineTable(value) => &mut value.decor,
        }
    }
}

macro_rules! value_from {
    ($($variant:ident: $source:ty => $convert:expr),* $(,)?) => {
        $(impl From<$source> for Value {
            fn from(value: $source) -> Self {
                Self::$variant(Formatted::new($convert(value)))
            }
        })*
    };
}

value_from!(
    String: &str => str::to_owned,
    String: String => std::convert::identity,
    Integer: i64 => std::convert::identity,
    Float: f64 => std::convert::identity,
    Boolean: bool => std::convert::identity,
    Datetime: Datetime => std::convert::identity,
);

/// An item of a table: nothing yet, a value, a `[table]` or an array of `[[tables]]`.
#[derive(Clone, Debug, Default)]
pub enum Item {
    /// A placeholder created by indexing; not written.
    #[default]
    None,
    Value(Value),
    Table(Table),
    ArrayOfTables(ArrayOfTables),
}

/// A value as a table item.
pub fn value(value: impl Into<Value>) -> Item {
    Item::Value(value.into())
}

impl Item {
    #[must_use]
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    #[must_use]
    pub const fn as_value(&self) -> Option<&Value> {
        match self {
            Self::Value(value) => Some(value),
            _ => None,
        }
    }

    /// Removes `key` from this item when it is a table or inline table, keeping the order of
    /// the rest.
    pub fn remove(&mut self, key: &str) -> Option<Self> {
        match self {
            Self::Table(table) => table.remove(key),
            Self::Value(Value::InlineTable(table)) => table.remove(key),
            _ => None,
        }
    }

    /// The item at `key`, appended as [`Item::None`] when missing; a placeholder item becomes
    /// an inline table first. `None` when this item is a scalar, an array or an array of
    /// tables.
    pub fn entry(&mut self, key: &str) -> Option<&mut Self> {
        if self.is_none() {
            let mut table = InlineTable::default();
            table.entries.items.push((Key::new(key), Self::None));
            *self = Self::Value(Value::InlineTable(table));
        }
        match self {
            Self::Table(table) => Some(table.entry(key)),
            Self::Value(Value::InlineTable(table)) => Some(table.entries.entry(key)),
            _ => None,
        }
    }
}

/// `item["key"]`, creating missing keys like [`Item::entry`]; panics on scalars and arrays.
impl std::ops::IndexMut<&str> for Item {
    fn index_mut(&mut self, key: &str) -> &mut Self {
        self.entry(key).expect("index not found")
    }
}

impl std::ops::Index<&str> for Item {
    type Output = Self;

    fn index(&self, key: &str) -> &Self {
        let found = match self {
            Self::Table(table) => table.get(key),
            Self::Value(Value::InlineTable(table)) => table.entries.get(key),
            _ => None,
        };
        found.expect("index not found")
    }
}

/// Keys and items in their written order.
#[derive(Clone, Debug, Default)]
struct Entries {
    items: Vec<(Key, Item)>,
}

impl Entries {
    fn position(&self, key: &str) -> Option<usize> {
        self.items
            .iter()
            .position(|(existing, _)| existing.name == key)
    }

    /// The item at `key` unless missing or a placeholder.
    fn get(&self, key: &str) -> Option<&Item> {
        self.position(key)
            .map(|index| &self.items[index].1)
            .filter(|item| !item.is_none())
    }

    /// The item at `key`, appended with `key` (format included) when missing.
    fn entry_with(&mut self, key: &Key, default: impl FnOnce() -> Item) -> &mut Item {
        let index = self.position(&key.name).unwrap_or_else(|| {
            self.items.push((key.clone(), default()));
            self.items.len() - 1
        });
        &mut self.items[index].1
    }

    fn entry(&mut self, key: &str) -> &mut Item {
        self.entry_with(&Key::new(key), || Item::None)
    }

    /// Removes `key`, keeping the order of the rest.
    fn remove_entry(&mut self, key: &str) -> Option<(Key, Item)> {
        self.position(key).map(|index| self.items.remove(index))
    }

    /// Whether every item is a placeholder.
    fn is_empty(&self) -> bool {
        self.items.iter().all(|(_, item)| item.is_none())
    }
}

/// A `[table]`, or the document root.
#[derive(Clone, Debug, Default)]
pub struct Table {
    /// Text before and after the header.
    decor: Decor,
    /// Hidden when it has no values of its own (made by a header like `[a.b]` for `a`).
    implicit: bool,
    /// Holds dotted keys (`a.b = 1`) rather than having a header.
    dotted: bool,
    /// Where the header was in the input; `None` for tables added by edits.
    position: Option<isize>,
    entries: Entries,
}

impl Table {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The item at `key`, unless missing or a placeholder.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Item> {
        self.entries.get(key)
    }

    /// Mutable [`Table::get`].
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Item> {
        let index = self.entries.position(key)?;
        let item = &mut self.entries.items[index].1;
        (!item.is_none()).then_some(item)
    }

    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Sets `key` to `item`. A key that existed keeps its place but loses its formatting.
    pub fn insert(&mut self, key: &str, item: Item) -> Option<Item> {
        if let Some(index) = self.entries.position(key) {
            let (existing_key, existing) = &mut self.entries.items[index];
            existing_key.reset_format();
            Some(std::mem::replace(existing, item))
        } else {
            self.entries.items.push((Key::new(key), item));
            None
        }
    }

    /// Removes `key`, keeping the order of the rest.
    pub fn remove(&mut self, key: &str) -> Option<Item> {
        self.entries.remove_entry(key).map(|(_, item)| item)
    }

    /// The item at `key`, appended as [`Item::None`] when missing.
    pub fn entry(&mut self, key: &str) -> &mut Item {
        self.entries.entry(key)
    }
}

/// `table["key"]`, appending missing keys as [`Item::None`].
impl std::ops::IndexMut<&str> for Table {
    fn index_mut(&mut self, key: &str) -> &mut Item {
        self.entry(key)
    }
}

impl std::ops::Index<&str> for Table {
    type Output = Item;

    fn index(&self, key: &str) -> &Item {
        self.get(key).expect("index not found")
    }
}

/// `{ key = value, ... }`.
#[derive(Clone, Debug, Default)]
pub struct InlineTable {
    /// Text after the last entry (or trailing comma) before `}`.
    trailing: String,
    trailing_comma: bool,
    implicit: bool,
    dotted: bool,
    decor: Decor,
    entries: Entries,
}

impl InlineTable {
    fn remove(&mut self, key: &str) -> Option<Item> {
        match self.entries.remove_entry(key)? {
            (_, Item::Value(value)) => Some(Item::Value(value)),
            _ => None,
        }
    }
}

/// `[value, ...]`.
#[derive(Clone, Debug, Default)]
pub struct Array {
    /// Text after the last value (or trailing comma) before `]`.
    trailing: String,
    trailing_comma: bool,
    decor: Decor,
    values: Vec<Value>,
}

/// The tables of a `[[key]]` array, in order.
#[derive(Clone, Debug, Default)]
pub struct ArrayOfTables {
    tables: Vec<Table>,
}

/// A TOML document that writes back exactly as read, apart from edits.
#[derive(Clone, Debug)]
pub struct Document {
    root: Table,
    /// Text after the last item.
    trailing: String,
}

impl Document {
    /// An empty document.
    #[must_use]
    pub fn new() -> Self {
        Self {
            root: Table {
                position: Some(0),
                ..Table::default()
            },
            trailing: String::new(),
        }
    }

    /// The top-level table.
    pub const fn root_mut(&mut self) -> &mut Table {
        &mut self.root
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl FromStr for Document {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        parse::document(input)
    }
}

impl fmt::Display for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&encode::document(self))
    }
}

/// `document["key"]`, appending missing keys as [`Item::None`].
impl std::ops::IndexMut<&str> for Document {
    fn index_mut(&mut self, key: &str) -> &mut Item {
        self.root.entry(key)
    }
}

impl std::ops::Index<&str> for Document {
    type Output = Item;

    fn index(&self, key: &str) -> &Item {
        &self.root[key]
    }
}
