//! [`U128`]: a `u128` that crosses every serde format as a decimal string.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Deserializer, Visitor};
use serde::ser::Serializer;

/// A `u128` whose serde form is its decimal string (`"340282366920938463463374607431768211455"`)
/// in every format.
///
/// serde passes a bare `u128` to `serialize_u128`, which the bmux codec does not implement and
/// `serde_json::Value` cannot hold above `u64::MAX` (and JavaScript numbers lose precision above
/// 2^53). A decimal string round-trips through all of them, keeps one spelling across JSON and
/// binary frames, and works as a map key.
///
/// Decoding reads that string; self-describing human-readable formats (JSON) also accept a
/// non-negative integer, so `{"n": 5}` and `{"n": "5"}` decode alike.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct U128(pub u128);

impl U128 {
    /// Zero.
    pub const ZERO: Self = Self(0);
    /// The largest value, `u128::MAX`.
    pub const MAX: Self = Self(u128::MAX);

    /// Wrap a value.
    #[must_use]
    pub const fn new(value: u128) -> Self {
        Self(value)
    }

    /// The wrapped value.
    #[must_use]
    pub const fn get(self) -> u128 {
        self.0
    }
}

impl From<u128> for U128 {
    fn from(value: u128) -> Self {
        Self(value)
    }
}

impl From<U128> for u128 {
    fn from(value: U128) -> Self {
        value.0
    }
}

macro_rules! from_narrower {
    ($($ty:ty),*) => {$(
        impl From<$ty> for U128 {
            fn from(value: $ty) -> Self {
                Self(u128::from(value))
            }
        }
    )*};
}

from_narrower!(u8, u16, u32, u64);

impl fmt::Debug for U128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for U128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl FromStr for U128 {
    type Err = std::num::ParseIntError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse().map(Self)
    }
}

impl serde::Serialize for U128 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for U128 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Binary formats that do not describe their values (positional
        // frames) can only be asked for the string they wrote.
        if deserializer.is_human_readable() {
            deserializer.deserialize_any(DecimalVisitor)
        } else {
            deserializer.deserialize_str(DecimalVisitor)
        }
    }
}

struct DecimalVisitor;

impl Visitor<'_> for DecimalVisitor {
    type Value = U128;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a u128 as a decimal string")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<U128, E> {
        // `u128::from_str` accepts a leading `+`; the wire spelling is digits only.
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(E::invalid_value(de::Unexpected::Str(value), &self));
        }
        value
            .parse()
            .map(U128)
            .map_err(|_| E::invalid_value(de::Unexpected::Str(value), &self))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<U128, E> {
        Ok(U128(u128::from(value)))
    }

    fn visit_u128<E: de::Error>(self, value: u128) -> Result<U128, E> {
        Ok(U128(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<U128, E> {
        u128::try_from(value)
            .map(U128)
            .map_err(|_| E::invalid_value(de::Unexpected::Signed(value), &self))
    }

    fn visit_i128<E: de::Error>(self, value: i128) -> Result<U128, E> {
        u128::try_from(value)
            .map(U128)
            .map_err(|_| E::invalid_value(de::Unexpected::Other("a negative integer"), &self))
    }
}

// Exercises every default format together.
#[cfg(all(
    test,
    feature = "stable",
    feature = "positional",
    feature = "typed-stable"
))]
mod tests {
    use super::U128;
    use std::collections::BTreeMap;

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Holder {
        value: U128,
        values: Vec<U128>,
        by_key: BTreeMap<U128, U128>,
        maybe: Option<U128>,
    }

    fn holder() -> Holder {
        Holder {
            value: U128::MAX,
            values: vec![U128::ZERO, U128(u128::from(u64::MAX) + 1)],
            by_key: BTreeMap::from([(U128::MAX, U128(7))]),
            maybe: Some(U128(u128::MAX - 1)),
        }
    }

    #[test]
    fn json_spells_a_decimal_string_and_round_trips_the_full_range() {
        let text = serde_json::to_string(&holder()).unwrap();
        assert!(
            text.contains("\"value\":\"340282366920938463463374607431768211455\""),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<Holder>(&text).unwrap(), holder());
        // Through `serde_json::Value`, which holds no integer above `u64::MAX`.
        let value = serde_json::to_value(holder()).unwrap();
        assert_eq!(serde_json::from_value::<Holder>(value).unwrap(), holder());
    }

    #[test]
    fn json_also_reads_integers_and_refuses_signs_and_negatives() {
        let read = |text: &str| serde_json::from_str::<U128>(text);
        assert_eq!(read("5").unwrap(), U128(5));
        assert_eq!(read("\"5\"").unwrap(), U128(5));
        assert!(read("-1").is_err());
        assert!(read("\"+5\"").is_err());
        assert!(read("\"\"").is_err());
        assert!(read("\"340282366920938463463374607431768211456\"").is_err());
        assert!(read("1.5").is_err());
    }

    #[test]
    fn every_codec_format_round_trips() {
        let typed = crate::to_typed_vec(&holder()).unwrap();
        assert_eq!(crate::from_typed_bytes::<Holder>(&typed).unwrap(), holder());
        let stable = crate::to_vec(&holder()).unwrap();
        assert_eq!(crate::from_bytes::<Holder>(&stable).unwrap(), holder());
        let positional = crate::to_positional_vec(&holder()).unwrap();
        assert_eq!(
            crate::from_positional_bytes::<Holder>(&positional).unwrap(),
            holder()
        );
        // The codec carries the same decimal string JSON does.
        assert_eq!(
            crate::from_typed_bytes::<String>(&crate::to_typed_vec(&U128(42)).unwrap()).unwrap(),
            "42"
        );
    }
}
