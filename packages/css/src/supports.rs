//! `@supports` conditions (CSS Conditional Rules Level 4).

use crate::properties::parse_property_declaration;
use crate::selectors::{Namespaces, SelectorContext, parse_selector_list};
use crate::syntax::{BlockKind, ComponentValue, Cursor, ParseError, ParseResult, Token};

/// A supports condition, evaluated when parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupportsCondition {
    /// `not ...`.
    Not(Box<Self>),
    /// `... and ...`.
    And(Vec<Self>),
    /// `... or ...`.
    Or(Vec<Self>),
    /// `(property: value)`.
    Declaration {
        /// The property.
        property: String,
        /// Whether the declaration parsed.
        supported: bool,
    },
    /// `selector(...)`.
    Selector {
        /// Whether the selector parsed.
        supported: bool,
    },
    /// `font-tech()` / `font-format()`.
    Font {
        /// Whether the technology or format is supported.
        supported: bool,
    },
    /// Unrecognized syntax (false).
    GeneralEnclosed,
}

impl SupportsCondition {
    /// Parses a condition.
    ///
    /// # Errors
    ///
    /// Fails on invalid syntax.
    pub fn parse(cursor: &mut Cursor<'_>, namespaces: &Namespaces) -> ParseResult<Self> {
        if cursor.expect_ident_matching("not").is_ok() {
            return Ok(Self::Not(Box::new(parse_in_parens(cursor, namespaces)?)));
        }
        let first = parse_in_parens(cursor, namespaces)?;
        let mut items = vec![first];
        let mut operator = None;
        loop {
            let state = cursor.state();
            let Ok(word) = cursor.expect_ident() else {
                break;
            };
            let is_and = match word.to_ascii_lowercase().as_str() {
                "and" => true,
                "or" => false,
                _ => {
                    cursor.reset(state);
                    break;
                }
            };
            if operator.is_some_and(|op| op != is_and) {
                return Err(cursor.error("mixed and/or"));
            }
            operator = Some(is_and);
            items.push(parse_in_parens(cursor, namespaces)?);
        }
        Ok(match operator {
            None => items.pop().unwrap_or(Self::GeneralEnclosed),
            Some(true) => Self::And(items),
            Some(false) => Self::Or(items),
        })
    }

    /// Parses condition text.
    #[must_use]
    pub fn parse_str(text: &str) -> Option<Self> {
        let source = crate::syntax::preprocess(text);
        let values = crate::syntax::parse_component_values(&source);
        let mut cursor = Cursor::new(&values);
        let condition = Self::parse(&mut cursor, &Namespaces::default()).ok()?;
        cursor.is_exhausted().then_some(condition)
    }

    /// Whether the condition holds.
    #[must_use]
    pub fn evaluate(&self) -> bool {
        match self {
            Self::Not(inner) => !inner.evaluate(),
            Self::And(items) => items.iter().all(Self::evaluate),
            Self::Or(items) => items.iter().any(Self::evaluate),
            Self::Declaration { supported, .. }
            | Self::Selector { supported }
            | Self::Font { supported } => *supported,
            Self::GeneralEnclosed => false,
        }
    }
}

/// Whether a declaration of `property` with `value` is supported (`CSS.supports()` with two
/// arguments). An `!important` is not part of a value.
#[must_use]
pub fn supports_declaration(property: &str, value: &str) -> bool {
    let source = crate::syntax::preprocess(value);
    let values = crate::syntax::parse_component_values(&source);
    // (What ends a declaration cannot be in one.)
    !values.iter().any(|value| value.is_token(&Token::Semicolon))
        && strip_important(&values).len() == values.len()
        && parse_property_declaration(property, &values).is_some()
}

/// Whether the condition `text` holds (`CSS.supports()` with one argument): as in `@supports`,
/// or a declaration without its parentheses.
#[must_use]
pub fn supports_condition(text: &str) -> bool {
    SupportsCondition::parse_str(text)
        .or_else(|| SupportsCondition::parse_str(&format!("({text})")))
        .is_some_and(|condition| condition.evaluate())
}

