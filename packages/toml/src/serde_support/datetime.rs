//! Date-times through serde: a [`Datetime`] travels as a one-field struct with a reserved
//! name, so TOML's (de)serializers can tell it apart from tables and strings.

use std::fmt;

use serde::de::{self, DeserializeSeed, IntoDeserializer, MapAccess, Visitor};
use serde::ser::{self, Impossible, SerializeStruct};

use crate::{Datetime, DatetimeParseError};

// The reserved names are visible when a date-time is converted to a [`crate::Value`] by
// [`super::to_value`] (which keeps the struct disguise, as TOML tooling always has).
const NAME: &str = "$__toml_private_Datetime";
const FIELD: &str = "$__toml_private_datetime";

pub(super) fn is_datetime(name: &str) -> bool {
    name == NAME
}

impl ser::Serialize for Datetime {
    fn serialize<S: ser::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct(NAME, 1)?;
        state.serialize_field(FIELD, &self.to_string())?;
        state.end()
    }
}

impl<'de> de::Deserialize<'de> for Datetime {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DatetimeVisitor;

        impl<'de> Visitor<'de> for DatetimeVisitor {
            type Value = Datetime;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a TOML datetime")
            }

            fn visit_map<V: MapAccess<'de>>(self, mut map: V) -> Result<Datetime, V::Error> {
                if map.next_key::<DatetimeKey>()?.is_none() {
                    return Err(de::Error::custom("datetime key not found"));
                }
                Ok(map.next_value::<DatetimeFromString>()?.0)
            }
        }

        deserializer.deserialize_struct(NAME, &[FIELD], DatetimeVisitor)
    }
}

/// The reserved field name, rejecting anything else.
struct DatetimeKey;

impl<'de> de::Deserialize<'de> for DatetimeKey {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;

        impl Visitor<'_> for FieldVisitor {
            type Value = ();

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a valid datetime field")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<(), E> {
                if text == FIELD {
                    Ok(())
                } else {
                    Err(de::Error::custom("expected field with custom name"))
                }
            }
        }

        deserializer.deserialize_identifier(FieldVisitor)?;
        Ok(Self)
    }
}

/// A date-time spelled as a string.
pub(super) struct DatetimeFromString(pub(super) Datetime);

impl<'de> de::Deserialize<'de> for DatetimeFromString {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TextVisitor;

        impl Visitor<'_> for TextVisitor {
            type Value = DatetimeFromString;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("string containing a datetime")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<DatetimeFromString, E> {
                text.parse()
                    .map(DatetimeFromString)
                    .map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(TextVisitor)
    }
}

/// Presents a [`Datetime`] as the one-field struct its `Deserialize` expects.
pub(super) struct DatetimeDeserializer<E> {
    datetime: Option<Datetime>,
    error: std::marker::PhantomData<E>,
}

impl<E> DatetimeDeserializer<E> {
    pub(super) const fn new(datetime: Datetime) -> Self {
        Self {
            datetime: Some(datetime),
            error: std::marker::PhantomData,
        }
    }
}

impl<'de, E: de::Error> MapAccess<'de> for DatetimeDeserializer<E> {
    type Error = E;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, E> {
        if self.datetime.is_some() {
            seed.deserialize(de::value::BorrowedStrDeserializer::new(FIELD))
                .map(Some)
        } else {
            Ok(None)
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, E> {
        let datetime = self
            .datetime
            .take()
            .expect("serde asks for a value only after its key");
        seed.deserialize(datetime.to_string().into_deserializer())
    }

    fn size_hint(&self) -> Option<usize> {
        Some(usize::from(self.datetime.is_some()))
    }
}

/// The first key of a map that may be a date-time: the date-time itself, or a table key.
pub(super) enum FirstKey {
    Datetime(Datetime),
    Key(String),
}

pub(super) fn first_key<'de, M: MapAccess<'de>>(map: &mut M) -> Result<Option<FirstKey>, M::Error> {
    let mut key = None;
    if map
        .next_key_seed(DatetimeOrKey { key: &mut key })?
        .is_none()
    {
        return Ok(None);
    }
    Ok(Some(match key {
        Some(key) => FirstKey::Key(key),
        None => FirstKey::Datetime(map.next_value::<DatetimeFromString>()?.0),
    }))
}

struct DatetimeOrKey<'k> {
    key: &'k mut Option<String>,
}

impl<'de> DeserializeSeed<'de> for DatetimeOrKey<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl Visitor<'_> for DatetimeOrKey<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string key")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<(), E> {
        *self.key = (text != FIELD).then(|| text.to_owned());
        Ok(())
    }

    fn visit_string<E: de::Error>(self, text: String) -> Result<(), E> {
        *self.key = (text != FIELD).then_some(text);
        Ok(())
    }
}

