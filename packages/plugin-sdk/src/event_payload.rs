//! Payload types of the host event bus and their schema identities.
//!
//! An event bus channel carries one payload type. In-process, the bus checks
//! that type exactly; across a serialized boundary (a dynamic plugin's
//! remote bus, a serialized subscriber of a typed channel) the Rust type is
//! not available, so each side names the payload's *schema* instead and the
//! bus refuses a mismatch rather than guessing from the shape of the JSON.
//!
//! BPDL generates an implementation for every type a schema declares, with a
//! schema identity of `<plugin-id>/<interface>#<type>@<digest>`: the digest
//! is the SHA-256 of the type's canonical wire definition and everything it
//! reaches, so a changed definition is a different schema. Hand-written
//! payload types declare a stable name and bump its version when their wire
//! form changes.

use serde::{Serialize, de::DeserializeOwned};

/// A value that can travel on a host event bus channel, in-process and
/// serialized (as JSON).
pub trait EventPayload: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// Identity of this type's wire schema. Two payload types are
    /// interchangeable on the bus exactly when their schemas are equal.
    const SCHEMA: &'static str;

    /// Encode a value for serialized publication (the input of the bus's
    /// `emit_from_bytes`). JSON unless the type has its own wire form.
    ///
    /// # Errors
    /// The value does not serialize.
    fn to_wire(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(self).map_err(|error| error.to_string())
    }

    /// Decode a serialized publication; the inverse of [`Self::to_wire`].
    ///
    /// # Errors
    /// The bytes are not a value of this type.
    fn from_wire(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|error| error.to_string())
    }
}

/// Schema of [`EventBytes`].
pub const EVENT_BYTES_SCHEMA: &str = "bytes";

/// An opaque binary payload, decoded by its subscribers.
///
/// It is published as its raw bytes: for channels whose producers already
/// have a binary wire format (they publish it with the bus's
/// `emit_from_bytes`). Serialized subscribers see it as a JSON array of
/// bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct EventBytes(pub Vec<u8>);

impl EventPayload for EventBytes {
    const SCHEMA: &'static str = EVENT_BYTES_SCHEMA;

    fn to_wire(&self) -> Result<Vec<u8>, String> {
        Ok(self.0.clone())
    }

    fn from_wire(bytes: &[u8]) -> Result<Self, String> {
        Ok(Self(bytes.to_vec()))
    }
}

/// Schema of an untyped JSON channel: any JSON value, no further contract.
pub const JSON_VALUE_SCHEMA: &str = "json";

impl EventPayload for serde_json::Value {
    const SCHEMA: &'static str = JSON_VALUE_SCHEMA;
}

macro_rules! primitive_payloads {
    ($($ty:ty => $schema:literal),* $(,)?) => {
        $(impl EventPayload for $ty {
            const SCHEMA: &'static str = $schema;
        })*
    };
}

primitive_payloads! {
    bool => "bool",
    u8 => "u8",
    u16 => "u16",
    u32 => "u32",
    u64 => "u64",
    i8 => "s8",
    i16 => "s16",
    i32 => "s32",
    i64 => "s64",
    f32 => "f32",
    f64 => "f64",
    String => "string",
    () => "unit",
}
