//! Deserializing from parsed TOML text. Every value remembers its span, so an error points
//! at the text of the value (or key) that did not fit.

use std::borrow::Cow;
use std::collections::btree_map;
use std::ops::Range;

use serde::de::{
    self, DeserializeSeed, EnumAccess, IntoDeserializer, MapAccess, SeqAccess, VariantAccess,
    Visitor,
};
use serde::forward_to_deserialize_any;

use super::datetime::{DatetimeDeserializer, is_datetime};
use crate::Error;
use crate::tree::{self, Entry, Node, NodeArray, NodeTable, NodeValue};

/// Reads a `T` from TOML text.
///
/// # Errors
///
/// When the text is not valid TOML or does not fit `T`. The error shows the line, column and
/// text of the problem.
pub fn from_str<'de, T: de::Deserialize<'de>>(input: &'de str) -> Result<T, Error> {
    let root = tree::parse(input)?;
    let deserializer = ValueDeserializer::new(NodeValue::Table(root), 0..0);
    T::deserialize(deserializer).map_err(|mut error| {
        error.set_input(input);
        error
    })
}

fn located<T>(result: Result<T, Error>, span: &Range<usize>) -> Result<T, Error> {
    result.map_err(|mut error| {
        error.set_span_if_missing(span);
        error
    })
}

/// One value and its span.
struct ValueDeserializer<'de> {
    value: NodeValue<'de>,
    span: Range<usize>,
    /// Set for struct variants, which reject keys the variant does not have.
    validate_struct_keys: bool,
}

impl<'de> ValueDeserializer<'de> {
    const fn new(value: NodeValue<'de>, span: Range<usize>) -> Self {
        Self {
            value,
            span,
            validate_struct_keys: false,
        }
    }

    fn from_node(node: Node<'de>) -> Self {
        Self::new(node.value, node.span.range())
    }
}

fn integer<'de, V: Visitor<'de>>(digits: &str, radix: u32, visitor: V) -> Result<V::Value, Error> {
    if let Ok(value) = i64::from_str_radix(digits, radix) {
        visitor.visit_i64(value)
    } else if let Ok(value) = u64::from_str_radix(digits, radix) {
        visitor.visit_u64(value)
    } else if let Ok(value) = i128::from_str_radix(digits, radix) {
        visitor.visit_i128(value)
    } else if let Ok(value) = u128::from_str_radix(digits, radix) {
        visitor.visit_u128(value)
    } else {
        Err(Error::custom("integer number overflowed", None))
    }
}

fn float<'de, V: Visitor<'de>>(text: &str, visitor: V) -> Result<V::Value, Error> {
    match text.parse::<f64>() {
        Ok(value) if !value.is_infinite() || text.contains("inf") => visitor.visit_f64(value),
        _ => Err(Error::custom("floating-point number overflowed", None)),
    }
}

impl<'de> de::Deserializer<'de> for ValueDeserializer<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let span = self.span;
        let result = match self.value {
            NodeValue::String(Cow::Owned(text)) => visitor.visit_string(text),
            NodeValue::String(Cow::Borrowed(text)) => visitor.visit_borrowed_str(text),
            NodeValue::Integer { digits, radix } => integer(&digits, radix, visitor),
            NodeValue::Float(text) => float(&text, visitor),
            NodeValue::Boolean(flag) => visitor.visit_bool(flag),
            NodeValue::Datetime(datetime) => visitor.visit_map(DatetimeDeserializer::new(datetime)),
            NodeValue::Array(array) => visitor.visit_seq(Elements::new(array)),
            NodeValue::Table(table) => visitor.visit_map(Entries::new(table, span.clone())),
        };
        located(result, &span)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let span = self.span.clone();
        located(visitor.visit_some(self), &span)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        let span = self.span.clone();
        located(visitor.visit_newtype_struct(self), &span)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        let span = self.span.clone();
        if is_datetime(name)
            && let NodeValue::Datetime(datetime) = self.value
        {
            return located(
                visitor.visit_map(DatetimeDeserializer::new(datetime)),
                &span,
            );
        }
        if self.validate_struct_keys
            && let NodeValue::Table(table) = &self.value
        {
            located(validate_struct_keys(table, fields), &span)?;
        }
        self.deserialize_any(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        let span = self.span;
        let result = match self.value {
            NodeValue::String(text) => visitor.visit_enum(text.into_deserializer()),
            NodeValue::Table(table) => match table.entries.len() {
                0 => Err(Error::custom(
                    "wanted exactly 1 element, found 0 elements",
                    Some(span.clone()),
                )),
                1 => visitor.visit_enum(Entries::new(table, span.clone())),
                _ => Err(Error::custom(
                    "wanted exactly 1 element, more than 1 element",
                    Some(span.clone()),
                )),
            },
            _ => Err(Error::custom("wanted string or table", Some(span.clone()))),
        };
        located(result, &span)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_any(visitor)
    }

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_any(visitor)
    }

    forward_to_deserialize_any! {
        bool u8 u16 u32 u64 i8 i16 i32 i64 f32 f64 char str string seq
        bytes byte_buf map unit ignored_any unit_struct tuple_struct tuple identifier
    }
}

