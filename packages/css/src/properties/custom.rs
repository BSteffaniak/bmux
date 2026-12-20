//! Custom properties, `var()` substitution and cycle detection (CSS Variables Level 1).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::syntax::{ComponentValue, Function, SimpleBlock, Token, to_css};

use super::longhands::CssWideKeyword;
use super::shorthands::ShorthandId;

/// A custom property value: its component values, trimmed of surrounding whitespace.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomValue {
    /// The component values.
    pub values: Arc<[ComponentValue]>,
    /// Whether the value references `var()` or `env()`.
    pub has_references: bool,
}

impl CustomValue {
    /// A value from component values (trimmed).
    #[must_use]
    pub fn new(values: &[ComponentValue]) -> Self {
        let trimmed = trim(values);
        Self {
            has_references: contains_references(trimmed),
            values: trimmed.into(),
        }
    }

    /// The value as CSS text.
    #[must_use]
    pub fn to_css(&self) -> String {
        to_css(&self.values)
    }
}

/// The declared value of a custom property.
#[derive(Debug, Clone, PartialEq)]
pub enum CustomDeclarationValue {
    /// A value.
    Value(Arc<CustomValue>),
    /// A CSS-wide keyword.
    CssWide(CssWideKeyword),
}

/// A value with `var()` / `env()` references, kept as component values until computed-value
/// time.
#[derive(Debug, Clone, PartialEq)]
pub struct UnparsedValue {
    /// The value's component values.
    pub values: Arc<[ComponentValue]>,
    /// The shorthand it was declared through, if any.
    pub shorthand: Option<ShorthandId>,
}

/// Computed custom properties (absent names are the guaranteed-invalid value).
pub type CustomProperties = BTreeMap<Arc<str>, Arc<CustomValue>>;

/// Trims whitespace tokens from both ends.
#[must_use]
pub fn trim(values: &[ComponentValue]) -> &[ComponentValue] {
    let start = values
        .iter()
        .position(|v| !v.is_whitespace())
        .unwrap_or(values.len());
    let end = values
        .iter()
        .rposition(|v| !v.is_whitespace())
        .map_or(start, |i| i + 1);
    &values[start..end]
}

fn is_reference_function(function: &Function) -> bool {
    function.name.eq_ignore_ascii_case("var") || function.name.eq_ignore_ascii_case("env")
}

/// Whether the values contain `var()` or `env()` at any depth.
#[must_use]
pub fn contains_references(values: &[ComponentValue]) -> bool {
    values.iter().any(|value| match value {
        ComponentValue::Function(function) => {
            is_reference_function(function) || contains_references(&function.arguments)
        }
        ComponentValue::Block(block) => contains_references(&block.contents),
        ComponentValue::Token(..) => false,
    })
}

/// Whether every `var()` in the values has valid syntax (a custom property name, then an
/// optional comma and fallback).
#[must_use]
pub fn references_are_valid(values: &[ComponentValue]) -> bool {
    values.iter().all(|value| match value {
        ComponentValue::Function(function) if function.name.eq_ignore_ascii_case("var") => {
            let args = trim(&function.arguments);
            let valid_name = matches!(
                args.first(),
                Some(ComponentValue::Token(Token::Ident(name), _)) if name.starts_with("--")
            );
            let rest = trim(args.get(1..).unwrap_or(&[]));
            let valid_rest = rest.is_empty()
                || (rest.first().is_some_and(|v| v.is_token(&Token::Comma))
                    && references_are_valid(&rest[1..]));
            valid_name && valid_rest
        }
        ComponentValue::Function(function) if function.name.eq_ignore_ascii_case("env") => {
            let args = trim(&function.arguments);
            matches!(
                args.first(),
                Some(ComponentValue::Token(Token::Ident(_), _))
            ) && references_are_valid(&args[1..])
        }
        ComponentValue::Function(function) => references_are_valid(&function.arguments),
        ComponentValue::Block(block) => references_are_valid(&block.contents),
        ComponentValue::Token(..) => true,
    })
}

/// Looks up custom properties during substitution.
pub trait VariableLookup {
    /// The resolved value of a custom property, or `None` when guaranteed-invalid.
    fn custom(&mut self, name: &str) -> Option<Arc<CustomValue>>;

    /// The value of an environment variable (`env()`), if defined.
    fn env(&mut self, _name: &str) -> Option<Vec<ComponentValue>> {
        None
    }
}

impl VariableLookup for &CustomProperties {
    fn custom(&mut self, name: &str) -> Option<Arc<CustomValue>> {
        self.get(name).cloned()
    }

    fn env(&mut self, name: &str) -> Option<Vec<ComponentValue>> {
        default_env(name)
    }
}

/// Default environment variables: safe area insets are zero.
#[must_use]
pub fn default_env(name: &str) -> Option<Vec<ComponentValue>> {
    if name.starts_with("safe-area-inset-") || name.starts_with("safe-area-max-inset-") {
        return Some(crate::syntax::parse_component_values("0px"));
    }
    None
}