fn parse_in_parens(
    cursor: &mut Cursor<'_>,
    namespaces: &Namespaces,
) -> ParseResult<SupportsCondition> {
    let span = cursor.current_span();
    match cursor.next() {
        Some(ComponentValue::Block(block)) if block.kind == BlockKind::Paren => {
            let mut inner = Cursor::of_block(block);
            if let Ok(condition) = inner.try_parse(|c| {
                let condition = SupportsCondition::parse(c, namespaces)?;
                c.expect_exhausted()?;
                Ok::<_, ParseError>(condition)
            }) {
                return Ok(condition);
            }
            // A declaration: `ident : value`.
            let mut inner = Cursor::of_block(block);
            if let Ok(name) = inner.expect_ident()
                && inner.expect_token(&Token::Colon).is_ok()
            {
                let name = name.to_string();
                let value = inner.remaining();
                // `!important` is allowed inside supports declarations.
                let value = strip_important(value);
                let supported = parse_property_declaration(&name, value).is_some();
                return Ok(SupportsCondition::Declaration {
                    property: name,
                    supported,
                });
            }
            Ok(SupportsCondition::GeneralEnclosed)
        }
        Some(ComponentValue::Function(function)) => {
            let name = function.name.to_ascii_lowercase();
            let mut args = Cursor::of_function(function);
            match name.as_str() {
                "selector" => {
                    let supported =
                        parse_selector_list(&mut args, SelectorContext::new(namespaces))
                            .is_ok_and(|_| args.is_exhausted());
                    Ok(SupportsCondition::Selector { supported })
                }
                "font-tech" => {
                    let supported = args.expect_ident().is_ok_and(|tech| {
                        matches!(
                            tech.to_ascii_lowercase().as_str(),
                            "variations" | "color-colrv0"
                        )
                    });
                    Ok(SupportsCondition::Font { supported })
                }
                "font-format" => {
                    let supported = args.expect_ident().is_ok_and(|format| {
                        matches!(
                            format.to_ascii_lowercase().as_str(),
                            "opentype" | "truetype" | "woff" | "woff2"
                        )
                    });
                    Ok(SupportsCondition::Font { supported })
                }
                _ => Ok(SupportsCondition::GeneralEnclosed),
            }
        }
        _ => Err(ParseError::new(span, "expected a supports condition")),
    }
}

fn strip_important(values: &[ComponentValue]) -> &[ComponentValue] {
    let significant: Vec<usize> = values
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, v)| !v.is_whitespace())
        .take(2)
        .map(|(i, _)| i)
        .collect();
    if let [last, bang] = significant[..]
        && matches!(&values[last], ComponentValue::Token(Token::Ident(word), _) if word.eq_ignore_ascii_case("important"))
        && values[bang].is_token(&Token::Delim('!'))
    {
        return &values[..bang];
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supports(text: &str) -> bool {
        SupportsCondition::parse_str(text).is_some_and(|c| c.evaluate())
    }

    #[test]
    fn declarations() {
        assert!(supports("(display: flex)"));
        assert!(supports("(display: grid) and (gap: 1em)"));
        assert!(!supports("(display: flexbox)"));
        assert!(!supports("(unknown-property: 1)"));
        assert!(supports("not (display: flexbox)"));
        assert!(supports("(display: flexbox) or (display: block)"));
        assert!(supports("(color: red !important)"));
        assert!(supports("(--custom: anything)"));
        assert!(supports("((display: flex))"));
        assert!(SupportsCondition::parse_str("(a: b) and (c: d) or (e: f)").is_none());
    }

    #[test]
    fn declarations_by_themselves() {
        assert!(supports_declaration("display", "grid"));
        assert!(supports_declaration("--any", "thing"));
        assert!(supports_declaration("width", "var(--any)"));
        assert!(!supports_declaration("display", "flexbox"));
        assert!(!supports_declaration("display", "grid !important"));
        assert!(!supports_declaration("--any", "a; b"));
        assert!(!supports_declaration(" display", "grid"));
        assert!(supports_condition("display: grid"));
        assert!(supports_condition(
            "(display: grid) and (not (display: flexbox))"
        ));
        assert!(supports_condition("selector(a > b)"));
        assert!(!supports_condition("display: flexbox"));
        assert!(!supports_condition("(display: grid) or display: block"));
        assert!(!supports_condition(""));
    }

    #[test]
    fn functions_and_unknown() {
        assert!(supports("selector(a > b:has(c))"));
        assert!(!supports("selector(:unknown)"));
        assert!(supports("font-format(woff2)"));
        assert!(!supports("font-tech(incremental)"));
        assert!(!supports("unknown(x)"));
        assert!(!supports("(foo bar)"));
    }
}