/// Why a date-time struct could not be serialized.
pub(super) enum DatetimeSerializeError {
    InvalidFormat(DatetimeParseError),
    InvalidProtocol,
}

impl ser::Error for DatetimeSerializeError {
    fn custom<T: fmt::Display>(_message: T) -> Self {
        Self::InvalidProtocol
    }
}

impl fmt::Display for DatetimeSerializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat(error) => error.fmt(f),
            Self::InvalidProtocol => f.write_str("invalid serialization protocol"),
        }
    }
}

impl fmt::Debug for DatetimeSerializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for DatetimeSerializeError {}

impl From<DatetimeSerializeError> for super::SerializeError {
    fn from(error: DatetimeSerializeError) -> Self {
        match error {
            DatetimeSerializeError::InvalidFormat(error) => ser::Error::custom(error),
            DatetimeSerializeError::InvalidProtocol => Self::date_invalid(),
        }
    }
}

/// Collects the reserved field of a date-time struct.
#[derive(Default)]
pub(super) struct DatetimeCollector {
    datetime: Option<Datetime>,
}

impl DatetimeCollector {
    pub(super) fn field<T: ser::Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), DatetimeSerializeError> {
        if key == FIELD {
            self.datetime = Some(value.serialize(DatetimeText)?);
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Datetime, DatetimeSerializeError> {
        self.datetime.ok_or(DatetimeSerializeError::InvalidProtocol)
    }
}

/// Accepts only the string spelling of a date-time.
struct DatetimeText;

macro_rules! reject {
    ($($method:ident($($arg:ty),*)),* $(,)?) => {
        $(fn $method(self, $(_: $arg),*) -> Result<Datetime, DatetimeSerializeError> {
            Err(DatetimeSerializeError::InvalidProtocol)
        })*
    };
}

impl ser::Serializer for DatetimeText {
    type Ok = Datetime;
    type Error = DatetimeSerializeError;
    type SerializeSeq = Impossible<Datetime, DatetimeSerializeError>;
    type SerializeTuple = Impossible<Datetime, DatetimeSerializeError>;
    type SerializeTupleStruct = Impossible<Datetime, DatetimeSerializeError>;
    type SerializeTupleVariant = Impossible<Datetime, DatetimeSerializeError>;
    type SerializeMap = Impossible<Datetime, DatetimeSerializeError>;
    type SerializeStruct = Impossible<Datetime, DatetimeSerializeError>;
    type SerializeStructVariant = Impossible<Datetime, DatetimeSerializeError>;

    fn serialize_str(self, text: &str) -> Result<Datetime, DatetimeSerializeError> {
        text.parse().map_err(DatetimeSerializeError::InvalidFormat)
    }

    reject!(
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
        serialize_bytes(&[u8]),
        serialize_none(),
        serialize_unit(),
        serialize_unit_struct(&'static str),
        serialize_unit_variant(&'static str, u32, &'static str),
    );

    fn serialize_some<T: ser::Serialize + ?Sized>(
        self,
        _value: &T,
    ) -> Result<Datetime, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_newtype_struct<T: ser::Serialize + ?Sized>(
        self,
        _name: &'static str,
        _value: &T,
    ) -> Result<Datetime, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_newtype_variant<T: ser::Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<Datetime, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_seq(
        self,
        _len: Option<usize>,
    ) -> Result<Self::SerializeSeq, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_map(
        self,
        _len: Option<usize>,
    ) -> Result<Self::SerializeMap, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, DatetimeSerializeError> {
        Err(DatetimeSerializeError::InvalidProtocol)
    }
}
