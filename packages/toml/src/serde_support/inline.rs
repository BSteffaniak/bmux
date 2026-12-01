//! Serializing values inline (`[1, 2]`, `{ a = 1 }`), as they appear after `key = `.

use std::fmt::Write as _;

use serde::ser::{self, Impossible, Serialize};

use super::SerializeError;
use super::datetime::{DatetimeCollector, is_datetime};
use crate::write::{write_float, write_float32, write_key, write_string};

/// Arrays with two or more elements go one element per line in pretty output.
#[derive(Copy, Clone, Default)]
pub(super) struct Style {
    pub(super) multiline_arrays: bool,
}

/// Writes one value inline into `out`.
pub(super) struct InlineSerializer<'d> {
    pub(super) out: &'d mut String,
    pub(super) style: Style,
}

impl<'d> InlineSerializer<'d> {
    pub(super) const fn new(out: &'d mut String, style: Style) -> Self {
        Self { out, style }
    }

    fn done(self) -> Result<&'d mut String, SerializeError> {
        Ok(self.out)
    }

    fn display(self, value: impl std::fmt::Display) -> Result<&'d mut String, SerializeError> {
        write!(self.out, "{value}")?;
        self.done()
    }
}

/// Opens `{ variant = ` for an externally tagged enum variant.
fn open_variant(out: &mut String, variant: &str) {
    out.push_str("{ ");
    write_key(out, variant);
    out.push_str(" = ");
}

impl<'d> ser::Serializer for InlineSerializer<'d> {
    type Ok = &'d mut String;
    type Error = SerializeError;
    type SerializeSeq = ArraySerializer<'d>;
    type SerializeTuple = ArraySerializer<'d>;
    type SerializeTupleStruct = ArraySerializer<'d>;
    type SerializeTupleVariant = TupleVariantSerializer<'d>;
    type SerializeMap = MapSerializer<'d>;
    type SerializeStruct = MapSerializer<'d>;
    type SerializeStructVariant = StructVariantSerializer<'d>;

    fn serialize_bool(self, value: bool) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_i8(self, value: i8) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_i16(self, value: i16) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_i32(self, value: i32) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_i64(self, value: i64) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_i128(self, value: i128) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_u8(self, value: u8) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_u16(self, value: u16) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_u32(self, value: u32) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_u64(self, value: u64) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_u128(self, value: u128) -> Result<Self::Ok, SerializeError> {
        self.display(value)
    }

    fn serialize_f32(self, value: f32) -> Result<Self::Ok, SerializeError> {
        // A NaN's sign is rarely intended; `-nan` would surprise readers.
        write_float32(self.out, if value.is_nan() { value.abs() } else { value });
        self.done()
    }

    fn serialize_f64(self, value: f64) -> Result<Self::Ok, SerializeError> {
        write_float(self.out, if value.is_nan() { value.abs() } else { value });
        self.done()
    }

    fn serialize_char(self, value: char) -> Result<Self::Ok, SerializeError> {
        write_string(self.out, value.encode_utf8(&mut [0; 4]));
        self.done()
    }

