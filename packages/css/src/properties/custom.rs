//! Custom properties, `var()` substitution and cycle detection (CSS Variables Level 1).

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use crate::stylesheet::PropertyRule;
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

/// Custom properties with the hash of their name, in the order of the hashes.
type ByHash = Vec<(u64, Arc<str>, Arc<CustomValue>)>;

/// Custom properties that many elements share.
#[derive(Debug, Default)]
struct Shared {
    values: BTreeMap<Arc<str>, Arc<CustomValue>>,
    /// The values by the hash of their name, in the order of the hashes, made when the first is
    /// looked up. Names are long and begin alike, so finding one by comparing them takes long,
    /// and styles look up as many as there are declarations with `var()`.
    by_hash: OnceLock<ByHash>,
}

impl Clone for Shared {
    fn clone(&self) -> Self {
        Self {
            values: self.values.clone(),
            by_hash: OnceLock::new(),
        }
    }
}

impl Shared {
    fn get(&self, name: &str) -> Option<&Arc<CustomValue>> {
        if self.values.len() < 8 {
            return self.values.get(name);
        }
        let by_hash = self.by_hash.get_or_init(|| {
            let mut all: ByHash = self
                .values
                .iter()
                .map(|(name, value)| (hash(name), Arc::clone(name), Arc::clone(value)))
                .collect();
            all.sort_unstable_by_key(|(hash, ..)| *hash);
            all
        });
        let hash = hash(name);
        let start = by_hash.partition_point(|(other, ..)| *other < hash);
        by_hash[start..]
            .iter()
            .take_while(|(other, ..)| *other == hash)
            .find(|(_, other, _)| &**other == name)
            .map(|(.., value)| value)
    }
}

/// A hash of `name`, eight bytes at a time.
fn hash(name: &str) -> u64 {
    const FACTOR: u64 = 0x9e37_79b9_7f4a_7c15;
    let mix = |hash: u64, word: u64| {
        let product = (hash ^ word).wrapping_mul(FACTOR);
        product ^ (product >> 32)
    };
    let (words, rest) = name.as_bytes().as_chunks::<8>();
    let hash = words.iter().fold(name.len() as u64, |hash, word| {
        mix(hash, u64::from_le_bytes(*word))
    });
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    mix(hash, u64::from_le_bytes(last))
}

/// Computed custom properties (absent names are the guaranteed-invalid value).
///
/// Design systems define them by the thousand at the root, and elements further down change a
/// few. So an element has what an ancestor has, shared, and what is different for it: a copy
/// costs what the differences do.
#[derive(Debug, Clone, Default)]
pub struct CustomProperties {
    shared: Arc<Shared>,
    /// What is not as in `shared`; `None`: absent.
    changed: BTreeMap<Arc<str>, Option<Arc<CustomValue>>>,
}

/// The changes that need no new [`CustomProperties::shared`], however few are shared.
const FEW_CHANGES: usize = 32;

impl CustomProperties {
    /// No custom properties.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The value of `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Arc<CustomValue>> {
        self.changed
            .get(name)
            .map_or_else(|| self.shared.get(name), Option::as_ref)
    }

    /// Sets the value of `name`.
    pub fn insert(&mut self, name: Arc<str>, value: Arc<CustomValue>) {
        self.changed.insert(name, Some(value));
    }

    /// Makes `name` absent.
    pub fn remove(&mut self, name: &str) {
        if let Some((name, _)) = self.shared.values.get_key_value(name) {
            self.changed.insert(Arc::clone(name), None);
        } else {
            self.changed.remove(name);
        }
    }

    /// The names and values that are there, in the order of the names.
    pub fn iter(&self) -> impl Iterator<Item = (&Arc<str>, &Arc<CustomValue>)> {
        let mut shared = self.shared.values.iter().peekable();
        let mut changed = self.changed.iter().peekable();
        std::iter::from_fn(move || {
            loop {
                let is_shared_next = match (shared.peek(), changed.peek()) {
                    (Some((a, _)), Some((b, _))) if a == b => {
                        shared.next();
                        false
                    }
                    (Some((a, _)), Some((b, _))) => a < b,
                    (a, _) => a.is_some(),
                };
                if is_shared_next {
                    return shared.next();
                }
                let (name, value) = changed.next()?;
                if let Some(value) = value {
                    return Some((name, value));
                }
            }
        })
    }

    /// Shares all of it with those that are made from it, if much changed.
    fn settle(&mut self) {
        if self.changed.len() <= FEW_CHANGES + self.shared.values.len() / 8 {
            return;
        }
        let shared = Arc::make_mut(&mut self.shared);
        shared.by_hash = OnceLock::new();
        let shared = &mut shared.values;
        for (name, value) in std::mem::take(&mut self.changed) {
            match value {
                Some(value) => shared.insert(name, value),
                None => shared.remove(&name),
            };
        }
    }
}

