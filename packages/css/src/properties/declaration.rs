//! Declaration blocks: parsing declarations into property declarations.

use std::sync::Arc;

use crate::syntax::{
    BlockItem, ComponentValue, Cursor, Declaration, Token, parse_block_contents,
    parse_component_values, preprocess,
};

use super::custom::{
    CustomDeclarationValue, CustomValue, UnparsedValue, contains_references, references_are_valid,
    trim,
};
use super::longhands::{
    CssWideKeyword, LonghandId, PropertyDeclaration, longhand_alias, parse_longhand,
};
use super::shorthands::{ShorthandId, shorthand_alias};

/// A property name: longhand, shorthand, or custom.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PropertyId {
    /// A longhand.
    Longhand(LonghandId),
    /// A shorthand.
    Shorthand(ShorthandId),
    /// A custom property (`--name`).
    Custom(Arc<str>),
}

impl PropertyId {
    /// The property for a name (ASCII case-insensitive except custom properties).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        if name.starts_with("--") {
            return Some(Self::Custom(Arc::from(name)));
        }
        let lower = name.to_ascii_lowercase();
        if let Some(id) = LonghandId::from_name(&lower).or_else(|| longhand_alias(&lower)) {
            return Some(Self::Longhand(id));
        }
        ShorthandId::from_name(&lower)
            .or_else(|| shorthand_alias(&lower))
            .map(Self::Shorthand)
    }
}

/// An ordered list of declarations with their importance.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PropertyDeclarationBlock {
    declarations: Vec<PropertyDeclaration>,
    important: Vec<bool>,
}

impl PropertyDeclarationBlock {
    /// An empty block.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            declarations: Vec::new(),
            important: Vec::new(),
        }
    }

    /// The declarations and their importance, in order.
    #[must_use]
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&PropertyDeclaration, bool)> {
        self.declarations.iter().zip(self.important.iter().copied())
    }

    /// The number of declarations.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.declarations.len()
    }

    /// Whether the block is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }

    /// Whether any declaration is `!important`.
    #[must_use]
    pub fn has_important(&self) -> bool {
        self.important.iter().any(|i| *i)
    }

    /// Whether any declaration is normal (not important).
    #[must_use]
    pub fn has_normal(&self) -> bool {
        self.important.iter().any(|i| !*i)
    }

    /// Appends a declaration, replacing an earlier one for the same property and importance.
    pub fn push(&mut self, declaration: PropertyDeclaration, important: bool) {
        let same = |existing: &PropertyDeclaration| match (existing, &declaration) {
            (PropertyDeclaration::Custom(a, _), PropertyDeclaration::Custom(b, _)) => a == b,
            (a, b) => a.id().is_some() && a.id() == b.id(),
        };
        if let Some(index) = self
            .declarations
            .iter()
            .zip(&self.important)
            .position(|(existing, imp)| *imp == important && same(existing))
        {
            self.declarations.remove(index);
            self.important.remove(index);
        }
        self.declarations.push(declaration);
        self.important.push(important);
    }

    /// Parses and appends a declaration, returning whether it was valid.
    pub fn push_parsed(&mut self, declaration: &Declaration) -> bool {
        let Some(parsed) = parse_property_declaration(&declaration.name, &declaration.value) else {
            return false;
        };
        for item in parsed {
            self.push(item, declaration.important);
        }
        true
    }

    /// Parses the declarations of a block's contents (nested rules are skipped).
    #[must_use]
    pub fn from_items(items: &[BlockItem]) -> Self {
        let mut block = Self::new();
        for item in items {
            if let BlockItem::Declaration(declaration) = item {
                block.push_parsed(declaration);
            }
        }
        block
    }

    /// Parses a `style` attribute.
    #[must_use]
    pub fn parse_style_attribute(text: &str) -> Self {
        let source = preprocess(text);
        let values = parse_component_values(&source);
        Self::from_items(&parse_block_contents(&values))
    }

    /// Parses one property value from text (as `CSSStyleDeclaration.setProperty` does).
    #[must_use]
    pub fn parse_property(name: &str, value: &str) -> Option<Vec<PropertyDeclaration>> {
        let source = preprocess(value);
        let values = parse_component_values(&source);
        parse_property_declaration(name, &values)
    }
}