    fn serialize_str(self, value: &str) -> Result<Self::Ok, SerializeError> {
        write_string(self.out, value);
        self.done()
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<Self::Ok, SerializeError> {
        value.serialize(self)
    }

    fn serialize_none(self) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_none())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Self::Ok, SerializeError> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_type(Some("unit")))
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, SerializeError> {
        Err(SerializeError::unsupported_type(Some(name)))
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, SerializeError> {
        self.serialize_str(variant)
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
        value: &T,
    ) -> Result<Self::Ok, SerializeError> {
        open_variant(self.out, variant);
        let out = value.serialize(InlineSerializer::new(self.out, self.style))?;
        out.push_str(" }");
        Ok(out)
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, SerializeError> {
        Ok(ArraySerializer::open(self.out, self.style, len))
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
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, SerializeError> {
        open_variant(self.out, variant);
        Ok(TupleVariantSerializer {
            array: ArraySerializer::open(self.out, self.style, Some(len)),
        })
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, SerializeError> {
        Ok(MapSerializer::Table(TableSerializer::open(
            self.out, self.style,
        )))
    }

    fn serialize_struct(
        self,
        name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, SerializeError> {
        if is_datetime(name) {
            Ok(MapSerializer::Datetime {
                out: self.out,
                collector: DatetimeCollector::default(),
            })
        } else {
            self.serialize_map(None)
        }
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, SerializeError> {
        open_variant(self.out, variant);
        Ok(StructVariantSerializer {
            table: TableSerializer::open(self.out, self.style),
        })
    }
}

/// `[a, b]`, or one element per line when pretty.
pub(super) struct ArraySerializer<'d> {
    out: &'d mut String,
    seen_value: bool,
    style: Style,
    len: Option<usize>,
}

impl<'d> ArraySerializer<'d> {
    fn open(out: &'d mut String, style: Style, len: Option<usize>) -> Self {
        out.push('[');
        Self {
            out,
            seen_value: false,
            style,
            len,
        }
    }

    fn multiline(&self) -> bool {
        self.style.multiline_arrays && 2 <= self.len.unwrap_or(usize::MAX)
    }

    fn element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        if self.multiline() {
            self.out.push_str("\n    ");
        } else if self.seen_value {
            self.out.push_str(", ");
        }
        self.seen_value = true;
        value.serialize(InlineSerializer::new(self.out, self.style))?;
        if self.multiline() {
            self.out.push(',');
        }
        Ok(())
    }

    fn close(self) -> Result<&'d mut String, SerializeError> {
        if self.multiline() && self.seen_value {
            self.out.push('\n');
        }
        self.out.push(']');
        Ok(self.out)
    }
}

macro_rules! array_like {
    ($($trait:ident :: $method:ident),*) => {
        $(impl<'d> ser::$trait for ArraySerializer<'d> {
            type Ok = &'d mut String;
            type Error = SerializeError;

            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
                self.element(value)
            }

            fn end(self) -> Result<Self::Ok, SerializeError> {
                self.close()
            }
        })*
    };
}

array_like!(
    SerializeSeq::serialize_element,
    SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field
);

pub(super) struct TupleVariantSerializer<'d> {
    array: ArraySerializer<'d>,
}

impl<'d> ser::SerializeTupleVariant for TupleVariantSerializer<'d> {
    type Ok = &'d mut String;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        self.array.element(value)
    }

    fn end(self) -> Result<Self::Ok, SerializeError> {
        let out = self.array.close()?;
        out.push_str(" }");
        Ok(out)
    }
}

/// A map or struct: an inline table, or a date-time in its struct disguise.
pub(super) enum MapSerializer<'d> {
    Datetime {
        out: &'d mut String,
        collector: DatetimeCollector,
    },
    Table(TableSerializer<'d>),
}

impl<'d> ser::SerializeMap for MapSerializer<'d> {
    type Ok = &'d mut String;
    type Error = SerializeError;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), SerializeError> {
        match self {
            Self::Datetime { .. } => unreachable!("date-times serialize as structs"),
            Self::Table(table) => table.key(key),
        }
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        match self {
            Self::Datetime { .. } => unreachable!("date-times serialize as structs"),
            Self::Table(table) => table.value(value),
        }
    }

    fn end(self) -> Result<Self::Ok, SerializeError> {
        match self {
            Self::Datetime { .. } => unreachable!("date-times serialize as structs"),
            Self::Table(table) => table.close(),
        }
    }
}

impl<'d> ser::SerializeStruct for MapSerializer<'d> {
    type Ok = &'d mut String;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerializeError> {
        match self {
            Self::Datetime { collector, .. } => Ok(collector.field(key, value)?),
            Self::Table(table) => table.field(key, value),
        }
    }

    fn end(self) -> Result<Self::Ok, SerializeError> {
        match self {
            Self::Datetime { out, collector } => {
                let datetime = collector.finish()?;
                write!(out, "{datetime}")?;
                Ok(out)
            }
            Self::Table(table) => table.close(),
        }
    }
}

/// `{ a = 1, b = 2 }`; `None` fields are left out.
pub(super) struct TableSerializer<'d> {
    out: &'d mut String,
    seen_value: bool,
    pending_key: Option<String>,
    style: Style,
}

impl<'d> TableSerializer<'d> {
    fn open(out: &'d mut String, style: Style) -> Self {
        out.push('{');
        Self {
            out,
            seen_value: false,
            pending_key: None,
            style,
        }
    }