impl PartialEq for CustomProperties {
    fn eq(&self, other: &Self) -> bool {
        let same = |a: &Arc<CustomValue>, b: &Arc<CustomValue>| Arc::ptr_eq(a, b) || a == b;
        if Arc::ptr_eq(&self.shared, &other.shared) {
            return self.changed.keys().chain(other.changed.keys()).all(|name| {
                match (self.get(name), other.get(name)) {
                    (Some(a), Some(b)) => same(a, b),
                    (a, b) => a.is_none() && b.is_none(),
                }
            });
        }
        let mut others = other.iter();
        self.iter().all(|(name, value)| {
            others
                .next()
                .is_some_and(|(other_name, other)| name == other_name && same(value, other))
        }) && others.next().is_none()
    }
}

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

/// The custom properties that `@property` rules registered, by name.
pub type Registered = BTreeMap<Arc<str>, Arc<PropertyRule>>;

/// Custom properties of an element, and what registered ones are where it has none.
#[derive(Debug, Clone, Copy)]
pub struct WithInitial<'a> {
    /// The element's own.
    pub custom: &'a CustomProperties,
    /// Those there are rules for.
    pub registered: &'a Registered,
}

impl VariableLookup for WithInitial<'_> {
    fn custom(&mut self, name: &str) -> Option<Arc<CustomValue>> {
        let own = self.custom.get(name);
        own.or_else(|| self.registered.get(name)?.initial_value.as_ref())
            .cloned()
    }

    fn env(&mut self, name: &str) -> Option<Vec<ComponentValue>> {
        default_env(name)
    }
}

/// Whether `values` refer to a custom property that `is_one`.
pub fn mentions(values: &[ComponentValue], is_one: &dyn Fn(&str) -> bool) -> bool {
    values.iter().any(|value| match value {
        ComponentValue::Function(function) => {
            function.name.eq_ignore_ascii_case("var")
                && matches!(trim(&function.arguments).first(),
                    Some(ComponentValue::Token(Token::Ident(name), _)) if is_one(name))
                || mentions(&function.arguments, is_one)
        }
        ComponentValue::Block(block) => mentions(&block.contents, is_one),
        ComponentValue::Token(..) => false,
    })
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
///
/// A property that is `registered` and has no value here has its initial value
/// ([`WithInitial`]): were it put into every element's, a sheet that registers one would change
/// all styles.
#[must_use]
pub fn compute_custom_properties(
    parent: &Arc<CustomProperties>,
    declarations: &[(Arc<str>, &CustomDeclarationValue)],
    registered: &Registered,
) -> Arc<CustomProperties> {
    // (Registered ones may not be inherited.)
    let is_kept =
        |name: &Arc<str>, rule: &Arc<PropertyRule>| rule.inherits || parent.get(name).is_none();
    let is_inherited = registered.iter().all(|(name, rule)| is_kept(name, rule));
    if declarations.is_empty() && is_inherited {
        return parent.clone();
    }
    let mut map: CustomProperties = (**parent).clone();
    if !is_inherited {
        for (name, _) in registered
            .iter()
            .filter(|(name, rule)| !is_kept(name, rule))
        {
            map.remove(name);
        }
    }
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
        resolve_references(&mut map, &unresolved, registered);
    }
    map.settle();
    Arc::new(map)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    InProgress(usize),
    Done,
}