/// The maximum number of tokens a substitution may produce, guarding against exponential
/// growth ("billion laughs").
const MAX_SUBSTITUTED_VALUES: usize = 1 << 16;

/// Substitutes `var()` and `env()` references. Returns `None` when a reference is
/// guaranteed-invalid without a fallback (the declaration is then invalid at computed-value
/// time).
pub fn substitute(
    values: &[ComponentValue],
    lookup: &mut dyn VariableLookup,
) -> Option<Vec<ComponentValue>> {
    let mut out = Vec::with_capacity(values.len());
    substitute_into(values, lookup, &mut out, 0)?;
    Some(out)
}

fn substitute_into(
    values: &[ComponentValue],
    lookup: &mut dyn VariableLookup,
    out: &mut Vec<ComponentValue>,
    depth: usize,
) -> Option<()> {
    if depth > 64 {
        return None;
    }
    for value in values {
        if out.len() > MAX_SUBSTITUTED_VALUES {
            return None;
        }
        match value {
            ComponentValue::Function(function) if is_reference_function(function) => {
                let args = trim(&function.arguments);
                let name = match args.first() {
                    Some(ComponentValue::Token(Token::Ident(name), _)) => name.as_str(),
                    _ => return None,
                };
                let rest = trim(args.get(1..).unwrap_or(&[]));
                let fallback = if rest.first().is_some_and(|v| v.is_token(&Token::Comma)) {
                    Some(trim(&rest[1..]))
                } else {
                    None
                };
                let is_var = function.name.eq_ignore_ascii_case("var");
                let resolved: Option<Vec<ComponentValue>> = if is_var {
                    lookup.custom(name).map(|v| v.values.to_vec())
                } else {
                    lookup.env(name)
                };
                match (resolved, fallback) {
                    (Some(values), _) => out.extend(values),
                    (None, Some(fallback)) => substitute_into(fallback, lookup, out, depth + 1)?,
                    (None, None) => return None,
                }
            }
            ComponentValue::Function(function) if contains_references(&function.arguments) => {
                let mut arguments = Vec::new();
                substitute_into(&function.arguments, lookup, &mut arguments, depth + 1)?;
                out.push(ComponentValue::Function(Function {
                    name: function.name.clone(),
                    arguments,
                    span: function.span,
                }));
            }
            ComponentValue::Block(block) if contains_references(&block.contents) => {
                let mut contents = Vec::new();
                substitute_into(&block.contents, lookup, &mut contents, depth + 1)?;
                out.push(ComponentValue::Block(SimpleBlock {
                    kind: block.kind,
                    contents,
                    span: block.span,
                }));
            }
            other => out.push(other.clone()),
        }
    }
    Some(())
}

/// Collects the custom property names a value references directly.
fn references(values: &[ComponentValue], out: &mut Vec<Arc<str>>) {
    for value in values {
        match value {
            ComponentValue::Function(function) => {
                if function.name.eq_ignore_ascii_case("var")
                    && let Some(ComponentValue::Token(Token::Ident(name), _)) =
                        trim(&function.arguments).first()
                {
                    out.push(Arc::from(name.as_str()));
                }
                references(&function.arguments, out);
            }
            ComponentValue::Block(block) => references(&block.contents, out),
            ComponentValue::Token(..) => {}
        }
    }
}

/// Computes custom properties: applies the winning declarations over the inherited set, then
/// resolves references with cycle detection (properties in a cycle become guaranteed-invalid).
#[must_use]
pub fn compute_custom_properties(
    parent: &Arc<CustomProperties>,
    declarations: &[(Arc<str>, &CustomDeclarationValue)],
) -> Arc<CustomProperties> {
    if declarations.is_empty() {
        return parent.clone();
    }
    let mut map: CustomProperties = (**parent).clone();
    let mut unresolved: Vec<Arc<str>> = Vec::new();
    for (name, value) in declarations {
        match value {
            CustomDeclarationValue::Value(value) => {
                if value.has_references {
                    unresolved.push(name.clone());
                }
                map.insert(name.clone(), value.clone());
            }
            CustomDeclarationValue::CssWide(CssWideKeyword::Initial) => {
                map.remove(name);
            }
            CustomDeclarationValue::CssWide(_) => {
                // inherit / unset (custom properties inherit) / revert handled by the cascade.
                match parent.get(name) {
                    Some(value) => {
                        map.insert(name.clone(), value.clone());
                    }
                    None => {
                        map.remove(name);
                    }
                }
            }
        }
    }
    if !unresolved.is_empty() {
        resolve_references(&mut map, &unresolved);
    }
    Arc::new(map)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    InProgress(usize),
    Done,
}

/// Tarjan-style resolution: every property on a cycle is removed; others are substituted.
fn resolve_references(map: &mut CustomProperties, roots: &[Arc<str>]) {
    let mut state: BTreeMap<Arc<str>, Visit> = BTreeMap::new();
    let mut stack: Vec<Arc<str>> = Vec::new();
    for root in roots {
        if !state.contains_key(root) {
            visit(root, map, &mut state, &mut stack);
        }
    }
}