    fn key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), SerializeError> {
        let mut encoded = String::new();
        key.serialize(KeySerializer { out: &mut encoded })?;
        self.pending_key = Some(encoded);
        Ok(())
    }

    fn value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        let key = self
            .pending_key
            .take()
            .expect("serde sends a key before its value");
        self.entry(
            |out| {
                out.push_str(&key);
                Ok(())
            },
            value,
        )
    }

    fn field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerializeError> {
        let mut encoded = String::new();
        let mut is_none = false;
        let result = value
            .serialize(FieldSerializer::new(&mut encoded, &mut is_none, self.style))
            .map(|_| ());
        match result {
            Ok(_) => {
                self.separator();
                write_key(self.out, key);
                self.out.push_str(" = ");
                self.out.push_str(&encoded);
                Ok(())
            }
            Err(error) if error.is_unsupported_none() && is_none => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn entry<T: Serialize + ?Sized>(
        &mut self,
        write_key: impl FnOnce(&mut String) -> Result<(), SerializeError>,
        value: &T,
    ) -> Result<(), SerializeError> {
        let mut encoded = String::new();
        let mut is_none = false;
        let result = value
            .serialize(FieldSerializer::new(&mut encoded, &mut is_none, self.style))
            .map(|_| ());
        match result {
            Ok(_) => {
                self.separator();
                write_key(self.out)?;
                self.out.push_str(" = ");
                self.out.push_str(&encoded);
                Ok(())
            }
            Err(error) => {
                // A key error still wins over an omitted or failed value.
                encoded.clear();
                write_key(&mut encoded)?;
                if error.is_unsupported_none() && is_none {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    fn separator(&mut self) {
        if self.seen_value {
            self.out.push(',');
        }
        self.seen_value = true;
        self.out.push(' ');
    }

    fn close(self) -> Result<&'d mut String, SerializeError> {
        if self.seen_value {
            self.out.push(' ');
        }
        self.out.push('}');
        Ok(self.out)
    }
}

impl<'d> ser::SerializeMap for TableSerializer<'d> {
    type Ok = &'d mut String;
    type Error = SerializeError;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), SerializeError> {
        self.key(key)
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        self.value(value)
    }

    fn serialize_entry<K: Serialize + ?Sized, V: Serialize + ?Sized>(
        &mut self,
        key: &K,
        value: &V,
    ) -> Result<(), SerializeError> {
        self.entry(|out| key.serialize(KeySerializer { out }), value)
    }

    fn end(self) -> Result<Self::Ok, SerializeError> {
        self.close()
    }
}

pub(super) struct StructVariantSerializer<'d> {
    table: TableSerializer<'d>,
}

impl<'d> ser::SerializeStructVariant for StructVariantSerializer<'d> {
    type Ok = &'d mut String;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerializeError> {
        self.table.field(key, value)
    }

    fn end(self) -> Result<Self::Ok, SerializeError> {
        let out = self.table.close()?;
        out.push_str(" }");
        Ok(out)
    }
}

/// A table field's value: like [`InlineSerializer`], but notes a `None` so the field can be
/// left out instead of failing.
struct FieldSerializer<'d> {
    out: &'d mut String,
    is_none: &'d mut bool,
    style: Style,
}

impl<'d> FieldSerializer<'d> {
    const fn new(out: &'d mut String, is_none: &'d mut bool, style: Style) -> Self {
        Self {
            out,
            is_none,
            style,
        }
    }

    const fn inline(self) -> InlineSerializer<'d> {
        InlineSerializer::new(self.out, self.style)
    }
}

macro_rules! delegate_scalars {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(fn $method(self, value: $ty) -> Result<Self::Ok, SerializeError> {
            ser::Serializer::$method(self.inline(), value)
        })*
    };
}

impl<'d> ser::Serializer for FieldSerializer<'d> {
    type Ok = &'d mut String;
    type Error = SerializeError;
    type SerializeSeq = ArraySerializer<'d>;
    type SerializeTuple = ArraySerializer<'d>;
    type SerializeTupleStruct = ArraySerializer<'d>;
    type SerializeTupleVariant = TupleVariantSerializer<'d>;
    type SerializeMap = MapSerializer<'d>;
    type SerializeStruct = MapSerializer<'d>;
    type SerializeStructVariant = StructVariantSerializer<'d>;

