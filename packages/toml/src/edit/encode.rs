//! Writing a [`Document`] back out.
//!
//! Recorded text is written as is; anything without recorded text gets the conventional
//! spacing for its place. Tables are written in their original order, with tables added by
//! edits after the table they were added under.

use super::{Array, Decor, Document, InlineTable, Item, Key, Table, Value};
use crate::write::{write_float, write_key, write_string};

/// Default spacing as (before, after).
type Spacing = (&'static str, &'static str);

const KEY_IN_BODY: Spacing = ("", " ");
const HEADER: Spacing = ("\n", "");
const KEY_PATH: Spacing = ("", "");
const VALUE: Spacing = (" ", "");
const LAST_INLINE_VALUE: Spacing = (" ", " ");
const FIRST_ARRAY_VALUE: Spacing = ("", "");
const KEY_IN_INLINE_TABLE: Spacing = (" ", " ");

/// Writes recorded whitespace and comments; carriage returns are dropped.
fn push_raw(out: &mut String, raw: &str) {
    if raw.contains('\r') {
        out.extend(raw.split('\r'));
    } else {
        out.push_str(raw);
    }
}

fn push_prefix(out: &mut String, decor: &Decor, default: &str) {
    match &decor.prefix {
        Some(prefix) => push_raw(out, prefix),
        None => out.push_str(default),
    }
}

fn push_suffix(out: &mut String, decor: &Decor, default: &str) {
    match &decor.suffix {
        Some(suffix) => push_raw(out, suffix),
        None => out.push_str(default),
    }
}

fn push_key(out: &mut String, key: &Key) {
    match &key.repr {
        Some(repr) => out.push_str(repr),
        None => write_key(out, &key.name),
    }
}

/// A key path: the leaf decor around the whole path, each part's dotted decor around it.
fn push_key_path(out: &mut String, path: &[&Key], spacing: Spacing, leaf_decor: &Decor) {
    for (index, key) in path.iter().enumerate() {
        if index == 0 {
            push_prefix(out, leaf_decor, spacing.0);
        } else {
            out.push('.');
            push_prefix(out, &key.dotted_decor, KEY_PATH.0);
        }
        push_key(out, key);
        if index + 1 == path.len() {
            push_suffix(out, leaf_decor, spacing.1);
        } else {
            push_suffix(out, &key.dotted_decor, KEY_PATH.1);
        }
    }
}

fn push_scalar(out: &mut String, repr: Option<&String>, write_default: impl FnOnce(&mut String)) {
    match repr {
        Some(repr) => out.push_str(repr),
        None => write_default(out),
    }
}

fn push_value(out: &mut String, value: &Value, spacing: Spacing) {
    let decor = value.decor();
    match value {
        Value::Array(array) => return push_array(out, array, spacing),
        Value::InlineTable(table) => return push_inline_table(out, table, spacing),
        _ => {}
    }
    push_prefix(out, decor, spacing.0);
    match value {
        Value::String(text) => push_scalar(out, text.repr.as_ref(), |out| {
            write_string(out, &text.value);
        }),
        Value::Integer(number) => push_scalar(out, number.repr.as_ref(), |out| {
            out.push_str(&number.value.to_string());
        }),
        Value::Float(number) => push_scalar(out, number.repr.as_ref(), |out| {
            write_float(out, number.value);
        }),
        Value::Boolean(flag) => push_scalar(out, flag.repr.as_ref(), |out| {
            out.push_str(if flag.value { "true" } else { "false" });
        }),
        Value::Datetime(datetime) => push_scalar(out, datetime.repr.as_ref(), |out| {
            out.push_str(&datetime.value.to_string());
        }),
        Value::Array(_) | Value::InlineTable(_) => unreachable!("written above"),
    }
    push_suffix(out, decor, spacing.1);
}

fn push_array(out: &mut String, array: &Array, spacing: Spacing) {
    push_prefix(out, &array.decor, spacing.0);
    out.push('[');
    for (index, value) in array.values.iter().enumerate() {
        if index == 0 {
            push_value(out, value, FIRST_ARRAY_VALUE);
        } else {
            out.push(',');
            push_value(out, value, VALUE);
        }
    }
    if array.trailing_comma && !array.values.is_empty() {
        out.push(',');
    }
    push_raw(out, &array.trailing);
    out.push(']');
    push_suffix(out, &array.decor, spacing.1);
}

fn push_inline_table(out: &mut String, table: &InlineTable, spacing: Spacing) {
    push_prefix(out, &table.decor, spacing.0);
    out.push('{');
    let values = inline_values(table);
    for (index, (path, value)) in values.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        let value_spacing = if index + 1 == values.len() {
            LAST_INLINE_VALUE
        } else {
            VALUE
        };
        let leaf = path.last().expect("a value has a key");
        push_key_path(out, path, KEY_IN_INLINE_TABLE, &leaf.leaf_decor);
        out.push('=');
        push_value(out, value, value_spacing);
    }
    if table.trailing_comma && !table.entries.is_empty() {
        out.push(',');
    }
    push_raw(out, &table.trailing);
    out.push('}');
    push_suffix(out, &table.decor, spacing.1);
}

