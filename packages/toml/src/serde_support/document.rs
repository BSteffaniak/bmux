//! Serializing a whole document: values go in their table's body, tables and arrays of
//! tables get `[header]`s after it.
//!
//! Fields arrive in declaration order, so a value can follow a table that was already
//! written. Each table therefore freezes the point where its first child table started;
//! later values of that table are kept aside and spliced in at that point at the end.

use std::collections::BTreeMap;

use serde::ser::{self, Impossible, Serialize};

use super::SerializeError;
use super::datetime::is_datetime;
use super::inline::{InlineSerializer, KeySerializer, Style};
use crate::write::write_key;

pub(super) fn to_string<T: Serialize + ?Sized>(
    value: &T,
    multiline_arrays: bool,
) -> Result<String, SerializeError> {
    let mut buffer = Buffer::default();
    let root = buffer.new_table(String::new());
    let style = Style { multiline_arrays };
    value.serialize(DocumentSerializer {
        buffer: &mut buffer,
        table: root,
        style,
    })?;
    Ok(buffer.finish())
}

/// The text written so far, plus table bodies waiting to be spliced in.
#[derive(Default)]
struct Buffer {
    output: String,
    /// Keyed by where the text goes and by table creation order, so tables sharing an
    /// insertion point keep their order.
    insertions: BTreeMap<(usize, usize), String>,
    next_table: usize,
}

/// A table being written.
struct Table {
    /// The dotted header key; empty for the root.
    encoded_key: String,
    position: usize,
    /// Where values go once a child table has started.
    insert_at: Option<usize>,
    started: bool,
    array_element: bool,
}

impl Table {
    fn write_header(&self, out: &mut String) {
        if self.encoded_key.is_empty() {
            return;
        }
        let (open, close) = if self.array_element {
            ("[[", "]]")
        } else {
            ("[", "]")
        };
        out.push_str(open);
        out.push_str(&self.encoded_key);
        out.push_str(close);
        out.push('\n');
    }
}

impl Buffer {
    fn new_table(&mut self, encoded_key: String) -> Table {
        let position = self.next_table;
        self.next_table += 1;
        Table {
            encoded_key,
            position,
            insert_at: None,
            started: false,
            array_element: false,
        }
    }

    fn child_encoded_key(
        &mut self,
        parent: &mut Table,
        write_key: impl FnOnce(&mut String) -> Result<(), SerializeError>,
    ) -> Result<String, SerializeError> {
        let mut encoded_key = String::new();
        if !parent.encoded_key.is_empty() {
            encoded_key.push_str(&parent.encoded_key);
            encoded_key.push('.');
        }
        write_key(&mut encoded_key)?;
        self.begin_children(parent);
        Ok(encoded_key)
    }

    fn child_table(
        &mut self,
        parent: &mut Table,
        write_key: impl FnOnce(&mut String) -> Result<(), SerializeError>,
    ) -> Result<Table, SerializeError> {
        let encoded_key = self.child_encoded_key(parent, write_key)?;
        Ok(self.new_table(encoded_key))
    }

    fn element_table(&mut self, encoded_key: &str) -> Table {
        let mut table = self.new_table(encoded_key.to_owned());
        table.array_element = true;
        table
    }

    fn begin_children(&mut self, table: &mut Table) {
        if table.insert_at.is_none() {
            // An array element needs its header even when it holds only child tables.
            if table.array_element && !table.started {
                self.body(table);
            }
            table.insert_at = Some(self.output.len());
        }
    }

    /// Where `table`'s next value goes, writing its header first if needed.
    fn body(&mut self, table: &mut Table) -> &mut String {
        let (out, offset) = match table.insert_at {
            Some(offset) => (
                self.insertions.entry((offset, table.position)).or_default(),
                offset,
            ),
            None => {
                let offset = self.output.len();
                (&mut self.output, offset)
            }
        };
        if !table.started {
            if offset != 0 {
                out.push('\n');
            }
            table.write_header(out);
            table.started = true;
        }
        out
    }

    /// Finishes a table; an empty leaf table still gets its header.
    fn push(&mut self, mut table: Table) {
        if !table.started && table.insert_at.is_none() && !table.encoded_key.is_empty() {
            self.body(&mut table);
        }
    }

