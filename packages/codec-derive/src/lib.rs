#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Derive macros for flattening nested enums into a single serde variant space.
//!
//! # Problem
//!
//! Protocols outgrow a single enum. A message type with a hundred variants is hard to maintain and
//! forces every consumer to depend on every domain's payload types. The natural fix is to group
//! variants into per-domain enums:
//!
//! ```ignore
//! enum Request {
//!     Session(SessionRequest),
//!     Permission(PermissionRequest),
//! }
//! ```
//!
//! But that changes the wire format: the outer variant name is encoded alongside the inner one.
//! Serde offers no way out. `#[serde(untagged)]` serializes correctly but cannot deserialize from
//! self-describing formats that present enum input, and `#[serde(flatten)]` does not apply to enums.
//!
//! # Solution
//!
//! Two derives cooperate:
//!
//! * [`FlattenedVariants`] on each domain enum declares the variant names it owns and generates the
//!   `bmux_codec::FlattenedVariants` implementation used for routing.
//! * [`FlattenedEnum`] on the composed enum hoists every `#[flattened]` domain's variants into one
//!   flat space.
//!
//! ```ignore
//! #[derive(FlattenedVariants)]
//! #[serde(rename_all = "snake_case")]
//! enum PermissionRequest {
//!     ListPermissions,
//!     ResolvePermission { permission_id: String, approved: bool },
//! }
//!
//! #[derive(FlattenedEnum)]
//! enum Request {
//!     #[flattened]
//!     Permission(PermissionRequest),
//! }
//! ```
//!
//! The encoded form matches a hand-written flat enum containing the same variants, so a nested type
//! can replace a flat one without a protocol change. Because both directions are generated from one
//! declaration, serialization and deserialization cannot drift, and an unrouted variant is a
//! compile error rather than a runtime failure.
//!
//! # Requirements and limits
//!
//! * Every variant of a [`FlattenedEnum`] must be `#[flattened]` and hold exactly one enum that
//!   implements `bmux_codec::FlattenedVariants`. Mixing flattened and plain variants is rejected,
//!   because a plain variant's own name would silently occupy the same flat namespace.
//! * Variant names must be unique across the whole flattened space; duplicates cannot be
//!   disambiguated by a flat namespace.
//! * Flattening is single-level per declaration; nested domains compose by deriving at each level.
//! * **Name-based encodings only.** Positional encodings identify variants by index, and a domain
//!   enum numbers its own variants from zero, so flattened positional bytes cannot match a flat
//!   enum's. Use a name-based mode when replacing a flat enum with a flattened one.

extern crate proc_macro;

use switchy_macro_toolkit::item::{Attribute, Data, DeriveInput, Fields, Variant};
use switchy_macro_toolkit::{Error, Ident, Literal, Result, TokenStream, TokenTree, tokens};

