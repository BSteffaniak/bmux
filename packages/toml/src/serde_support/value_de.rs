//! [`Value`] as a serde data type and as a source to deserialize other types from.

use std::collections::btree_map;
use std::fmt;

use serde::de::{
    self, DeserializeSeed, EnumAccess, IntoDeserializer, MapAccess, SeqAccess, VariantAccess,
    Visitor,
};
use serde::{Serialize, forward_to_deserialize_any};

use super::datetime::{DatetimeDeserializer, FirstKey, first_key, is_datetime};
use crate::{Error, Table, Value};

impl Serialize for Value {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::String(text) => serializer.serialize_str(text),
            Self::Integer(number) => serializer.serialize_i64(*number),
            Self::Float(number) => serializer.serialize_f64(*number),
            Self::Boolean(flag) => serializer.serialize_bool(*flag),
            Self::Datetime(datetime) => datetime.serialize(serializer),
            Self::Array(items) => items.serialize(serializer),
            Self::Table(table) => table.serialize(serializer),
        }
    }
}

impl<'de> de::Deserialize<'de> for Value {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid TOML value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Boolean(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Integer(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        i64::try_from(value)
            .map(Value::Integer)
            .map_err(|_| de::Error::custom("u64 value was too large"))
    }

    fn visit_u32<E>(self, value: u32) -> Result<Value, E> {
        Ok(Value::Integer(value.into()))
    }

    fn visit_i32<E>(self, value: i32) -> Result<Value, E> {
        Ok(Value::Integer(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Value::Float(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.into()))
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_some<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        de::Deserialize::deserialize(deserializer)
    }

    fn visit_seq<V: SeqAccess<'de>>(self, mut seq: V) -> Result<Value, V::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<V: MapAccess<'de>>(self, mut map: V) -> Result<Value, V::Error> {
        let key = match first_key(&mut map)? {
            Some(FirstKey::Datetime(datetime)) => return Ok(Value::Datetime(datetime)),
            None => return Ok(Value::Table(Table::new())),
            Some(FirstKey::Key(key)) => key,
        };
        let mut table = Table::new();
        table.insert(key, map.next_value()?);
        while let Some(key) = map.next_key::<String>()? {
            match table.entry(key) {
                btree_map::Entry::Vacant(vacant) => {
                    vacant.insert(map.next_value()?);
                }
                btree_map::Entry::Occupied(occupied) => {
                    return Err(de::Error::custom(format!(
                        "duplicate key: `{}`",
                        occupied.key()
                    )));
                }
            }
        }
        Ok(Value::Table(table))
    }
}

impl<'de> de::Deserializer<'de> for Value {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self {
            Self::Boolean(flag) => visitor.visit_bool(flag),
            Self::Integer(number) => visitor.visit_i64(number),
            Self::Float(number) => visitor.visit_f64(number),
            Self::String(text) => visitor.visit_string(text),
            Self::Datetime(datetime) => visitor.visit_string(datetime.to_string()),
            Self::Array(items) => {
                let len = items.len();
                let mut elements = Elements {
                    items: items.into_iter(),
                };
                let value = visitor.visit_seq(&mut elements)?;
                if elements.items.len() == 0 {
                    Ok(value)
                } else {
                    Err(de::Error::invalid_length(len, &"fewer elements in array"))
                }
            }
            Self::Table(table) => {
                let len = table.len();
                let mut entries = Entries::new(table);
                let value = visitor.visit_map(&mut entries)?;
                if entries.entries.len() == 0 {
                    Ok(value)
                } else {
                    Err(de::Error::invalid_length(len, &"fewer elements in map"))
                }
            }
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self {
            Self::String(variant) => visitor.visit_enum(variant.into_deserializer()),
            Self::Table(table) => match table.len() {
                0 => Err(Error::custom(
                    "wanted exactly 1 element, found 0 elements",
                    None,
                )),
                1 => visitor.visit_enum(Entries::new(table)),
                _ => Err(Error::custom(
                    "wanted exactly 1 element, more than 1 element",
                    None,
                )),
            },
            _ => Err(de::Error::invalid_type(
                de::Unexpected::UnitVariant,
                &"string only",
            )),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self {
            Self::Datetime(datetime) if is_datetime(name) => {
                visitor.visit_map(DatetimeDeserializer::new(datetime))
            }
            value => value.deserialize_any(visitor),
        }
    }

    forward_to_deserialize_any! {
        bool u8 u16 u32 u64 i8 i16 i32 i64 f32 f64 char str string unit seq
        bytes byte_buf map unit_struct tuple_struct tuple ignored_any identifier
    }
}

impl IntoDeserializer<'_, Error> for Value {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

struct Elements {
    items: std::vec::IntoIter<Value>,
}

impl<'de> SeqAccess<'de> for Elements {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        self.items
            .next()
            .map(|item| seed.deserialize(item))
            .transpose()
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.items.len())
    }
}

struct Entries {
    entries: btree_map::IntoIter<String, Value>,
    pending: Option<(String, Value)>,
}

impl Entries {
    fn new(table: Table) -> Self {
        Self {
            entries: table.into_iter(),
            pending: None,
        }
    }
}

impl<'de> MapAccess<'de> for Entries {
    type Error = Error;