    fn finish(mut self) -> String {
        for ((offset, _), mut text) in std::mem::take(&mut self.insertions).into_iter().rev() {
            if offset == 0 && !self.output.is_empty() {
                text.push('\n');
            }
            self.output.insert_str(offset, &text);
        }
        self.output
    }
}

/// Writes `key = value` into a table body.
fn write_key_value<T: Serialize + ?Sized>(
    out: &mut String,
    write_key: impl FnOnce(&mut String) -> Result<(), SerializeError>,
    value: &T,
    style: Style,
) -> Result<(), SerializeError> {
    write_key(out)?;
    out.push_str(" = ");
    let out = value.serialize(InlineSerializer::new(out, style))?;
    out.push('\n');
    Ok(())
}

/// Serializes the table currently open in the buffer.
struct DocumentSerializer<'d> {
    buffer: &'d mut Buffer,
    table: Table,
    style: Style,
}

impl<'d> DocumentSerializer<'d> {
    fn end(self) -> Result<&'d mut Buffer, SerializeError> {
        self.buffer.push(self.table);
        Ok(self.buffer)
    }
}

macro_rules! unsupported_root {
    ($($method:ident($($arg:ty),*) => $name:literal),* $(,)?) => {
        $(fn $method(self, $(_: $arg),*) -> Result<Self::Ok, SerializeError> {
            Err(SerializeError::unsupported_type(Some($name)))
        })*
    };
}

impl<'d> ser::Serializer for DocumentSerializer<'d> {
    type Ok = &'d mut Buffer;
    type Error = SerializeError;
    type SerializeSeq = Impossible<Self::Ok, SerializeError>;
    type SerializeTuple = Impossible<Self::Ok, SerializeError>;
    type SerializeTupleStruct = Impossible<Self::Ok, SerializeError>;
    type SerializeTupleVariant = TupleVariantSerializer<'d>;
    type SerializeMap = TableSerializer<'d>;
    type SerializeStruct = TableSerializer<'d>;
    type SerializeStructVariant = TableSerializer<'d>;

    unsupported_root!(
        serialize_bool(bool) => "bool",
        serialize_i8(i8) => "i8",
        serialize_i16(i16) => "i16",
        serialize_i32(i32) => "i32",
        serialize_i64(i64) => "i64",
        serialize_u8(u8) => "u8",
        serialize_u16(u16) => "u16",
        serialize_u32(u32) => "u32",
        serialize_u64(u64) => "u64",
        serialize_f32(f32) => "f32",
        serialize_f64(f64) => "f64",
        serialize_char(char) => "char",
        serialize_str(&str) => "str",
        serialize_bytes(&[u8]) => "bytes",
        serialize_unit() => "unit",
    );