/// Run a derive's expansion, reporting its error as `compile_error!`.
fn derive(
    input: proc_macro::TokenStream,
    expand: impl FnOnce(&DeriveInput<'_>) -> Result<TokenStream>,
) -> proc_macro::TokenStream {
    let input = TokenStream::from(input);
    DeriveInput::parse(input.trees())
        .and_then(|input| expand(&input))
        .unwrap_or_else(|error| error.to_compile_error())
        .into()
}

/// Derive `Serialize`, `Deserialize`, and `FlattenedVariants` for one domain enum.
///
/// Supports unit, newtype, and struct variants. Honors `#[serde(rename_all = "...")]` and
/// per-variant `#[serde(rename = "...")]` so wire names match an existing flat enum.
#[proc_macro_derive(FlattenedVariants, attributes(serde))]
pub fn flattened_variants(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    derive(input, expand_variants)
}

/// Derive `Serialize`/`Deserialize` that flatten `#[flattened]` domains into one variant space.
#[proc_macro_derive(FlattenedEnum, attributes(flattened))]
pub fn flattened_enum(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    derive(input, expand_composed)
}

/// Rename styles supported for wire variant names.
#[derive(Clone, Copy)]
enum RenameAll {
    None,
    SnakeCase,
    CamelCase,
    KebabCase,
}

impl RenameAll {
    fn apply(self, ident: &Ident) -> String {
        let raw = ident.name.clone();
        match self {
            Self::None => raw,
            Self::SnakeCase => to_delimited(&raw, '_'),
            Self::KebabCase => to_delimited(&raw, '-'),
            Self::CamelCase => {
                let mut chars = raw.chars();
                chars.next().map_or_else(String::new, |first| {
                    first.to_lowercase().collect::<String>() + chars.as_str()
                })
            }
        }
    }
}

fn to_delimited(value: &str, delimiter: char) -> String {
    let mut out = String::with_capacity(value.len() + 4);
    for (index, ch) in value.char_indices() {
        if ch.is_uppercase() {
            if index != 0 {
                out.push(delimiter);
            }
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// The `#[serde(<key> = "...")]` entries among `attrs`: each value with its literal's trees.
/// Other serde entries are not this macro's concern.
fn serde_strings<'a>(
    attrs: &'a [Attribute<'a>],
    key: &'a str,
) -> impl Iterator<Item = (Option<String>, &'a [TokenTree])> {
    attrs
        .iter()
        .filter(|attr| attr.path_is("serde"))
        .filter_map(Attribute::nested)
        .flatten()
        .filter(move |entry| entry.is(key))
        .map(|entry| match entry.meta {
            switchy_macro_toolkit::item::Meta::NameValue(value) => (entry.str_value(), value),
            _ => (None, entry.tokens),
        })
}

fn parse_rename_all(input: &DeriveInput<'_>) -> Result<RenameAll> {
    let mut style = RenameAll::None;
    for (value, tokens) in serde_strings(&input.attrs, "rename_all") {
        style = match value.as_deref() {
            Some("snake_case") => RenameAll::SnakeCase,
            Some("camelCase") => RenameAll::CamelCase,
            Some("kebab-case") => RenameAll::KebabCase,
            Some(other) => {
                return Err(Error::spanned(
                    tokens,
                    format!("unsupported rename_all style '{other}'"),
                ));
            }
            None => style,
        };
    }
    Ok(style)
}

fn wire_name(variant: &Variant<'_>, style: RenameAll) -> String {
    serde_strings(&variant.attrs, "rename")
        .find_map(|(value, _)| value)
        .unwrap_or_else(|| style.apply(variant.ident))
}

/// A string literal with `span`.
fn string_literal(value: &str, span: switchy_macro_toolkit::Span) -> Literal {
    let mut literal = Literal::string(value);
    literal.span = span;
    literal
}

#[allow(clippy::too_many_lines)]
fn expand_variants(input: &DeriveInput<'_>) -> Result<TokenStream> {
    let Data::Enum(variants) = &input.data else {
        return Err(Error::spanned(
            input.tokens,
            "FlattenedVariants can only be derived for enums",
        ));
    };

    let name = input.ident;
    let style = parse_rename_all(input)?;
    let enum_name_lit = string_literal(&name.name, name.span);

    let mut names = TokenStream::new();
    let mut serialize_arms = TokenStream::new();
    let mut deserialize_arms = TokenStream::new();

    for (index, variant) in variants.iter().enumerate() {
        let ident = variant.ident;
        let wire_lit = string_literal(&wire_name(variant, style), ident.span);
        let variant_index = u32::try_from(index).map_err(|_| {
            Error::spanned(variant.tokens, "enum has more variants than serde supports")
        })?;
        names.extend(tokens!("#wire_lit,", wire_lit));

        match &variant.fields {
            Fields::Unit => {
                serialize_arms.extend(tokens!(
                    "Self::#ident => serializer.serialize_unit_variant(
                        #enum_name_lit, #variant_index, #wire_lit,
                    ),",
                    ident,
                    enum_name_lit,
                    variant_index,
                    wire_lit,
                ));
                deserialize_arms.extend(tokens!(
                    "#wire_lit => {
                        ::serde::de::VariantAccess::unit_variant(access)?;
                        ::core::result::Result::Ok(Self::#ident)
                    },",
                    wire_lit,
                    ident,
                ));
            }
            Fields::Unnamed(fields) if fields.len() == 1 => {
                serialize_arms.extend(tokens!(
                    "Self::#ident(value) => serializer.serialize_newtype_variant(
                        #enum_name_lit, #variant_index, #wire_lit, value,
                    ),",
                    ident,
                    enum_name_lit,
                    variant_index,
                    wire_lit,
                ));
                deserialize_arms.extend(tokens!(
                    "#wire_lit => ::core::result::Result::Ok(Self::#ident(
                        ::serde::de::VariantAccess::newtype_variant(access)?,
                    )),",
                    wire_lit,
                    ident,
                ));
            }
            Fields::Unnamed(_) => {
                return Err(Error::spanned(
                    variant.tokens,
                    "tuple variants with more than one field are not supported yet",
                ));
            }
            Fields::Named(fields) => {
                let field_idents: Vec<&Ident> = fields
                    .iter()
                    .map(|field| field.ident.expect("named field"))
                    .collect();
                let field_lits: Vec<Literal> = field_idents
                    .iter()
                    .map(|ident| string_literal(&ident.name, ident.span))
                    .collect();
                let field_count = field_idents.len();
                let bindings: TokenStream = field_idents
                    .iter()
                    .map(|field| tokens!("#field,", field))
                    .collect();
                let serialize_fields: TokenStream = field_idents
                    .iter()
                    .zip(&field_lits)
                    .map(|(field, lit)| {
                        tokens!("variant.serialize_field(#lit, #field)?;", lit, field)
                    })
                    .collect();
                // Forward each field's `serde` attributes onto the generated struct. Dropping them
                // would silently change decoding behaviour, for example losing
                // `#[serde(default)]` so a peer that omits an optional field no longer decodes.
                let struct_fields: TokenStream = fields
                    .iter()
                    .zip(&field_idents)
                    .map(|(field, ident)| {
                        let attrs = switchy_macro_toolkit::item::attribute_tokens(
                            field.attrs.iter().filter(|attr| attr.path_is("serde")),
                        );
                        let ty = field.ty;
                        tokens!("#attrs #ident: #ty,", attrs, ident, ty)
                    })
                    .collect();
                let lits: TokenStream =
                    field_lits.iter().map(|lit| tokens!("#lit,", lit)).collect();
                let moves: TokenStream = field_idents
                    .iter()
                    .map(|field| tokens!("#field: fields.#field,", field))
                    .collect();

                serialize_arms.extend(tokens!(
                    "Self::#ident { #bindings } => {
                        use ::serde::ser::SerializeStructVariant as _;
                        let mut variant = serializer.serialize_struct_variant(
                            #enum_name_lit, #variant_index, #wire_lit, #field_count,
                        )?;
                        #serialize_fields
                        variant.end()
                    },",
                    ident,
                    bindings,
                    enum_name_lit,
                    variant_index,
                    wire_lit,
                    field_count,
                    serialize_fields,
                ));

                // Reuse serde's derived struct deserializer for this variant's field set so field
                // names and types are never hand-copied.
                deserialize_arms.extend(tokens!(
                    r#"#wire_lit => {
                        #[derive(::serde::Deserialize)]
                        struct Fields { #struct_fields }

                        struct Bridge;
                        impl<'de> ::serde::de::Visitor<'de> for Bridge {
                            type Value = Fields;
                            fn expecting(
                                &self,
                                formatter: &mut ::core::fmt::Formatter<'_>,
                            ) -> ::core::fmt::Result {
                                formatter.write_str(concat!(#wire_lit, " fields"))
                            }
                            fn visit_map<A: ::serde::de::MapAccess<'de>>(
                                self,
                                map: A,
                            ) -> ::core::result::Result<Self::Value, A::Error> {
                                ::serde::Deserialize::deserialize(
                                    ::serde::de::value::MapAccessDeserializer::new(map),
                                )
                            }
                            fn visit_seq<A: ::serde::de::SeqAccess<'de>>(
                                self,
                                seq: A,
                            ) -> ::core::result::Result<Self::Value, A::Error> {
                                ::serde::Deserialize::deserialize(
                                    ::serde::de::value::SeqAccessDeserializer::new(seq),
                                )
                            }
                        }

                        let fields = ::serde::de::VariantAccess::struct_variant(
                            access, &[#lits], Bridge,
                        )?;
                        ::core::result::Result::Ok(Self::#ident {
                            #moves
                        })
                    },"#,
                    wire_lit,
                    struct_fields,
                    lits,
                    ident,
                    moves,
                ));
            }
        }
    }

    Ok(tokens!(
        r#"impl ::bmux_codec::FlattenedVariants for #name {
            const OWNED_VARIANTS: &'static [&'static str] = &[#names];

            fn deserialize_variant<'de, A: ::serde::de::VariantAccess<'de>>(
                variant: &str,
                access: A,
            ) -> ::core::result::Result<Self, A::Error> {
                match variant {
                    #deserialize_arms
                    other => ::core::result::Result::Err(::serde::de::Error::unknown_variant(
                        other,
                        <Self as ::bmux_codec::FlattenedVariants>::OWNED_VARIANTS,
                    )),
                }
            }
        }

        impl ::serde::Serialize for #name {
            fn serialize<S: ::serde::Serializer>(
                &self,
                serializer: S,
            ) -> ::core::result::Result<S::Ok, S::Error> {
                match self {
                    #serialize_arms
                }
            }
        }

        impl<'de> ::serde::Deserialize<'de> for #name {
            fn deserialize<D: ::serde::Deserializer<'de>>(
                deserializer: D,
            ) -> ::core::result::Result<Self, D::Error> {
                struct DomainVisitor;

                impl<'de> ::serde::de::Visitor<'de> for DomainVisitor {
                    type Value = #name;

                    fn expecting(
                        &self,
                        formatter: &mut ::core::fmt::Formatter<'_>,
                    ) -> ::core::fmt::Result {
                        formatter.write_str(concat!("a ", #enum_name_lit, " variant"))
                    }

                    fn visit_enum<A: ::serde::de::EnumAccess<'de>>(
                        self,
                        data: A,
                    ) -> ::core::result::Result<Self::Value, A::Error> {
                        let (variant, access) = ::bmux_codec::split_variant(data)?;
                        <#name as ::bmux_codec::FlattenedVariants>::deserialize_variant(
                            variant.as_str(),
                            access,
                        )
                    }
                }

                deserializer.deserialize_enum(
                    #enum_name_lit,
                    <#name as ::bmux_codec::FlattenedVariants>::OWNED_VARIANTS,
                    DomainVisitor,
                )
            }
        }"#,
        name,
        names,
        deserialize_arms,
        serialize_arms,
        enum_name_lit,
    ))
}