type KeyedValues<'t> = Vec<(Vec<&'t Key>, &'t Value)>;

/// The values written in a table's body: its own, and those of dotted-key tables in it.
fn table_values(table: &Table) -> KeyedValues<'_> {
    let mut values = Vec::new();
    collect_table_values(table, &mut Vec::new(), &mut values, false);
    values
}

fn collect_table_values<'t>(
    table: &'t Table,
    path: &mut Vec<&'t Key>,
    values: &mut KeyedValues<'t>,
    all_tables: bool,
) {
    for (key, item) in &table.entries.items {
        path.push(key);
        match item {
            Item::Table(child) if all_tables || child.dotted => {
                collect_table_values(child, path, values, all_tables);
            }
            Item::Value(Value::InlineTable(child)) if child.dotted => {
                collect_inline_values(child, path, values);
            }
            Item::Value(value) => values.push((path.clone(), value)),
            _ => {}
        }
        path.pop();
    }
}

fn inline_values(table: &InlineTable) -> KeyedValues<'_> {
    let mut values = Vec::new();
    collect_inline_values(table, &mut Vec::new(), &mut values);
    values
}

fn collect_inline_values<'t>(
    table: &'t InlineTable,
    path: &mut Vec<&'t Key>,
    values: &mut KeyedValues<'t>,
) {
    for (key, item) in &table.entries.items {
        path.push(key);
        match item {
            Item::Value(Value::InlineTable(child)) if child.dotted => {
                collect_inline_values(child, path, values);
            }
            Item::Value(value) => values.push((path.clone(), value)),
            Item::Table(child) => collect_table_values(child, path, values, true),
            _ => {}
        }
        path.pop();
    }
}

/// A table to write: its order key, the table, its header path, and whether it is an
/// element of an array of tables.
struct Section<'t> {
    position: isize,
    table: &'t Table,
    path: Vec<&'t Key>,
    array_element: bool,
}

fn collect_sections<'t>(
    table: &'t Table,
    path: &mut Vec<&'t Key>,
    array_element: bool,
    last_position: &mut isize,
    sections: &mut Vec<Section<'t>>,
) {
    if !table.dotted {
        if let Some(position) = table.position {
            *last_position = position;
        }
        sections.push(Section {
            position: *last_position,
            table,
            path: path.clone(),
            array_element,
        });
    }
    for (key, item) in &table.entries.items {
        match item {
            Item::Table(child) => {
                path.push(key);
                collect_sections(child, path, false, last_position, sections);
                path.pop();
            }
            Item::ArrayOfTables(array) => {
                for child in &array.tables {
                    path.push(key);
                    collect_sections(child, path, true, last_position, sections);
                    path.pop();
                }
            }
            _ => {}
        }
    }
}

pub(super) fn document(document: &Document) -> String {
    let mut out = String::new();
    let root = &document.root;
    push_prefix(&mut out, &root.decor, "");
    let mut sections = Vec::new();
    collect_sections(root, &mut Vec::new(), false, &mut 0, &mut sections);
    sections.sort_by_key(|section| (!section.path.is_empty(), section.position));
    let mut first_table = true;
    for section in &sections {
        push_section(&mut out, section, &mut first_table);
    }
    push_suffix(&mut out, &root.decor, "");
    push_raw(&mut out, &document.trailing);
    out
}

fn push_section(out: &mut String, section: &Section<'_>, first_table: &mut bool) {
    let table = section.table;
    let values = table_values(table);
    // An implicit table with no values of its own stays hidden.
    let visible = !(table.implicit && values.is_empty());
    if section.path.is_empty() {
        if !values.is_empty() {
            *first_table = false;
        }
    } else if section.array_element || visible {
        let spacing = if *first_table {
            *first_table = false;
            ("", HEADER.1)
        } else {
            HEADER
        };
        let leaf = section.path.last().expect("headers have a key");
        // A leaf key prefix holding a line break belongs before the whole header.
        let leaf_has_newline = leaf
            .leaf_decor
            .prefix
            .as_deref()
            .is_some_and(|prefix| prefix.contains('\n'));
        let key_decor = if leaf_has_newline {
            push_prefix(out, &leaf.leaf_decor, KEY_PATH.0);
            &Decor::EMPTY
        } else {
            &leaf.leaf_decor
        };
        let (open, close) = if section.array_element {
            ("[[", "]]")
        } else {
            ("[", "]")
        };
        push_prefix(out, &table.decor, spacing.0);
        out.push_str(open);
        push_key_path(out, &section.path, KEY_PATH, key_decor);
        out.push_str(close);
        push_suffix(out, &table.decor, spacing.1);
        out.push('\n');
    }
    for (path, value) in values {
        let leaf = path.last().expect("a value has a key");
        push_key_path(out, &path, KEY_IN_BODY, &leaf.leaf_decor);
        out.push('=');
        push_value(out, value, VALUE);
        out.push('\n');
    }
}