    delegate_scalars!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
        serialize_unit_struct(&'static str),
    );

    fn serialize_none(self) -> Result<Self::Ok, SerializeError> {
        *self.is_none = true;
        Err(SerializeError::unsupported_none())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Self::Ok, SerializeError> {
        value.serialize(self.inline())
    }

    fn serialize_unit(self) -> Result<Self::Ok, SerializeError> {
        ser::Serializer::serialize_unit(self.inline())
    }

    fn serialize_unit_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, SerializeError> {
        ser::Serializer::serialize_unit_variant(self.inline(), name, index, variant)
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
        name: &'static str,
        index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok, SerializeError> {
        ser::Serializer::serialize_newtype_variant(self.inline(), name, index, variant, value)
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, SerializeError> {
        ser::Serializer::serialize_seq(self.inline(), len)
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, SerializeError> {
        ser::Serializer::serialize_tuple(self.inline(), len)
    }

    fn serialize_tuple_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, SerializeError> {
        ser::Serializer::serialize_tuple_struct(self.inline(), name, len)
    }

    fn serialize_tuple_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, SerializeError> {
        ser::Serializer::serialize_tuple_variant(self.inline(), name, index, variant, len)
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, SerializeError> {
        ser::Serializer::serialize_map(self.inline(), len)
    }

    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, SerializeError> {
        ser::Serializer::serialize_struct(self.inline(), name, len)
    }

    fn serialize_struct_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant, SerializeError> {
        ser::Serializer::serialize_struct_variant(self.inline(), name, index, variant, len)
    }
}

/// Writes a map key; strings, integers, booleans, chars and unit variants are accepted.
pub(super) struct KeySerializer<'d> {
    pub(super) out: &'d mut String,
}

impl KeySerializer<'_> {
    fn write(self, key: &str) -> Result<(), SerializeError> {
        write_key(self.out, key);
        Ok(())
    }
}

macro_rules! display_keys {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(fn $method(self, value: $ty) -> Result<(), SerializeError> {
            self.write(&value.to_string())
        })*
    };
}

macro_rules! reject_keys {
    ($($method:ident($($arg:ty),*)),* $(,)?) => {
        $(fn $method(self, $(_: $arg),*) -> Result<(), SerializeError> {
            Err(SerializeError::key_not_string())
        })*
    };
}

impl ser::Serializer for KeySerializer<'_> {
    type Ok = ();
    type Error = SerializeError;
    type SerializeSeq = Impossible<(), SerializeError>;
    type SerializeTuple = Impossible<(), SerializeError>;
    type SerializeTupleStruct = Impossible<(), SerializeError>;
    type SerializeTupleVariant = Impossible<(), SerializeError>;
    type SerializeMap = Impossible<(), SerializeError>;
    type SerializeStruct = Impossible<(), SerializeError>;
    type SerializeStructVariant = Impossible<(), SerializeError>;

    display_keys!(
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
    );

    reject_keys!(
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_bytes(&[u8]),
        serialize_none(),
        serialize_unit(),
        serialize_unit_struct(&'static str),
    );

    fn serialize_char(self, value: char) -> Result<(), SerializeError> {
        self.write(value.encode_utf8(&mut [0; 4]))
    }

    fn serialize_str(self, value: &str) -> Result<(), SerializeError> {
        self.write(value)
    }

    fn serialize_some<T: Serialize + ?Sized>(self, _value: &T) -> Result<(), SerializeError> {
        Err(SerializeError::key_not_string())
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<(), SerializeError> {
        self.write(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), SerializeError> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<(), SerializeError> {
        Err(SerializeError::key_not_string())
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, SerializeError> {
        Err(SerializeError::key_not_string())
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, SerializeError> {
        Err(SerializeError::key_not_string())
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, SerializeError> {
        Err(SerializeError::key_not_string())
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, SerializeError> {
        Err(SerializeError::key_not_string())
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, SerializeError> {
        Err(SerializeError::key_not_string())
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, SerializeError> {
        Err(SerializeError::key_not_string())
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, SerializeError> {
        Err(SerializeError::key_not_string())
    }
}