    fn serialize_none(self) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_none())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Self::Ok, SerializeError> {
        value.serialize(self)
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_type(Some(name)))
    }

    fn serialize_unit_variant(
        self,
        name: &'static str,
        _index: u32,
        _variant: &'static str,
    ) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_type(Some(name)))
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, SerializeError> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok, SerializeError> {
        match Strategy::of(value) {
            Strategy::Value | Strategy::ArrayOfTables => {
                let out = self.buffer.body(&mut self.table);
                write_key_value(
                    out,
                    |out| {
                        write_key(out, variant);
                        Ok(())
                    },
                    value,
                    self.style,
                )?;
            }
            Strategy::Table | Strategy::Unknown => {
                let child = self.buffer.child_table(&mut self.table, |out| {
                    write_key(out, variant);
                    Ok(())
                })?;
                value.serialize(DocumentSerializer {
                    buffer: self.buffer,
                    table: child,
                    style: self.style,
                })?;
            }
            Strategy::Skip => {}
        }
        self.end()
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, SerializeError> {
        Err(SerializeError::unsupported_type(Some("array")))
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, SerializeError> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, SerializeError> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, SerializeError> {
        let out = self.buffer.body(&mut self.table);
        write_key(out, variant);
        out.push_str(" = [");
        Ok(TupleVariantSerializer {
            buffer: self.buffer,
            table: self.table,
            seen_value: false,
            style: self.style,
        })
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, SerializeError> {
        Ok(TableSerializer {
            buffer: self.buffer,
            table: self.table,
            pending_key: None,
            style: self.style,
        })
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, SerializeError> {
        self.serialize_map(Some(len))
    }

    fn serialize_struct_variant(
        mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, SerializeError> {
        let child = self.buffer.child_table(&mut self.table, |out| {
            write_key(out, variant);
            Ok(())
        })?;
        self.buffer.push(self.table);
        Ok(TableSerializer {
            buffer: self.buffer,
            table: child,
            pending_key: None,
            style: self.style,
        })
    }
}

/// The entries of a table: values in its body, tables as children.
struct TableSerializer<'d> {
    buffer: &'d mut Buffer,
    table: Table,
    pending_key: Option<String>,
    style: Style,
}

impl<'d> TableSerializer<'d> {
    fn entry<T: Serialize + ?Sized>(
        &mut self,
        write_key: impl FnOnce(&mut String) -> Result<(), SerializeError>,
        value: &T,
        validate_skipped_key: bool,
    ) -> Result<(), SerializeError> {
        match Strategy::of(value) {
            Strategy::Value => {
                let out = self.buffer.body(&mut self.table);
                write_key_value(out, write_key, value, self.style)?;
            }
            Strategy::ArrayOfTables => {
                let encoded_key = self.buffer.child_encoded_key(&mut self.table, write_key)?;
                value.serialize(ArrayOfTablesSerializer {
                    buffer: self.buffer,
                    encoded_key,
                    style: self.style,
                })?;
            }
            Strategy::Table | Strategy::Unknown => {
                let child = self.buffer.child_table(&mut self.table, write_key)?;
                value.serialize(DocumentSerializer {
                    buffer: self.buffer,
                    table: child,
                    style: self.style,
                })?;
            }
            Strategy::Skip => {
                if validate_skipped_key {
                    write_key(&mut String::new())?;
                }
            }
        }
        Ok(())
    }

    fn end(self) -> Result<&'d mut Buffer, SerializeError> {
        self.buffer.push(self.table);
        Ok(self.buffer)
    }
}

impl<'d> ser::SerializeMap for TableSerializer<'d> {
    type Ok = &'d mut Buffer;
    type Error = SerializeError;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), SerializeError> {
        let mut encoded = String::new();
        key.serialize(KeySerializer { out: &mut encoded })?;
        self.pending_key = Some(encoded);
        Ok(())
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        let encoded = self
            .pending_key
            .take()
            .expect("serde sends a key before its value");
        self.entry(
            |out| {
                out.push_str(&encoded);
                Ok(())
            },
            value,
            true,
        )
    }

    fn serialize_entry<K: Serialize + ?Sized, V: Serialize + ?Sized>(
        &mut self,
        key: &K,
        value: &V,
    ) -> Result<(), SerializeError> {
        self.entry(|out| key.serialize(KeySerializer { out }), value, true)
    }

    fn end(self) -> Result<Self::Ok, SerializeError> {
        self.end()
    }
}

impl<'d> ser::SerializeStruct for TableSerializer<'d> {
    type Ok = &'d mut Buffer;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerializeError> {
        self.entry(
            |out| {
                write_key(out, key);
                Ok(())
            },
            value,
            false,
        )
    }

    fn end(self) -> Result<Self::Ok, SerializeError> {
        self.end()
    }
}

impl<'d> ser::SerializeStructVariant for TableSerializer<'d> {
    type Ok = &'d mut Buffer;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerializeError> {
        ser::SerializeStruct::serialize_field(self, key, value)
    }

    fn end(self) -> Result<Self::Ok, SerializeError> {
        self.end()
    }
}

/// `variant = [..]` at the top of a table.
struct TupleVariantSerializer<'d> {
    buffer: &'d mut Buffer,
    table: Table,
    seen_value: bool,
    style: Style,
}

