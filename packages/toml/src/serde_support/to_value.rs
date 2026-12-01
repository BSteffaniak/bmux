//! Converting serializable values into [`Value`]s.

use serde::ser::{self, Serialize};

use super::SerializeError;
use super::datetime::{DatetimeCollector, is_datetime};
use crate::{Table, Value};

pub(super) struct ValueSerializer;

fn convert<T: Serialize + ?Sized>(value: &T) -> Result<Value, SerializeError> {
    value.serialize(ValueSerializer)
}

fn single_entry(key: &str, value: Value) -> Value {
    let mut table = Table::new();
    table.insert(key.to_owned(), value);
    Value::Table(table)
}

macro_rules! integers {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(fn $method(self, value: $ty) -> Result<Value, SerializeError> {
            Ok(Value::Integer(value.into()))
        })*
    };
}

impl ser::Serializer for ValueSerializer {
    type Ok = Value;
    type Error = SerializeError;
    type SerializeSeq = ArrayBuilder;
    type SerializeTuple = ArrayBuilder;
    type SerializeTupleStruct = ArrayBuilder;
    type SerializeTupleVariant = Variant<ArrayBuilder>;
    type SerializeMap = TableBuilder;
    type SerializeStruct = TableBuilder;
    type SerializeStructVariant = Variant<TableBuilder>;

    fn serialize_bool(self, value: bool) -> Result<Value, SerializeError> {
        Ok(Value::Boolean(value))
    }

    integers!(
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
    );

    fn serialize_u64(self, value: u64) -> Result<Value, SerializeError> {
        i64::try_from(value)
            .map(Value::Integer)
            .map_err(|_| ser::Error::custom("u64 value was too large"))
    }

    fn serialize_f32(self, value: f32) -> Result<Value, SerializeError> {
        self.serialize_f64(f64::from(value))
    }

    fn serialize_f64(self, value: f64) -> Result<Value, SerializeError> {
        // A NaN's sign is rarely intended; `-nan` would surprise readers.
        Ok(Value::Float(if value.is_nan() {
            value.abs()
        } else {
            value
        }))
    }

    fn serialize_char(self, value: char) -> Result<Value, SerializeError> {
        Ok(Value::String(value.to_string()))
    }

    fn serialize_str(self, value: &str) -> Result<Value, SerializeError> {
        Ok(Value::String(value.to_owned()))
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<Value, SerializeError> {
        Ok(Value::Array(
            value
                .iter()
                .map(|&byte| Value::Integer(byte.into()))
                .collect(),
        ))
    }

    fn serialize_unit(self) -> Result<Value, SerializeError> {
        Err(SerializeError::unsupported_type(Some("unit")))
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<Value, SerializeError> {
        Err(SerializeError::unsupported_type(Some(name)))
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<Value, SerializeError> {
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Value, SerializeError> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Value, SerializeError> {
        Ok(single_entry(variant, value.serialize(self)?))
    }

    fn serialize_none(self) -> Result<Value, SerializeError> {
        Err(SerializeError::unsupported_none())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Value, SerializeError> {
        value.serialize(self)
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<ArrayBuilder, SerializeError> {
        Ok(ArrayBuilder {
            items: Vec::with_capacity(len.unwrap_or(0)),
        })
    }

    fn serialize_tuple(self, len: usize) -> Result<ArrayBuilder, SerializeError> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<ArrayBuilder, SerializeError> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Variant<ArrayBuilder>, SerializeError> {
        Ok(Variant {
            variant,
            inner: ArrayBuilder {
                items: Vec::with_capacity(len),
            },
        })
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<TableBuilder, SerializeError> {
        Ok(TableBuilder::default())
    }

    fn serialize_struct(
        self,
        name: &'static str,
        _len: usize,
    ) -> Result<TableBuilder, SerializeError> {
        Ok(TableBuilder {
            datetime: is_datetime(name).then(DatetimeCollector::default),
            ..TableBuilder::default()
        })
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Variant<TableBuilder>, SerializeError> {
        Ok(Variant {
            variant,
            inner: TableBuilder::default(),
        })
    }
}

pub(super) struct ArrayBuilder {
    items: Vec<Value>,
}

macro_rules! array_builder_like {
    ($($trait:ident :: $method:ident),*) => {
        $(impl ser::$trait for ArrayBuilder {
            type Ok = Value;
            type Error = SerializeError;

            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
                self.items.push(convert(value)?);
                Ok(())
            }

            fn end(self) -> Result<Value, SerializeError> {
                Ok(Value::Array(self.items))
            }
        })*
    };
}

array_builder_like!(
    SerializeSeq::serialize_element,
    SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field
);

/// Builds a table; `None` values are left out, keys must be strings. A date-time's struct
/// disguise becomes a date-time value.
#[derive(Default)]
pub(super) struct TableBuilder {
    table: Table,
    pending_key: Option<String>,
    datetime: Option<DatetimeCollector>,
}

impl TableBuilder {
    fn string_key<T: Serialize + ?Sized>(key: &T) -> Result<String, SerializeError> {
        match convert(key)? {
            Value::String(key) => Ok(key),
            _ => Err(SerializeError::key_not_string()),
        }
    }

    fn insert<T: Serialize + ?Sized>(
        &mut self,
        key: String,
        value: &T,
    ) -> Result<(), SerializeError> {
        match convert(value) {
            Ok(value) => {
                self.table.insert(key, value);
                Ok(())
            }
            Err(error) if error.is_unsupported_none() => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl ser::SerializeMap for TableBuilder {
    type Ok = Value;
    type Error = SerializeError;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), SerializeError> {
        self.pending_key = Some(Self::string_key(key)?);
        Ok(())
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        let key = self
            .pending_key
            .take()
            .expect("serde sends a key before its value");
        self.insert(key, value)
    }

    fn serialize_entry<K: Serialize + ?Sized, V: Serialize + ?Sized>(
        &mut self,
        key: &K,
        value: &V,
    ) -> Result<(), SerializeError> {
        let key = Self::string_key(key)?;
        self.insert(key, value)
    }

    fn end(self) -> Result<Value, SerializeError> {
        Ok(Value::Table(self.table))
    }
}

impl ser::SerializeStruct for TableBuilder {
    type Ok = Value;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerializeError> {
        match &mut self.datetime {
            Some(collector) => Ok(collector.field(key, value)?),
            None => ser::SerializeMap::serialize_entry(self, key, value),
        }
    }

    fn end(self) -> Result<Value, SerializeError> {
        match self.datetime {
            Some(collector) => Ok(Value::Datetime(collector.finish()?)),
            None => ser::SerializeMap::end(self),
        }
    }
}

/// An externally tagged variant: `{ variant = inner }`.
pub(super) struct Variant<T> {
    variant: &'static str,
    inner: T,
}

impl ser::SerializeTupleVariant for Variant<ArrayBuilder> {
    type Ok = Value;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerializeError> {
        ser::SerializeSeq::serialize_element(&mut self.inner, value)
    }

    fn end(self) -> Result<Value, SerializeError> {
        Ok(single_entry(
            self.variant,
            ser::SerializeSeq::end(self.inner)?,
        ))
    }
}

impl ser::SerializeStructVariant for Variant<TableBuilder> {
    type Ok = Value;
    type Error = SerializeError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerializeError> {
        ser::SerializeStruct::serialize_field(&mut self.inner, key, value)
    }

    fn end(self) -> Result<Value, SerializeError> {
        Ok(single_entry(
            self.variant,
            ser::SerializeStruct::end(self.inner)?,
        ))
    }
}