/// Parses a declaration's value for property `name`, expanding shorthands. Returns `None`
/// when the property is unknown or the value invalid.
#[must_use]
pub fn parse_property_declaration(
    name: &str,
    value: &[ComponentValue],
) -> Option<Vec<PropertyDeclaration>> {
    let id = PropertyId::parse(name)?;
    let value = trim(value);
    if let PropertyId::Custom(name) = &id {
        if let [ComponentValue::Token(Token::Ident(ident), _)] = value
            && let Some(keyword) = CssWideKeyword::from_ident(ident)
        {
            return Some(vec![PropertyDeclaration::Custom(
                name.clone(),
                CustomDeclarationValue::CssWide(keyword),
            )]);
        }
        if !references_are_valid(value) {
            return None;
        }
        return Some(vec![PropertyDeclaration::Custom(
            name.clone(),
            CustomDeclarationValue::Value(Arc::new(CustomValue::new(value))),
        )]);
    }
    if value.is_empty() {
        return None;
    }
    let longhands: &[LonghandId] = match &id {
        PropertyId::Longhand(id) => std::slice::from_ref(id),
        PropertyId::Shorthand(shorthand) => shorthand.longhands(),
        PropertyId::Custom(_) => return None,
    };
    if let [ComponentValue::Token(Token::Ident(ident), _)] = value
        && let Some(keyword) = CssWideKeyword::from_ident(ident)
    {
        return Some(
            longhands
                .iter()
                .map(|id| PropertyDeclaration::CssWide(*id, keyword))
                .collect(),
        );
    }
    if contains_references(value) {
        if !references_are_valid(value) {
            return None;
        }
        let unparsed = Arc::new(UnparsedValue {
            values: value.into(),
            shorthand: match &id {
                PropertyId::Shorthand(shorthand) => Some(*shorthand),
                _ => None,
            },
        });
        return Some(
            longhands
                .iter()
                .map(|id| PropertyDeclaration::WithVariables(*id, unparsed.clone()))
                .collect(),
        );
    }
    let mut cursor = Cursor::new(value);
    let parsed = match &id {
        PropertyId::Longhand(id) => vec![parse_longhand(*id, &mut cursor).ok()?],
        PropertyId::Shorthand(shorthand) => shorthand.parse(&mut cursor).ok()?,
        PropertyId::Custom(_) => return None,
    };
    if !cursor.is_exhausted() {
        return None;
    }
    Some(parsed)
}

/// Re-parses a value after `var()` substitution for one longhand (picking it out of a
/// shorthand when declared through one).
#[must_use]
pub fn parse_substituted(
    longhand: LonghandId,
    shorthand: Option<ShorthandId>,
    values: &[ComponentValue],
) -> Option<PropertyDeclaration> {
    let values = trim(values);
    if let [ComponentValue::Token(Token::Ident(ident), _)] = values
        && let Some(keyword) = CssWideKeyword::from_ident(ident)
    {
        return Some(PropertyDeclaration::CssWide(longhand, keyword));
    }
    let mut cursor = Cursor::new(values);
    match shorthand {
        None => {
            let parsed = parse_longhand(longhand, &mut cursor).ok()?;
            cursor.is_exhausted().then_some(parsed)
        }
        Some(shorthand) => {
            let parsed = shorthand.parse(&mut cursor).ok()?;
            if !cursor.is_exhausted() {
                return None;
            }
            parsed
                .into_iter()
                .find(|declaration| declaration.id() == Some(longhand))
        }
    }
}
