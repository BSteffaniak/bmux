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

    /// How many keys of `path` lead to something that has to be a table and is not.
    fn blocked(&self, path: &[&str]) -> Option<usize> {
        let (key, rest) = path.split_first()?;
        if rest.is_empty() {
            return None;
        }
        let below = match self.get(key)? {
            Item::Table(table) => &table.entries,
            Item::Value(Value::InlineTable(table)) => &table.entries,
            _ => return Some(1),
        };
        below.blocked(rest).map(|length| length + 1)
    }

    /// [`Document::set`] in a table that is `inline` or `dotted` as said, along a path that
    /// is not [`Entries::blocked`].
    fn set(&mut self, path: &[&str], mut value: Value, inline: bool, dotted: bool) {
        let (key, rest) = path.split_first().expect("a value needs a key");
        let item = self.entry(key);
        if rest.is_empty() {
            *value.decor_mut() = item
                .as_value()
                .map_or(Decor::EMPTY, |old| old.decor().clone());
            *item = Item::Value(value);
            return;
        }
        if item.is_none() {
            *item = if inline {
                Item::Value(Value::InlineTable(InlineTable::default()))
            } else {
                Item::Table(Table {
                    implicit: true,
                    dotted,
                    ..Table::default()
                })
            };
        }
        match item {
            Item::Table(table) => table.entries.set(rest, value, false, table.dotted),
            Item::Value(Value::InlineTable(table)) => {
                table.entries.set(rest, value, true, table.dotted);
            }
            _ => unreachable!("only tables are on the way"),
        }
    }

    /// [`Document::unset`] in this table: the comments above what was removed, unless a key
    /// after it took them over, and where the table they stood in was in the input.
    fn unset(&mut self, path: &[&str]) -> Option<(String, Option<isize>)> {
        let (key, rest) = path.split_first()?;
        self.get(key)?;
        let index = self.position(key)?;
        let (comments, position, next) = if rest.is_empty() {
            let (key, item) = self.items.remove(index);
            let position = match &item {
                Item::Table(table) => table.position,
                Item::ArrayOfTables(array) => array.tables.first().and_then(|t| t.position),
                _ => None,
            };
            (comments_above(&key, &item), position, index)
        } else {
            match &mut self.items[index].1 {
                Item::Table(table) => {
                    let (comments, position) = table.entries.unset(rest)?;
                    let position = position.or(table.position);
                    (comments, position, index + 1)
                }
                Item::Value(Value::InlineTable(table)) => {
                    table.entries.unset(rest)?;
                    return Some((String::new(), None));
                }
                _ => return None,
            }
        };
        // Only what stood among this table's own keys can stay among them.
        if position.is_none()
            && !comments.is_empty()
            && let Some(key) = self.items[next..].iter_mut().find_map(first_written_key)
        {
            prepend(&mut key.leaf_decor.prefix, comments);
            return Some((String::new(), None));
        }
        Some((comments, position))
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

fn prepend(text: &mut Option<String>, mut before: String) {
    before.push_str(text.as_deref().unwrap_or_default());
    *text = Some(before);
}

/// The key that starts the first line `entry` has in its table's body.
fn first_written_key((key, item): &mut (Key, Item)) -> Option<&mut Key> {
    match item {
        Item::Value(Value::InlineTable(table)) if table.dotted => {
            table.entries.items.iter_mut().find_map(first_written_key)
        }
        Item::Value(_) => Some(key),
        Item::Table(table) if table.dotted => {
            table.entries.items.iter_mut().find_map(first_written_key)
        }
        _ => None,
    }
}

/// The comment lines before `item`, empty without any.
fn comments_above(key: &Key, item: &Item) -> String {
    let below = |entries: &Entries| {
        let above = entries
            .items
            .iter()
            .map(|(k, item)| comments_above(k, item));
        above.collect::<String>()
    };
    let prefix = match item {
        Item::None => None,
        Item::Value(Value::InlineTable(table)) if table.dotted => return below(&table.entries),
        Item::Table(table) if table.dotted => return below(&table.entries),
        Item::Table(table) if table.implicit => {
            let first = table.entries.items.first();
            return first.map_or_else(String::new, |(key, item)| comments_above(key, item));
        }
        Item::Value(_) => key.leaf_decor.prefix.as_ref(),
        Item::Table(table) => table.decor.prefix.as_ref(),
        Item::ArrayOfTables(array) => array
            .tables
            .first()
            .and_then(|table| table.decor.prefix.as_ref()),
    };
    prefix
        .filter(|prefix| prefix.contains('#'))
        .cloned()
        .unwrap_or_default()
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

    /// Where the first header after `position` in the input is, here or below, and the text
    /// around it.
    fn next_header(&mut self, position: isize) -> Option<(isize, &mut Decor)> {
        let own = self
            .position
            .filter(|own| *own > position && !self.implicit)
            .map(|own| (own, &mut self.decor));
        let items = self.entries.items.iter_mut();
        items
            .flat_map(|(_, item)| match item {
                Item::Table(table) => std::slice::from_mut(table),
                Item::ArrayOfTables(array) => array.tables.as_mut_slice(),
                _ => &mut [],
            })
            .filter_map(|table| table.next_header(position))
            .chain(own)
            .min_by_key(|(position, _)| *position)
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

    /// Sets the value at `path`, creating the tables on the way. A value that existed keeps
    /// its key's spelling and the comments around it, and inline tables stay inline.
    ///
    /// # Errors
    /// Returns the length of the prefix of `path` that is there but is not a table; the
    /// document is unchanged then.
    ///
    /// # Panics
    /// Panics when `path` is empty.
    pub fn set(&mut self, path: &[&str], value: Value) -> Result<(), usize> {
        assert!(!path.is_empty(), "a value needs a key");
        if let Some(length) = self.root.entries.blocked(path) {
            return Err(length);
        }
        // Comments that were all there is stay on top.
        if self.root.entries.is_empty() && !self.trailing.is_empty() {
            let mut comments = std::mem::take(&mut self.trailing);
            if !comments.ends_with('\n') {
                comments.push('\n');
            }
            self.root.decor.prefix = Some(comments);
        }
        self.root.entries.set(path, value, false, false);
        Ok(())
    }

    /// Removes the value or table at `path`; whether there was one. The comments above it
    /// stay, those beside and in it go. The tables it was in stay too.
    pub fn unset(&mut self, path: &[&str]) -> bool {
        let Some((comments, position)) = self.root.entries.unset(path) else {
            return false;
        };
        if !comments.is_empty() {
            match self.root.next_header(position.unwrap_or(0)) {
                Some((_, decor)) => prepend(&mut decor.prefix, comments),
                None => self.trailing.insert_str(0, &comments),
            }
        }
        true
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

#[cfg(test)]
mod tests {
    use super::{Document, Value};

    fn set(text: &str, path: &[&str], value: impl Into<Value>) -> String {
        let mut document: Document = text.parse().unwrap();
        document.set(path, value.into()).unwrap();
        let written = document.to_string();
        let parsed = crate::from_str::<crate::Value>(&written).unwrap();
        let mut found = &parsed;
        for key in path {
            found = found.get(*key).unwrap();
        }
        written
    }

    #[test]
    fn set_keeps_comments_and_layout() {
        assert_eq!(
            set("# top\n[a]\n# why\n'b' = 1 # note\nc = 2\n", &["a", "b"], 3),
            "# top\n[a]\n# why\n'b' = 3 # note\nc = 2\n"
        );
        assert_eq!(
            set("a = { b = 1 } # note\n", &["a", "b"], true),
            "a = { b = true } # note\n"
        );
        assert_eq!(
            set("a.b = 1\n[z]\n", &["a", "c"], 2),
            "a.b = 1\na.c = 2\n[z]\n"
        );
    }

    #[test]
    fn set_writes_only_the_headers_it_needs() {
        assert_eq!(
            set("", &["a", "b.c", "d"], 1).trim_start(),
            "[a.\"b.c\"]\nd = 1\n"
        );
        assert_eq!(
            set("[a.x]\ny = 1\n", &["a", "b"], 1).matches("[a]").count(),
            1
        );
    }

    #[test]
    fn set_stays_below_a_file_of_comments() {
        assert_eq!(set("# mine", &["a"], 1), "# mine\na = 1\n");
        assert_eq!(set("# mine\n", &["a", "b"], 1), "# mine\n[a]\nb = 1\n");
    }

    #[test]
    fn set_goes_through_every_kind_of_table() {
        for text in [
            "a.b.c = 1\n",
            "a = { b.c = 1 }\n",
            "[a]\nb = {}\n",
            "[a.b]\n",
            "[a]\nb.c = 1\n",
        ] {
            set(text, &["a", "b", "new", "leaf"], 1);
            set(text, &["a", "b"], "replaced");
        }
    }

    #[test]
    fn unset_removes_only_what_it_names() {
        for (text, path, expected) in [
            (
                "# top\n\n# why\na = 1 # note\nb = 2\n",
                &["a"][..],
                "# top\n\n# why\nb = 2\n",
            ),
            ("a = 1\n# last\nb = 2\n", &["b"], "a = 1\n# last\n"),
            // Tables, with what is in them.
            (
                "# mine\n[s]\n# in\nx = 1\n\n[s.t]\ny = 1\n\n[z]\nw = 1\n",
                &["s"],
                "# mine\n\n[z]\nw = 1\n",
            ),
            (
                "[a]\n# why\nx = 1\n[b]\ny = 1\n",
                &["a", "x"],
                "[a]\n# why\n[b]\ny = 1\n",
            ),
            (
                "# first\n[[t]]\nx = 1\n[[t]]\nx = 2\n[a]\n",
                &["t"],
                "# first\n[a]\n",
            ),
            // The next line is one of a table written earlier in the tree.
            (
                "[b]\n# why\nx = 1\n[a.c]\ny = 1\n[b.d]\nz = 1\n",
                &["b", "x"],
                "[b]\n# why\n[a.c]\ny = 1\n[b.d]\nz = 1\n",
            ),
            // Every way to write a table.
            ("# d\na.b = 1\na.c = 2\n", &["a", "b"], "# d\na.c = 2\n"),
            ("# d\na.b = 1\nc = 2\n", &["a"], "# d\nc = 2\n"),
            ("# d\na.b = 1\nc.d = 2\n", &["a", "b"], "# d\nc.d = 2\n"),
            (
                "a = { b = 1, c = 2 } # n\n",
                &["a", "b"],
                "a = { c = 2 } # n\n",
            ),
        ] {
            let mut document: Document = text.parse().unwrap();
            assert!(document.unset(path), "{text:?}");
            let written = document.to_string();
            assert_eq!(written, expected, "{text:?}");
            assert!(!written.parse::<Document>().unwrap().unset(path));
        }
        let text = "# c\na = 1\n[[t]]\nx = 1\n";
        let mut document: Document = text.parse().unwrap();
        for path in [&["b"][..], &["a", "b"], &["t", "x"], &[]] {
            assert!(!document.unset(path), "{path:?}");
        }
        assert_eq!(document.to_string(), text);
    }

    #[test]
    fn set_refuses_to_go_through_a_value() {
        let mut document: Document = "a.b = 1\n[[t]]\n".parse().unwrap();
        assert_eq!(document.set(&["a", "b", "c"], 1.into()), Err(2));
        assert_eq!(document.set(&["t", "c"], 1.into()), Err(1));
        assert_eq!(document.to_string(), "a.b = 1\n[[t]]\n");
    }
}