/// Tarjan-style resolution: every property on a cycle is removed; others are substituted.
fn resolve_references(map: &mut CustomProperties, roots: &[Arc<str>], registered: &Registered) {
    let mut state: BTreeMap<Arc<str>, Visit> = BTreeMap::new();
    let mut stack: Vec<Arc<str>> = Vec::new();
    for root in roots {
        if !state.contains_key(root) {
            visit(root, map, registered, &mut state, &mut stack);
        }
    }
}

/// Visits a property, returning the lowest stack index it reaches (for cycle detection).
fn visit(
    name: &Arc<str>,
    map: &mut CustomProperties,
    registered: &Registered,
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
        if let Some(reached) = visit(dep, map, registered, state, stack) {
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
        let mut lookup = WithInitial {
            custom: map,
            registered,
        };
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
        compute_custom_properties(&Arc::default(), &refs, &Registered::new())
    }

    fn text(map: &CustomProperties, name: &str) -> Option<String> {
        map.get(name).map(|v| v.to_css())
    }

    fn value(css: &str) -> Arc<CustomValue> {
        Arc::new(CustomValue::new(&parse_component_values(css)))
    }

    /// What was changed over what is shared reads, lists and compares as one map would.
    #[test]
    fn changes_over_shared_values_are_one_map() {
        let mut root = CustomProperties::new();
        for index in 0..200 {
            root.insert(format!("--p{index:03}").into(), value("1px"));
        }
        root.settle();
        assert!(root.changed.is_empty());
        let mut child = root.clone();
        assert!(Arc::ptr_eq(&child.shared, &root.shared));
        assert_eq!(child, root);
        child.insert("--p000".into(), value("2px"));
        child.insert("--a".into(), value("3px"));
        child.insert("--z".into(), value("4px"));
        child.remove("--p199");
        child.remove("--not-there");
        child.settle();
        assert!(Arc::ptr_eq(&child.shared, &root.shared));
        let mut flat = child.clone();
        let changed = std::mem::take(&mut flat.changed);
        let all = &mut Arc::make_mut(&mut flat.shared).values;
        for (name, value) in changed {
            match value {
                Some(value) => all.insert(name, value),
                None => all.remove(&name),
            };
        }
        assert!(child.iter().eq(flat.shared.values.iter()));
        assert_eq!(child.iter().count(), 201);
        assert_eq!(child, flat);
        assert_eq!(flat, child);
        assert_ne!(child, root);
        assert_ne!(root, flat);
        assert_eq!(text(&child, "--p000").as_deref(), Some("2px"));
        assert_eq!(text(&child, "--p001").as_deref(), Some("1px"));
        assert_eq!(text(&child, "--p199"), None);
        // Back to what it was: the same again, though it was changed.
        child.insert("--p000".into(), value("1px"));
        child.insert("--p199".into(), value("1px"));
        child.remove("--a");
        child.remove("--z");
        assert_eq!(child, root);
        assert_eq!(root, child);
    }

    #[test]
    fn many_changes_are_shared_anew() {
        let mut map = CustomProperties::new();
        for index in 0..=FEW_CHANGES {
            assert!(map.shared.values.is_empty());
            map.insert(format!("--{index}").into(), value("1"));
            map.settle();
        }
        assert!(map.changed.is_empty());
        assert_eq!(map.shared.values.len(), FEW_CHANGES + 1);
    }

    /// Names are found by their hash, also after what is shared changed.
    #[test]
    fn shared_names_are_found() {
        let name = |index: usize| format!("--color-{}-{index}", "x".repeat(index % 11));
        let mut map = CustomProperties::new();
        for round in 1..4 {
            for index in 0..round * 100 {
                map.insert(name(index).into(), value(&format!("{round}px")));
            }
            map.remove(&name(7));
            map.settle();
            assert!(map.changed.is_empty());
            for index in 0..400 {
                let expected = (index < round * 100 && index != 7).then(|| format!("{round}px"));
                assert_eq!(text(&map, &name(index)), expected, "{round} {index}");
            }
        }
        assert_eq!(text(&map, ""), None);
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
