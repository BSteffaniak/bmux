//! Reading typed values from TOML and writing them back, through serde.
//!
//! Everything that touches serde lives in this module, so the rest of the crate (parser,
//! value model, writer, document editor) stands on its own.

mod datetime;
mod de;
mod document;
mod inline;
mod model;
mod to_value;
mod value_de;

use std::fmt;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Error, Value};

pub use de::from_str;
pub use model::convert;

/// Serializes `value` as a TOML document.
///
/// # Errors
///
/// When `value` is not a table at the top, or holds something TOML cannot represent (a unit,
/// a map with non-string keys, an integer beyond `i64`/`u64` range...).
pub fn to_string<T: Serialize + ?Sized>(value: &T) -> Result<String, SerializeError> {
    document::to_string(value, false)
}

/// Like [`to_string`], with every array of two or more elements on its own lines.
///
/// # Errors
///
/// As for [`to_string`].
pub fn to_string_pretty<T: Serialize + ?Sized>(value: &T) -> Result<String, SerializeError> {
    document::to_string(value, true)
}

/// Converts any serializable value into a [`Value`]. Date-times (this crate's or another TOML
/// value model's, which share the date-time serde protocol) become [`Value::Datetime`].
///
/// # Errors
///
/// When `value` holds something TOML cannot represent, such as a unit or `None` outside a
/// table, or an integer beyond `i64` range.
pub fn to_value<T: Serialize + ?Sized>(value: &T) -> Result<Value, SerializeError> {
    value.serialize(to_value::ValueSerializer)
}

/// Converts a [`Value`] into any deserializable type.
///
/// # Errors
///
/// When the value does not fit `T`; the error names the path of keys to the problem.
pub fn from_value<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    T::deserialize(value)
}

impl serde::de::Error for Error {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::custom(message, None)
    }
}

/// A value TOML cannot represent.
#[derive(Clone, PartialEq, Eq)]
pub struct SerializeError {
    kind: SerializeErrorKind,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum SerializeErrorKind {
    UnsupportedType(Option<&'static str>),
    UnsupportedNone,
    KeyNotString,
    DateInvalid,
    Custom(String),
}

impl SerializeError {
    const fn new(kind: SerializeErrorKind) -> Self {
        Self { kind }
    }

    const fn unsupported_type(name: Option<&'static str>) -> Self {
        Self::new(SerializeErrorKind::UnsupportedType(name))
    }

    const fn unsupported_none() -> Self {
        Self::new(SerializeErrorKind::UnsupportedNone)
    }

    const fn key_not_string() -> Self {
        Self::new(SerializeErrorKind::KeyNotString)
    }

    const fn date_invalid() -> Self {
        Self::new(SerializeErrorKind::DateInvalid)
    }

    const fn is_unsupported_none(&self) -> bool {
        matches!(self.kind, SerializeErrorKind::UnsupportedNone)
    }
}

impl serde::ser::Error for SerializeError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::new(SerializeErrorKind::Custom(message.to_string()))
    }
}

impl From<fmt::Error> for SerializeError {
    fn from(_: fmt::Error) -> Self {
        Self::new(SerializeErrorKind::Custom(
            "an error occurred when writing a value".to_owned(),
        ))
    }
}

impl fmt::Display for SerializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            SerializeErrorKind::UnsupportedType(Some(name)) => write!(f, "unsupported {name} type"),
            SerializeErrorKind::UnsupportedType(None) => f.write_str("unsupported rust type"),
            SerializeErrorKind::UnsupportedNone => f.write_str("unsupported None value"),
            SerializeErrorKind::KeyNotString => f.write_str("map key was not a string"),
            SerializeErrorKind::DateInvalid => f.write_str("a serialized date was invalid"),
            SerializeErrorKind::Custom(message) => f.write_str(message),
        }
    }
}

impl fmt::Debug for SerializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.kind, f)
    }
}

impl std::error::Error for SerializeError {}