/// Parse and validate the `#[flattened]` domain variants of a composed enum.
fn parse_domains<'a>(input: &'a DeriveInput<'a>) -> Result<Vec<(&'a Ident, &'a [TokenTree])>> {
    let Data::Enum(variants) = &input.data else {
        return Err(Error::spanned(
            input.tokens,
            "FlattenedEnum can only be derived for enums",
        ));
    };

    let mut domains = Vec::new();
    for variant in variants {
        if !variant.attrs.iter().any(|attr| attr.path_is("flattened")) {
            return Err(Error::spanned(
                variant.tokens,
                "every variant must be #[flattened]; a plain variant's own name would also occupy \
                 the flat namespace, which cannot be disambiguated",
            ));
        }
        let Fields::Unnamed(fields) = &variant.fields else {
            return Err(Error::spanned(
                variant.tokens,
                "#[flattened] requires a newtype variant holding one enum, for example \
                 `Session(SessionRequest)`",
            ));
        };
        let [field] = fields.as_slice() else {
            return Err(Error::spanned(
                variant.tokens,
                "#[flattened] requires exactly one field",
            ));
        };
        domains.push((variant.ident, field.ty));
    }

    if domains.is_empty() {
        return Err(Error::spanned(
            input.tokens,
            "FlattenedEnum requires at least one #[flattened] variant",
        ));
    }
    Ok(domains)
}

