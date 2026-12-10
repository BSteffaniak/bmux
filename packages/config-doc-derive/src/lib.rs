#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Proc macros for generating configuration documentation schema.
//!
//! Provides two derive macros:
//!
//! - `ConfigDoc` — for config structs. Generates `ConfigDocSchema` impl that
//!   extracts field names, doc comments, types, and serializes defaults.
//!
//! - `ConfigDocEnum` — for config enums. Generates `config_doc_values()` and
//!   `config_doc_default_value()` methods using serde rename rules.

extern crate proc_macro;

use switchy_macro_toolkit::item::{
    Attribute, Data, DeriveInput, Fields, Meta, NestedMeta, Visibility, type_ident,
    type_path_last_segment,
};
use switchy_macro_toolkit::{Error, Result, Span, TokenStream, TokenTree, separated, tokens};

#[derive(Default)]
struct NestedDocConfig {
    enabled: bool,
    map_key: Option<String>,
    list_index: Option<String>,
}

// ── Serde rename_all support ────────────────────────────────────────────────

fn apply_rename_rule(name: &str, rule: &str) -> String {
    match rule {
        "lowercase" => name.to_lowercase(),
        "UPPERCASE" => name.to_uppercase(),
        "camelCase" => to_camel_case(name, false),
        "PascalCase" => to_camel_case(name, true),
        "snake_case" => to_snake_case(name),
        "SCREAMING_SNAKE_CASE" => to_snake_case(name).to_uppercase(),
        "kebab-case" => to_snake_case(name).replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => to_snake_case(name).to_uppercase().replace('_', "-"),
        _ => name.to_string(),
    }
}

fn to_snake_case(s: &str) -> String {
    let mut result = String::new();
    for (i, ch) in s.chars().enumerate() {
        if ch.is_uppercase() && i > 0 {
            result.push('_');
        }
        result.extend(ch.to_lowercase().next());
    }
    result
}

fn to_camel_case(s: &str, upper_first: bool) -> String {
    let mut result = String::new();
    let mut capitalize_next = upper_first;
    for ch in s.chars() {
        if ch == '_' {
            capitalize_next = true;
        } else if capitalize_next {
            result.extend(ch.to_uppercase().next());
            capitalize_next = false;
        } else {
            result.push(ch);
        }
    }
    result
}

// ── Attribute parsing helpers ───────────────────────────────────────────────