fn validate_struct_keys(
    table: &NodeTable<'_>,
    fields: &'static [&'static str],
) -> Result<(), Error> {
    let extra: Vec<(&str, &Entry<'_>)> = table
        .entries
        .iter()
        .filter(|(key, _)| !fields.contains(&key.as_ref()))
        .map(|(key, entry)| (key.as_ref(), entry))
        .collect();
    let Some((_, first)) = extra.first() else {
        return Ok(());
    };
    let names: Vec<&str> = extra.iter().map(|(key, _)| *key).collect();
    Err(Error::custom(
        format!(
            "unexpected keys in table: {}, available keys: {}",
            names.join(", "),
            fields.join(", "),
        ),
        Some(first.key_span.range()),
    ))
}

struct Elements<'de> {
    items: std::vec::IntoIter<Node<'de>>,
}

impl<'de> Elements<'de> {
    fn new(array: NodeArray<'de>) -> Self {
        Self {
            items: array.items.into_iter(),
        }
    }
}

impl<'de> SeqAccess<'de> for Elements<'de> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        self.items
            .next()
            .map(|node| seed.deserialize(ValueDeserializer::from_node(node)))
            .transpose()
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.items.len())
    }
}

struct Entries<'de> {
    entries: btree_map::IntoIter<Cow<'de, str>, Entry<'de>>,
    span: Range<usize>,
    pending: Option<(Cow<'de, str>, Entry<'de>)>,
}

impl<'de> Entries<'de> {
    fn new(table: NodeTable<'de>, span: Range<usize>) -> Self {
        Self {
            entries: table.entries.into_iter(),
            span,
            pending: None,
        }
    }
}

impl<'de> MapAccess<'de> for Entries<'de> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        let Some((key, entry)) = self.entries.next() else {
            return Ok(None);
        };
        let key_span = entry.key_span.range();
        let result = seed.deserialize(KeyDeserializer { key: key.clone() });
        self.pending = Some((key, entry));
        located(result, &key_span).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        let (key, entry) = self
            .pending
            .take()
            .expect("serde asks for a value only after its key");
        let span = entry.node.span.range();
        seed.deserialize(ValueDeserializer::from_node(entry.node))
            .map_err(|mut error| {
                error.set_span_if_missing(&span);
                error.add_key(key.into_owned());
                error
            })
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.entries.len())
    }
}

impl<'de> EnumAccess<'de> for Entries<'de> {
    type Error = Error;
    type Variant = VariantDeserializer<'de>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        mut self,
        seed: V,
    ) -> Result<(V::Value, VariantDeserializer<'de>), Error> {
        let Some((key, entry)) = self.entries.next() else {
            return Err(Error::custom(
                "expected table with exactly 1 entry, found empty table",
                Some(self.span),
            ));
        };
        let key_span = entry.key_span.range();
        let variant = located(seed.deserialize(KeyDeserializer { key }), &key_span)?;
        Ok((variant, VariantDeserializer { node: entry.node }))
    }
}

/// The value of a `{ variant = value }` table.
struct VariantDeserializer<'de> {
    node: Node<'de>,
}

impl<'de> VariantDeserializer<'de> {
    fn span(&self) -> Option<Range<usize>> {
        Some(self.node.span.range())
    }