fn expand_composed(input: &DeriveInput<'_>) -> Result<TokenStream> {
    let domains = parse_domains(input)?;
    let name = input.ident;
    let enum_name_lit = string_literal(&name.name, name.span);

    let serialize_arms: TokenStream = domains
        .iter()
        .map(|(ident, _)| {
            // Delegate to the domain enum so the outer name is never written.
            tokens!(
                "Self::#ident(inner) => ::serde::Serialize::serialize(inner, serializer),",
                ident
            )
        })
        .collect();

    let route_arms: TokenStream = domains
        .iter()
        .map(|(ident, inner)| {
            tokens!(
                "if <#inner as ::bmux_codec::FlattenedVariants>::OWNED_VARIANTS
                    .contains(&variant.as_str())
                {
                    return ::core::result::Result::Ok(#name::#ident(
                        <#inner as ::bmux_codec::FlattenedVariants>::deserialize_variant(
                            variant.as_str(),
                            access,
                        )?,
                    ));
                }",
                inner,
                name,
                ident,
            )
        })
        .collect();

    let extend_names: TokenStream = domains
        .iter()
        .map(|(_, inner)| {
            tokens!(
                "names.extend_from_slice(
                    <#inner as ::bmux_codec::FlattenedVariants>::OWNED_VARIANTS,
                );",
                inner
            )
        })
        .collect();

    // Read the flat variant name once, then hand the payload to exactly one domain.
    // `VariantAccess` is consumed by the first read, so routing cannot be retried.
    Ok(tokens!(
        r#"impl #name {
            /// Every variant name in this enum's flattened space.
            #[must_use]
            pub fn flattened_variants() -> ::std::vec::Vec<&'static str> {
                let mut names = ::std::vec::Vec::new();
                #extend_names
                names
            }
        }

        impl ::serde::Serialize for #name {
            fn serialize<S: ::serde::Serializer>(
                &self,
                serializer: S,
            ) -> ::core::result::Result<S::Ok, S::Error> {
                match self {
                    #serialize_arms
                }
            }
        }

        impl<'de> ::serde::Deserialize<'de> for #name {
            fn deserialize<D: ::serde::Deserializer<'de>>(
                deserializer: D,
            ) -> ::core::result::Result<Self, D::Error> {
                struct FlattenedVisitor;

                impl<'de> ::serde::de::Visitor<'de> for FlattenedVisitor {
                    type Value = #name;

                    fn expecting(
                        &self,
                        formatter: &mut ::core::fmt::Formatter<'_>,
                    ) -> ::core::fmt::Result {
                        formatter.write_str(concat!("a ", #enum_name_lit, " variant"))
                    }

                    fn visit_enum<A: ::serde::de::EnumAccess<'de>>(
                        self,
                        data: A,
                    ) -> ::core::result::Result<Self::Value, A::Error> {
                        let (variant, access) = ::bmux_codec::split_variant(data)?;
                        #route_arms
                        ::core::result::Result::Err(::serde::de::Error::custom(
                            ::std::format!("unknown variant `{}`", variant.as_str()),
                        ))
                    }
                }

                deserializer.deserialize_enum(#enum_name_lit, &[], FlattenedVisitor)
            }
        }"#,
        name,
        extend_names,
        serialize_arms,
        enum_name_lit,
        route_arms,
    ))
}

/// Every derive form must expand to the tokens recorded in `tests/expansions` (from the
/// `syn`-based implementation this crate had before, over the enums its tests derive for and
/// hand-written error cases).
#[cfg(test)]
mod tests {
    use std::path::Path;

    use switchy_macro_toolkit::item::DeriveInput;
    use switchy_macro_toolkit::testing::check_cases;

    #[test]
    fn expansions_match_the_recorded_ones() {
        check_cases(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/expansions"),
            str::to_owned,
            str::to_owned,
            |case| {
                let input = case.input_tokens();
                let expand = match case.name.split('-').next() {
                    Some("FlattenedVariants") => super::expand_variants,
                    Some("FlattenedEnum") => super::expand_composed,
                    other => panic!("{}: unknown derive {other:?}", case.name),
                };
                DeriveInput::parse(input.trees())
                    .and_then(|input| expand(&input))
                    .unwrap_or_else(|error| error.to_compile_error())
            },
        );
    }
}