impl<'d> ser::SerializeTupleVariant for TupleVariantSerializer<'d> {
    type Ok = &'d mut Buffer;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        let out = self.buffer.body(&mut self.table);
        if self.style.multiline_arrays {
            out.push_str("\n    ");
        } else if self.seen_value {
            out.push_str(", ");
        }
        self.seen_value = true;
        let out = value.serialize(InlineSerializer::new(out, self.style))?;
        if self.style.multiline_arrays {
            out.push(',');
        }
        Ok(())
    }

    fn end(mut self) -> Result<Self::Ok, SerializeError> {
        let out = self.buffer.body(&mut self.table);
        if self.style.multiline_arrays && self.seen_value {
            out.push('\n');
        }
        out.push_str("]\n");
        self.buffer.push(self.table);
        Ok(self.buffer)
    }
}

/// A sequence of tables, written as `[[key]]` sections.
struct ArrayOfTablesSerializer<'d> {
    buffer: &'d mut Buffer,
    encoded_key: String,
    style: Style,
}

macro_rules! unsupported_element {
    ($($method:ident($($arg:ty),*) => $name:literal),* $(,)?) => {
        $(fn $method(self, $(_: $arg),*) -> Result<Self::Ok, SerializeError> {
            Err(SerializeError::unsupported_type(Some($name)))
        })*
    };
}

impl<'d> ser::Serializer for ArrayOfTablesSerializer<'d> {
    type Ok = &'d mut Buffer;
    type Error = SerializeError;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Impossible<Self::Ok, SerializeError>;
    type SerializeMap = Impossible<Self::Ok, SerializeError>;
    type SerializeStruct = Impossible<Self::Ok, SerializeError>;
    type SerializeStructVariant = Impossible<Self::Ok, SerializeError>;

    unsupported_element!(
        serialize_bool(bool) => "bool",
        serialize_i8(i8) => "i8",
        serialize_i16(i16) => "i16",
        serialize_i32(i32) => "i32",
        serialize_i64(i64) => "i64",
        serialize_u8(u8) => "u8",
        serialize_u16(u16) => "u16",
        serialize_u32(u32) => "u32",
        serialize_u64(u64) => "u64",
        serialize_f32(f32) => "f32",
        serialize_f64(f64) => "f64",
        serialize_char(char) => "char",
        serialize_str(&str) => "str",
        serialize_bytes(&[u8]) => "bytes",
        serialize_unit() => "unit",
    );

    fn serialize_none(self) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_none())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Self::Ok, SerializeError> {
        value.serialize(self)
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_type(Some(name)))
    }

    fn serialize_unit_variant(
        self,
        name: &'static str,
        _index: u32,
        _variant: &'static str,
    ) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_type(Some(name)))
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, SerializeError> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _value: &T,
    ) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_type(Some(variant)))
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self, SerializeError> {
        Ok(self)
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self, SerializeError> {
        Ok(self)
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self, SerializeError> {
        Ok(self)
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, SerializeError> {
        Err(SerializeError::unsupported_type(Some(variant)))
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, SerializeError> {
        Err(SerializeError::unsupported_type(Some("map")))
    }

    fn serialize_struct(
        self,
        name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, SerializeError> {
        Err(SerializeError::unsupported_type(Some(name)))
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, SerializeError> {
        Err(SerializeError::unsupported_type(Some(variant)))
    }
}

impl ArrayOfTablesSerializer<'_> {
    fn element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        let table = self.buffer.element_table(&self.encoded_key);
        value.serialize(DocumentSerializer {
            buffer: self.buffer,
            table,
            style: self.style,
        })?;
        Ok(())
    }
}

macro_rules! array_of_tables_like {
    ($($trait:ident :: $method:ident),*) => {
        $(impl<'d> ser::$trait for ArrayOfTablesSerializer<'d> {
            type Ok = &'d mut Buffer;
            type Error = SerializeError;

            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
                self.element(value)
            }

            fn end(self) -> Result<Self::Ok, SerializeError> {
                Ok(self.buffer)
            }
        })*
    };
}

array_of_tables_like!(
    SerializeSeq::serialize_element,
    SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field
);

/// How a field's value is written: inline, as a `[table]`, as `[[tables]]`, or not at all.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Strategy {
    Value,
    Table,
    ArrayOfTables,
    Skip,
    Unknown,
}

impl Strategy {
    /// Walks just enough of `value` to tell its strategy.
    fn of<T: Serialize + ?Sized>(value: &T) -> Self {
        match value.serialize(StrategyProbe) {
            Ok(never) => match never {},
            Err(strategy) => strategy,
        }
    }
}

impl ser::Error for Strategy {
    fn custom<T: std::fmt::Display>(_message: T) -> Self {
        Self::Unknown
    }
}

impl std::fmt::Display for Strategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("error")
    }
}