    fn tuple<V: Visitor<'de>>(
        items: Vec<Node<'de>>,
        len: usize,
        span: Option<Range<usize>>,
        visitor: V,
    ) -> Result<V::Value, Error> {
        if items.len() == len {
            visitor.visit_seq(Elements {
                items: items.into_iter(),
            })
        } else {
            Err(Error::custom(
                format!("expected tuple with length {len}"),
                span,
            ))
        }
    }
}

impl<'de> VariantAccess<'de> for VariantDeserializer<'de> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        let span = self.span();
        match self.node.value {
            NodeValue::Array(array) if array.items.is_empty() => Ok(()),
            NodeValue::Array(_) => Err(Error::custom("expected empty array", span)),
            NodeValue::Table(table) if table.entries.is_empty() => Ok(()),
            NodeValue::Table(_) => Err(Error::custom("expected empty table", span)),
            other => Err(Error::custom(
                format!("expected table, found {}", other.type_str()),
                span,
            )),
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(ValueDeserializer::from_node(self.node))
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        let span = self.span();
        match self.node.value {
            NodeValue::Array(array) => Self::tuple(array.items, len, span, visitor),
            NodeValue::Table(table) => {
                let items = table
                    .entries
                    .into_iter()
                    .enumerate()
                    .map(|(index, (key, entry))| match key.parse::<usize>() {
                        Ok(position) if position == index => Ok(entry.node),
                        _ => Err(Error::custom(
                            format!("expected table key `{index}`, but was `{key}`"),
                            Some(entry.key_span.range()),
                        )),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Self::tuple(items, len, span, visitor)
            }
            other => Err(Error::custom(
                format!("expected table, found {}", other.type_str()),
                span,
            )),
        }
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        let deserializer = ValueDeserializer {
            validate_struct_keys: true,
            ..ValueDeserializer::from_node(self.node)
        };
        de::Deserializer::deserialize_struct(deserializer, "", fields, visitor)
    }
}

/// A table key. Keys also deserialize as numbers, booleans and chars by parsing their text.
struct KeyDeserializer<'de> {
    key: Cow<'de, str>,
}

macro_rules! parsed_key {
    ($($method:ident => $ty:ty,)*) => {
        $(fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            let key: $ty = self.key.parse().map_err(de::Error::custom)?;
            key.into_deserializer().$method(visitor)
        })*
    };
}

impl<'de> de::Deserializer<'de> for KeyDeserializer<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.key.into_deserializer().deserialize_any(visitor)
    }

    parsed_key! {
        deserialize_bool => bool,
        deserialize_i8 => i8,
        deserialize_i16 => i16,
        deserialize_i32 => i32,
        deserialize_i64 => i64,
        deserialize_i128 => i128,
        deserialize_u8 => u8,
        deserialize_u16 => u16,
        deserialize_u32 => u32,
        deserialize_u64 => u64,
        deserialize_u128 => u128,
        deserialize_char => char,
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.key {
            Cow::Borrowed(key) => visitor.visit_borrowed_str(key),
            Cow::Owned(key) => visitor.visit_string(key),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_enum(self)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_any(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    forward_to_deserialize_any! {
        f32 f64 seq string bytes byte_buf map option unit ignored_any unit_struct tuple_struct
        tuple identifier
    }
}

impl<'de> EnumAccess<'de> for KeyDeserializer<'de> {
    type Error = Error;
    type Variant = UnitOnly;

    fn variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<(T::Value, UnitOnly), Error> {
        seed.deserialize(self).map(|value| (value, UnitOnly))
    }
}

/// A key names a unit variant; it cannot carry data.
pub(super) struct UnitOnly;

impl<'de> VariantAccess<'de> for UnitOnly {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        Ok(())
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, _seed: T) -> Result<T::Value, Error> {
        Err(de::Error::invalid_type(
            de::Unexpected::UnitVariant,
            &"newtype variant",
        ))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, _visitor: V) -> Result<V::Value, Error> {
        Err(de::Error::invalid_type(
            de::Unexpected::UnitVariant,
            &"tuple variant",
        ))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Error> {
        Err(de::Error::invalid_type(
            de::Unexpected::UnitVariant,
            &"struct variant",
        ))
    }
}