/// Visits a property, returning the lowest stack index it reaches (for cycle detection).
fn visit(
    name: &Arc<str>,
    map: &mut CustomProperties,
    state: &mut BTreeMap<Arc<str>, Visit>,
    stack: &mut Vec<Arc<str>>,
) -> Option<usize> {
    match state.get(name) {
        Some(Visit::Done) => return None,
        Some(Visit::InProgress(index)) => return Some(*index),
        None => {}
    }
    let Some(value) = map.get(name).cloned() else {
        state.insert(name.clone(), Visit::Done);
        return None;
    };
    if !value.has_references {
        state.insert(name.clone(), Visit::Done);
        return None;
    }
    let index = stack.len();
    if index > 1024 {
        map.remove(name);
        state.insert(name.clone(), Visit::Done);
        return None;
    }
    state.insert(name.clone(), Visit::InProgress(index));
    stack.push(name.clone());
    let mut low = index;
    let mut deps = Vec::new();
    references(&value.values, &mut deps);
    for dep in &deps {
        if let Some(reached) = visit(dep, map, state, stack) {
            low = low.min(reached);
        }
    }
    if low < index {
        // Part of a cycle rooted further down the stack; the root removes the cycle.
        return Some(low);
    }
    // `name` is the root of a strongly connected component.
    let component: Vec<Arc<str>> = stack.drain(index..).collect();
    let cyclic = component.len() > 1 || deps.iter().any(|d| d == name);
    for member in &component {
        state.insert(member.clone(), Visit::Done);
        if cyclic {
            map.remove(member);
        }
    }
    if !cyclic {
        let mut lookup: &CustomProperties = map;
        let substituted = substitute(&value.values, &mut lookup);
        match substituted {
            Some(values) => {
                let resolved = CustomValue {
                    values: trim(&values).into(),
                    has_references: false,
                };
                map.insert(name.clone(), Arc::new(resolved));
            }
            None => {
                map.remove(name);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse_component_values;

    fn declare(entries: &[(&str, &str)]) -> Arc<CustomProperties> {
        let values: Vec<(Arc<str>, CustomDeclarationValue)> = entries
            .iter()
            .map(|(name, value)| {
                (
                    Arc::from(*name),
                    CustomDeclarationValue::Value(Arc::new(CustomValue::new(
                        &parse_component_values(value),
                    ))),
                )
            })
            .collect();
        let refs: Vec<(Arc<str>, &CustomDeclarationValue)> =
            values.iter().map(|(n, v)| (n.clone(), v)).collect();
        compute_custom_properties(&Arc::new(CustomProperties::new()), &refs)
    }

    fn text(map: &CustomProperties, name: &str) -> Option<String> {
        map.get(name).map(|v| v.to_css())
    }

    #[test]
    fn simple_and_chained_references() {
        let map = declare(&[
            ("--a", "1px"),
            ("--b", "var(--a) solid"),
            ("--c", "var(--b)"),
        ]);
        assert_eq!(text(&map, "--b").as_deref(), Some("1px solid"));
        assert_eq!(text(&map, "--c").as_deref(), Some("1px solid"));
    }

    #[test]
    fn fallbacks() {
        let map = declare(&[("--a", "var(--missing, red)"), ("--b", "var(--missing)")]);
        assert_eq!(text(&map, "--a").as_deref(), Some("red"));
        assert_eq!(text(&map, "--b"), None);
    }

    #[test]
    fn cycles_are_invalid() {
        let map = declare(&[
            ("--a", "var(--b)"),
            ("--b", "var(--a)"),
            ("--c", "var(--c)"),
            ("--d", "var(--a, ok)"),
            ("--e", "fine"),
        ]);
        assert_eq!(text(&map, "--a"), None);
        assert_eq!(text(&map, "--b"), None);
        assert_eq!(text(&map, "--c"), None);
        // Referencing a cyclic property uses the fallback.
        assert_eq!(text(&map, "--d").as_deref(), Some("ok"));
        assert_eq!(text(&map, "--e").as_deref(), Some("fine"));
    }

    #[test]
    fn exponential_growth_is_bounded() {
        let mut entries = vec![("--v0".to_string(), "x x x x".to_string())];
        for i in 1..40 {
            let prev = format!("var(--v{})", i - 1);
            entries.push((format!("--v{i}"), format!("{prev} {prev} {prev} {prev}")));
        }
        let borrowed: Vec<(&str, &str)> = entries
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let map = declare(&borrowed);
        assert!(map.get("--v39").is_none());
    }

    #[test]
    fn var_syntax_validation() {
        assert!(references_are_valid(&parse_component_values("var(--a)")));
        assert!(references_are_valid(&parse_component_values("var(--a,)")));
        assert!(references_are_valid(&parse_component_values(
            "calc(var(--a, 1px) * 2)"
        )));
        assert!(!references_are_valid(&parse_component_values("var(a)")));
        assert!(!references_are_valid(&parse_component_values("var(--a b)")));
        assert!(!references_are_valid(&parse_component_values("var()")));
    }
}