impl std::error::Error for Strategy {}

/// A serializer that only reports, as its error, which strategy the value needs.
struct StrategyProbe;

macro_rules! strategy_value {
    ($($method:ident($($arg:ty),*)),* $(,)?) => {
        $(fn $method(self, $(_: $arg),*) -> Result<Self::Ok, Strategy> {
            Err(Strategy::Value)
        })*
    };
}

impl ser::Serializer for StrategyProbe {
    type Ok = std::convert::Infallible;
    type Error = Strategy;
    type SerializeSeq = ArrayProbe;
    type SerializeTuple = ArrayProbe;
    type SerializeTupleStruct = ArrayProbe;
    type SerializeTupleVariant = Impossible<Self::Ok, Strategy>;
    type SerializeMap = Impossible<Self::Ok, Strategy>;
    type SerializeStruct = DatetimeProbe;
    type SerializeStructVariant = Impossible<Self::Ok, Strategy>;

    strategy_value!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_i128(i128),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_u128(u128),
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
        serialize_unit(),
        serialize_unit_struct(&'static str),
        serialize_unit_variant(&'static str, u32, &'static str),
    );

    fn serialize_none(self) -> Result<Self::Ok, Strategy> {
        Err(Strategy::Skip)
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Self::Ok, Strategy> {
        value.serialize(self)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Strategy> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<Self::Ok, Strategy> {
        Err(Strategy::Table)
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<ArrayProbe, Strategy> {
        Ok(ArrayProbe { empty: true })
    }

    fn serialize_tuple(self, _len: usize) -> Result<ArrayProbe, Strategy> {
        Ok(ArrayProbe { empty: true })
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<ArrayProbe, Strategy> {
        Ok(ArrayProbe { empty: true })
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Strategy> {
        Err(Strategy::Table)
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Strategy> {
        Err(Strategy::Table)
    }

    fn serialize_struct(self, name: &'static str, _len: usize) -> Result<DatetimeProbe, Strategy> {
        if is_datetime(name) {
            Ok(DatetimeProbe)
        } else {
            Err(Strategy::Table)
        }
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Strategy> {
        Err(Strategy::Table)
    }
}

/// An array is an array of tables when it has elements and every element is a table.
struct ArrayProbe {
    empty: bool,
}

impl ArrayProbe {
    fn element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Strategy> {
        self.empty = false;
        match Strategy::of(value) {
            Strategy::Table => Ok(()),
            _ => Err(Strategy::Value),
        }
    }

    const fn finish(&self) -> Result<std::convert::Infallible, Strategy> {
        Err(if self.empty {
            Strategy::Value
        } else {
            Strategy::ArrayOfTables
        })
    }
}

macro_rules! array_probe_like {
    ($($trait:ident :: $method:ident),*) => {
        $(impl ser::$trait for ArrayProbe {
            type Ok = std::convert::Infallible;
            type Error = Strategy;

            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Strategy> {
                self.element(value)
            }

            fn end(self) -> Result<Self::Ok, Strategy> {
                self.finish()
            }
        })*
    };
}

array_probe_like!(
    SerializeSeq::serialize_element,
    SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field
);

/// A date-time struct is written inline like any value.
struct DatetimeProbe;

impl ser::SerializeStruct for DatetimeProbe {
    type Ok = std::convert::Infallible;
    type Error = Strategy;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        _key: &'static str,
        _value: &T,
    ) -> Result<(), Strategy> {
        Ok(())
    }

    fn end(self) -> Result<Self::Ok, Strategy> {
        Err(Strategy::Value)
    }
}