/// Extract `#[doc = "..."]` attributes and join them into a single string.
fn extract_doc_comment(attrs: &[Attribute<'_>]) -> String {
    attrs
        .iter()
        .filter(|attr| attr.path_is("doc"))
        .filter_map(Attribute::str_value)
        .map(|line| line.trim().to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The entries of every `#[<name>(...)]` attribute that is a list of entries.
fn entries<'a>(attrs: &'a [Attribute<'a>], name: &str) -> impl Iterator<Item = NestedMeta<'a>> {
    attrs
        .iter()
        .filter(move |attr| attr.path_is(name))
        .filter_map(Attribute::nested)
        .flatten()
}

/// The string value of the first `#[<attr>(<key> = "...")]` entry.
fn string_entry(attrs: &[Attribute<'_>], attr: &str, key: &str) -> Option<String> {
    entries(attrs, attr)
        .filter(|entry| entry.is(key))
        .find_map(|entry| entry.str_value())
}

/// Extract `#[serde(rename_all = "...")]` value from attributes.
fn extract_serde_rename_all(attrs: &[Attribute<'_>]) -> Option<String> {
    string_entry(attrs, "serde", "rename_all")
}

/// Extract `#[config_doc(section = "...")]` value.
fn extract_section_name(attrs: &[Attribute<'_>]) -> Option<String> {
    string_entry(attrs, "config_doc", "section")
}

/// Extract `#[config_doc(values("a", "b", "c"))]` from field attributes.
/// Used for foreign enum types where we can't derive `ConfigDocEnum`.
fn extract_config_doc_values(attrs: &[Attribute<'_>]) -> Option<Vec<String>> {
    entries(attrs, "config_doc").find_map(|entry| {
        let Meta::List(list) = entry.meta else {
            return None;
        };
        if !entry.is("values") {
            return None;
        }
        // Every entry must be a literal; the strings among them are the values.
        let literals = switchy_macro_toolkit::split_commas(list.stream.trees())
            .into_iter()
            .map(|literal| match literal {
                [TokenTree::Literal(literal)] => Some(literal.str_value()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let values: Vec<String> = literals.into_iter().flatten().collect();
        (!values.is_empty()).then_some(values)
    })
}

/// The string literal of `entry = "..."`, or an error at its value.
fn string_value(entry: &NestedMeta<'_>, message: &str) -> Result<String> {
    entry.str_value().ok_or_else(|| match entry.meta {
        Meta::NameValue(value) => Error::spanned(value, message),
        _ => Error::spanned(entry.tokens, message),
    })
}

/// Extract nested schema options from `#[config_doc(...)]` field attributes.
///
/// Supported forms:
/// - `#[config_doc(nested)]`
/// - `#[config_doc(nested, map_key = "<name>")]`
/// - `#[config_doc(nested, list_index = "<index>")]`
fn extract_nested_doc_config(attrs: &[Attribute<'_>]) -> Result<NestedDocConfig> {
    let mut result = NestedDocConfig::default();

    for entry in entries(attrs, "config_doc") {
        match entry.meta {
            Meta::Path if entry.is("nested") => result.enabled = true,
            Meta::NameValue(_) if entry.is("map_key") => {
                result.map_key = Some(string_value(
                    &entry,
                    "config_doc map_key must be a string literal",
                )?);
            }
            Meta::NameValue(_) if entry.is("list_index") => {
                result.list_index = Some(string_value(
                    &entry,
                    "config_doc list_index must be a string literal",
                )?);
            }
            _ => {}
        }
    }

    if (result.map_key.is_some() || result.list_index.is_some()) && !result.enabled {
        return Err(Error::new(
            Span::call_site(),
            "config_doc map_key/list_index requires config_doc(nested)",
        ));
    }

    if result.map_key.is_some() && result.list_index.is_some() {
        return Err(Error::new(
            Span::call_site(),
            "config_doc map_key and list_index cannot be combined on the same field",
        ));
    }

    Ok(result)
}

/// The `index`-th type argument of a path type whose last segment is one of `names`.
fn type_argument<'a>(ty: &'a [TokenTree], names: &[&str], index: usize) -> Option<&'a [TokenTree]> {
    let segment = type_path_last_segment(ty)?;
    if !names.iter().any(|name| segment.ident.name == *name) {
        return None;
    }
    segment.type_args().nth(index)
}

fn option_inner_type(ty: &[TokenTree]) -> Option<&[TokenTree]> {
    type_argument(ty, &["Option"], 0)
}

fn map_value_type(ty: &[TokenTree]) -> Option<&[TokenTree]> {
    type_argument(ty, &["BTreeMap", "HashMap"], 1)
}

fn vec_item_type(ty: &[TokenTree]) -> Option<&[TokenTree]> {
    type_argument(ty, &["Vec"], 0)
}

// ── Type display mapping ────────────────────────────────────────────────────

fn scalar_type_display(name: &str) -> Option<&'static str> {
    match name {
        "bool" => Some("bool"),
        "String" => Some("string"),
        "PathBuf" => Some("path"),
        "usize" | "u64" | "u32" | "u16" | "u8" | "i64" | "i32" | "i16" | "i8" => Some("integer"),
        "f64" | "f32" => Some("number"),
        _ => None,
    }
}

/// The type's text without whitespace (`Option<String>`).
fn type_text(ty: &[TokenTree]) -> String {
    TokenStream::from(ty).compact_string()
}

/// Map a Rust type to a human-readable display name for docs.
fn type_to_display(ty: &[TokenTree]) -> String {
    let s = type_text(ty);

    match s.as_str() {
        "bool" => "bool".to_string(),
        "String" => "string".to_string(),
        "usize" | "u64" | "u32" | "u16" | "u8" | "i64" | "i32" | "i16" | "i8" => {
            "integer".to_string()
        }
        "f64" | "f32" => "number".to_string(),
        _ if s.starts_with("Option<") => {
            let inner = &s[7..s.len() - 1];
            let inner_display = scalar_type_display(inner).unwrap_or("string");
            format!("{inner_display} (optional)")
        }
        _ if s.starts_with("Vec<") => {
            let inner = &s[4..s.len() - 1];
            let inner_display = scalar_type_display(inner).unwrap_or("string");
            format!("list of {inner_display}s")
        }
        _ if s.starts_with("BTreeMap<") || s.starts_with("HashMap<") => "table".to_string(),
        _ if s == "PathBuf" => "path".to_string(),
        // For custom enum types, use "string" since they serialize as strings
        _ => "string".to_string(),
    }
}

/// Check if a type is likely a custom enum (not a primitive/std type).
fn is_enum_type(ty: &[TokenTree]) -> bool {
    let s = type_text(ty);
    !matches!(
        s.as_str(),
        "bool"
            | "String"
            | "usize"
            | "u64"
            | "u32"
            | "u16"
            | "u8"
            | "i64"
            | "i32"
            | "i16"
            | "i8"
            | "f64"
            | "f32"
            | "PathBuf"
    ) && !s.starts_with("Option<")
        && !s.starts_with("Vec<")
        && !s.starts_with("BTreeMap<")
        && !s.starts_with("HashMap<")
}

/// `Some(Type::config_doc_values())` for a local enum type named by one identifier.
fn enum_values(ty: &[TokenTree]) -> Option<TokenStream> {
    let enum_ident = type_ident(ty)?;
    Some(tokens!(
        "Some(#enum_ident::config_doc_values())",
        enum_ident
    ))
}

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

// ── ConfigDocEnum derive ────────────────────────────────────────────────────

/// Derive macro for config enums.
///
/// Generates:
/// - `fn config_doc_values() -> &'static [&'static str]` — TOML-facing variant names
/// - `fn config_doc_default_value() -> &'static str` — the default variant's TOML name
///
/// Respects `#[serde(rename_all = "...")]` and `#[default]` attributes.
#[proc_macro_derive(ConfigDocEnum)]
pub fn derive_config_doc_enum(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    derive(input, expand_config_doc_enum)
}

fn expand_config_doc_enum(input: &DeriveInput<'_>) -> Result<TokenStream> {
    let name = input.ident;

    let Data::Enum(variants) = &input.data else {
        return Err(Error::spanned(
            input.tokens,
            "ConfigDocEnum can only be derived for enums",
        ));
    };

    let rename_rule = extract_serde_rename_all(&input.attrs).unwrap_or_default();

    let mut variant_names = Vec::new();
    let mut default_variant: Option<String> = None;

    for variant in variants {
        let raw_name = variant.ident.name.clone();
        let toml_name = if rename_rule.is_empty() {
            raw_name
        } else {
            apply_rename_rule(&raw_name, &rename_rule)
        };

        if variant.attrs.iter().any(|attr| attr.path_is("default")) {
            default_variant = Some(toml_name.clone());
        }

        variant_names.push(toml_name);
    }

    let default_val =
        default_variant.unwrap_or_else(|| variant_names.first().cloned().unwrap_or_default());

    let num_variants = variant_names.len();
    let variant_name_literals = separated(&variant_names, ',');

    Ok(tokens!(
        "impl #name {
            /// Returns TOML-facing names for all variants.
            pub fn config_doc_values() -> &'static [&'static str] {
                static VALUES: [&str; #num_variants] = [#variant_name_literals];
                &VALUES
            }

            /// Returns the TOML-facing name of the default variant.
            pub fn config_doc_default_value() -> &'static str {
                #default_val
            }
        }",
        name,
        num_variants,
        variant_name_literals,
        default_val,
    ))
}

// ── ConfigDoc derive ────────────────────────────────────────────────────────

/// Derive macro for config structs.
///
/// Generates `ConfigDocSchema` impl with:
/// - `section_name()` — from `#[config_doc(section = "...")]`
/// - `section_description()` — from struct doc comment
/// - `field_docs()` — field metadata extracted from doc comments and types
/// - `default_values()` — serialized from `Default::default()`
///
/// Field-level options:
/// - `#[config_doc(values("a", "b"))]` for explicit enum values.
/// - `#[config_doc(nested)]` for inline nested schema expansion.
/// - `#[config_doc(nested, map_key = "<name>")]` for map value schema expansion.
/// - `#[config_doc(nested, list_index = "<index>")]` for list item schema expansion.
///
/// **All public fields must have doc comments.** A compile error is emitted
/// for any undocumented field.
#[proc_macro_derive(ConfigDoc, attributes(config_doc))]
pub fn derive_config_doc(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    derive(input, expand_config_doc)
}

/// The `enum_values` expression of a field's `FieldDoc`.
fn field_enum_values(attrs: &[Attribute<'_>], ty: &[TokenTree]) -> TokenStream {
    // Explicit #[config_doc(values("a", "b"))] on the field first, then
    // TypeName::config_doc_values() for local enums.
    let none = || tokens!("None");
    extract_config_doc_values(attrs).map_or_else(
        || {
            if is_enum_type(ty) {
                enum_values(ty).unwrap_or_else(none)
            } else if let Some(item_ty) = vec_item_type(ty)
                && is_enum_type(item_ty)
            {
                enum_values(item_ty).unwrap_or_else(none)
            } else {
                none()
            }
        },
        |explicit_values| {
            let num = explicit_values.len();
            let lits = separated(&explicit_values, ',');
            tokens!(
                "{
                    static VALS: [&str; #num] = [#lits];
                    Some(&VALS[..])
                }",
                num,
                lits
            )
        },
    )
}

/// The `nested` expression of a field's `FieldDoc`.
fn field_nested(nested: NestedDocConfig, ty: &[TokenTree]) -> Result<TokenStream> {
    if !nested.enabled {
        return Ok(tokens!("None"));
    }
    if let Some(value_ty) = map_value_type(ty) {
        if nested.list_index.is_some() {
            return Err(Error::spanned(
                ty,
                "config_doc list_index is only valid for list fields",
            ));
        }
        let key_placeholder = nested.map_key.unwrap_or_else(|| "<key>".to_string());
        return Ok(tokens!(
            "Some(bmux_config_doc::NestedFieldDoc::Map {
                key_placeholder: #key_placeholder,
                value_fields: <#value_ty as bmux_config_doc::ConfigDocSchema>::field_docs(),
                value_defaults: <#value_ty as bmux_config_doc::ConfigDocSchema>::default_values(),
            })",
            key_placeholder,
            value_ty,
        ));
    }
    if let Some(item_ty) = vec_item_type(ty) {
        if nested.map_key.is_some() {
            return Err(Error::spanned(
                ty,
                "config_doc map_key is only valid for map fields",
            ));
        }
        let index_placeholder = nested.list_index.unwrap_or_else(|| "<index>".to_string());
        return Ok(tokens!(
            "Some(bmux_config_doc::NestedFieldDoc::List {
                index_placeholder: #index_placeholder,
                item_fields: <#item_ty as bmux_config_doc::ConfigDocSchema>::field_docs(),
                item_defaults: <#item_ty as bmux_config_doc::ConfigDocSchema>::default_values(),
            })",
            index_placeholder,
            item_ty,
        ));
    }
    if nested.map_key.is_some() || nested.list_index.is_some() {
        return Err(Error::spanned(
            ty,
            "config_doc map_key/list_index is only valid for map/list fields",
        ));
    }
    let nested_ty = option_inner_type(ty).unwrap_or(ty);
    Ok(tokens!(
        "Some(bmux_config_doc::NestedFieldDoc::Inline {
            fields: <#nested_ty as bmux_config_doc::ConfigDocSchema>::field_docs(),
            defaults: <#nested_ty as bmux_config_doc::ConfigDocSchema>::default_values(),
        })",
        nested_ty,
    ))
}

/// The `default_values()` statement serializing one field's default.
fn default_value_entry(
    field_name: &str,
    field_ident: &switchy_macro_toolkit::Ident,
) -> TokenStream {
    tokens!(
        r#"m.insert(
            #field_name.to_string(),
            bmux_toml::to_value(&d.#field_ident)
                .map(|v| {
                    if v.is_table() || v.is_array() {
                        bmux_toml::to_string_pretty(&v)
                            .unwrap_or_default()
                            .trim()
                            .to_string()
                    } else {
                        let s = v.to_string();
                        s.trim_matches('"').to_string()
                    }
                })
                .unwrap_or_else(|_| "—".to_string()),
        );"#,
        field_name,
        field_ident,
    )
}

fn expand_config_doc(input: &DeriveInput<'_>) -> Result<TokenStream> {
    let name = input.ident;

    let Data::Struct(fields) = &input.data else {
        return Err(Error::spanned(
            input.tokens,
            "ConfigDoc can only be derived for structs",
        ));
    };

    let section = extract_section_name(&input.attrs).unwrap_or_else(|| {
        // Fall back to snake_case of struct name without "Config" suffix
        let s = name.name.as_str();
        to_snake_case(s.strip_suffix("Config").unwrap_or(s))
    });

    let struct_doc = extract_doc_comment(&input.attrs);

    let Fields::Named(fields) = fields else {
        return Err(Error::spanned(
            input.tokens,
            "ConfigDoc requires named fields",
        ));
    };

    let mut field_doc_entries = Vec::new();
    let mut default_value_entries = TokenStream::new();

    for field in fields {
        let Some(field_ident) = field.ident else {
            continue;
        };

        // Only process pub fields
        if !matches!(field.vis, Visibility::Public(_)) {
            continue;
        }

        let field_name = field_ident.name.clone();
        let doc_comment = extract_doc_comment(&field.attrs);

        // Compile error for missing doc comments
        if doc_comment.is_empty() {
            return Err(Error::new(
                field_ident.span,
                format!(
                    "ConfigDoc: field `{field_name}` in `{name}` is missing a doc comment. \
                     All config fields must be documented."
                ),
            ));
        }

        let type_display = type_to_display(field.ty);
        let nested = extract_nested_doc_config(&field.attrs)?;
        let enum_values_expr = if nested.enabled {
            tokens!("None")
        } else {
            field_enum_values(&field.attrs, field.ty)
        };
        let nested_expr = field_nested(nested, field.ty)?;

        field_doc_entries.push(tokens!(
            "bmux_config_doc::FieldDoc {
                toml_key: #field_name,
                type_display: #type_display,
                description: #doc_comment,
                enum_values: #enum_values_expr,
                nested: #nested_expr,
            }",
            field_name,
            type_display,
            doc_comment,
            enum_values_expr,
            nested_expr,
        ));

        default_value_entries.extend(default_value_entry(&field_name, field_ident));
    }

    let field_doc_entries = separated(&field_doc_entries, ',');
    Ok(tokens!(
        "impl bmux_config_doc::ConfigDocSchema for #name {
            fn section_name() -> &'static str {
                #section
            }

            fn section_description() -> &'static str {
                #struct_doc
            }

            fn field_docs() -> ::std::vec::Vec<bmux_config_doc::FieldDoc> {
                ::std::vec![#field_doc_entries]
            }

            fn default_values() -> ::std::collections::BTreeMap<String, String> {
                let d = <Self as ::std::default::Default>::default();
                let mut m = ::std::collections::BTreeMap::new();
                #default_value_entries
                m
            }
        }",
        name,
        section,
        struct_doc,
        field_doc_entries,
        default_value_entries,
    ))
}

/// Every `ConfigDoc`/`ConfigDocEnum` form must expand to the tokens recorded in
/// `tests/expansions` (from the `syn`-based implementation this crate had before, over bmux's
/// config types and hand-written error cases).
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
                    Some("ConfigDoc") => super::expand_config_doc,
                    Some("ConfigDocEnum") => super::expand_config_doc_enum,
                    other => panic!("{}: unknown derive {other:?}", case.name),
                };
                DeriveInput::parse(input.trees())
                    .and_then(|input| expand(&input))
                    .unwrap_or_else(|error| error.to_compile_error())
            },
        );
    }
}