    fn next_key_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        let Some((key, value)) = self.entries.next() else {
            return Ok(None);
        };
        self.pending = Some((key.clone(), value));
        seed.deserialize(Value::String(key)).map(Some)
    }

    fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, Error> {
        let Some((key, value)) = self.pending.take() else {
            return Err(de::Error::custom("value is missing"));
        };
        seed.deserialize(value).map_err(|mut error| {
            error.add_key(key);
            error
        })
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.entries.len())
    }
}

impl<'de> EnumAccess<'de> for Entries {
    type Error = Error;
    type Variant = VariantDeserializer;

    fn variant_seed<V: DeserializeSeed<'de>>(
        mut self,
        seed: V,
    ) -> Result<(V::Value, VariantDeserializer), Error> {
        let Some((key, value)) = self.entries.next() else {
            return Err(de::Error::custom(
                "expected table with exactly 1 entry, found empty table",
            ));
        };
        let variant = seed.deserialize(key.into_deserializer())?;
        Ok((variant, VariantDeserializer { value }))
    }
}

/// The value of a `{ variant = value }` table.
struct VariantDeserializer {
    value: Value,
}

impl VariantDeserializer {
    fn tuple<'de, V: Visitor<'de>>(
        items: Vec<Value>,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        if items.len() == len {
            de::Deserializer::deserialize_seq(items.into_deserializer(), visitor)
        } else {
            Err(de::Error::custom(format!(
                "expected tuple with length {len}"
            )))
        }
    }
}

impl<'de> VariantAccess<'de> for VariantDeserializer {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        match self.value {
            Value::Array(items) if items.is_empty() => Ok(()),
            Value::Array(_) => Err(de::Error::custom("expected empty array")),
            Value::Table(table) if table.is_empty() => Ok(()),
            Value::Table(_) => Err(de::Error::custom("expected empty table")),
            other => Err(de::Error::custom(format!(
                "expected table, found {}",
                other.type_str()
            ))),
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(self.value)
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        match self.value {
            Value::Array(items) => Self::tuple(items, len, visitor),
            Value::Table(table) => {
                let items = table
                    .into_iter()
                    .enumerate()
                    .map(|(index, (key, value))| match key.parse::<usize>() {
                        Ok(position) if position == index => Ok(value),
                        _ => Err(de::Error::custom(format!(
                            "expected table key `{index}`, but was `{key}`"
                        ))),
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                Self::tuple(items, len, visitor)
            }
            other => Err(de::Error::custom(format!(
                "expected table, found {}",
                other.type_str()
            ))),
        }
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_struct(self.value, "", fields, visitor)
    }
}
