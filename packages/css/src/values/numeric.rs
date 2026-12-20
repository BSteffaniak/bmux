//! Parsing of numeric values (numbers, percentages, dimensions), with math functions.

use crate::syntax::{ComponentValue, Cursor, ParseError, ParseResult, Token};

use super::calc::{
    AbsoluteResolver, CalcNode, CalcOptions, Leaf, PercentMode, is_math_function,
    parse_math_function,
};
use super::units::{Unit, UnitCategory};

/// A number, percentage or `none`, as colour channels take them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumberOrPercentage {
    /// A number.
    Number(f64),
    /// A percentage as written (50 for 50%).
    Percentage(f64),
    /// The `none` keyword.
    None,
}

/// Parses a math function whose result must be context free, returning its value and
/// category. Percentages are their own type.
fn context_free_math(
    cursor: &mut Cursor<'_>,
    percent: PercentMode,
) -> ParseResult<(f64, UnitCategory)> {
    cursor.try_parse(|cursor| {
        let function = cursor.expect_function()?;
        if !is_math_function(&function.name) {
            return Err(ParseError::new(function.span, "expected a math function"));
        }
        let (node, category) = parse_math_function(function, CalcOptions { percent })?;
        let value = match &node {
            CalcNode::Leaf(Leaf::Percentage(value) | Leaf::Number(value)) => *value,
            CalcNode::Leaf(Leaf::Dimension(value, unit)) => unit
                .to_canonical(*value)
                .ok_or_else(|| ParseError::new(function.span, "relative unit"))?,
            other => other
                .eval(&AbsoluteResolver::default())
                .ok_or_else(|| ParseError::new(function.span, "math needs context"))?,
        };
        Ok((value, category))
    })
}

/// Parses a `<number>` (including math functions that resolve to a number).
///
/// # Errors
///
/// Fails when the next value is not a number.
pub fn parse_number(cursor: &mut Cursor<'_>) -> ParseResult<f64> {
    if let Ok(number) = cursor.expect_number() {
        return Ok(number.value);
    }
    match context_free_math(cursor, PercentMode::Invalid)? {
        (value, UnitCategory::Number) => Ok(value),
        _ => Err(cursor.error("expected a number")),
    }
}

/// Parses a non-negative `<number>`.
///
/// # Errors
///
/// Fails when the next value is not a non-negative number. Math results are clamped instead.
pub fn parse_non_negative_number(cursor: &mut Cursor<'_>) -> ParseResult<f64> {
    cursor.try_parse(|cursor| {
        if let Ok(number) = cursor.expect_number() {
            if number.value < 0.0 {
                return Err(cursor.error("negative number"));
            }
            return Ok(number.value);
        }
        match context_free_math(cursor, PercentMode::Invalid)? {
            (value, UnitCategory::Number) => Ok(value.max(0.0)),
            _ => Err(cursor.error("expected a number")),
        }
    })
}

/// Parses an `<integer>` (math results are rounded to the nearest integer).
///
/// # Errors
///
/// Fails when the next value is not an integer.
pub fn parse_integer(cursor: &mut Cursor<'_>) -> ParseResult<i32> {
    if let Ok(value) = cursor.expect_integer() {
        return Ok(value);
    }
    match context_free_math(cursor, PercentMode::Invalid)? {
        (value, UnitCategory::Number) => {
            #[allow(clippy::cast_possible_truncation)]
            // Saturating conversion of a rounded value.
            Ok(value.round() as i32)
        }
        _ => Err(cursor.error("expected an integer")),
    }
}

/// Parses a `<number>` or `<percentage>` (and optionally `none`).
///
/// # Errors
///
/// Fails when the next value is none of these.
pub fn parse_number_or_percentage(
    cursor: &mut Cursor<'_>,
    allow_none: bool,
) -> ParseResult<NumberOrPercentage> {
    cursor.try_parse(|cursor| {
        let state = cursor.state();
        match cursor.next() {
            Some(ComponentValue::Token(Token::Number(n), _)) => {
                return Ok(NumberOrPercentage::Number(n.value));
            }
            Some(ComponentValue::Token(Token::Percentage(n), _)) => {
                return Ok(NumberOrPercentage::Percentage(n.value));
            }
            Some(ComponentValue::Token(Token::Ident(ident), _))
                if allow_none && ident.eq_ignore_ascii_case("none") =>
            {
                return Ok(NumberOrPercentage::None);
            }
            _ => cursor.reset(state),
        }
        match context_free_math(cursor, PercentMode::Pure)? {
            (value, UnitCategory::Number) => Ok(NumberOrPercentage::Number(value)),
            (value, UnitCategory::Percentage) => Ok(NumberOrPercentage::Percentage(value)),
            _ => Err(cursor.error("expected a number or percentage")),
        }
    })
}

/// Parses a `<percentage>` as written (50 for 50%).
///
/// # Errors
///
/// Fails when the next value is not a percentage.
pub fn parse_percentage(cursor: &mut Cursor<'_>) -> ParseResult<f64> {
    cursor.try_parse(|cursor| {
        let state = cursor.state();
        if let Some(ComponentValue::Token(Token::Percentage(n), _)) = cursor.next() {
            return Ok(n.value);
        }
        cursor.reset(state);
        match context_free_math(cursor, PercentMode::Pure)? {
            (value, UnitCategory::Percentage) => Ok(value),
            _ => Err(cursor.error("expected a percentage")),
        }
    })
}

/// Parses a value of a context-free dimension category (`<angle>`, `<time>`, `<frequency>`,
/// `<resolution>`), returning it in canonical units (deg, s, Hz, dppx).
///
/// # Errors
///
/// Fails when the next value is not of that category.
pub fn parse_dimension(cursor: &mut Cursor<'_>, category: UnitCategory) -> ParseResult<f64> {
    cursor.try_parse(|cursor| {
        let state = cursor.state();
        if let Some(ComponentValue::Token(Token::Dimension { number, unit }, span)) = cursor.next()
        {
            let unit =
                Unit::from_name(unit).ok_or_else(|| ParseError::new(*span, "unknown unit"))?;
            if unit.category() != category {
                return Err(ParseError::new(*span, "wrong unit category"));
            }
            return unit
                .to_canonical(number.value)
                .ok_or_else(|| ParseError::new(*span, "relative unit"));
        }
        cursor.reset(state);
        match context_free_math(cursor, PercentMode::Invalid)? {
            (value, found) if found == category => Ok(value),
            _ => Err(cursor.error("wrong category")),
        }
    })
}

/// Parses an `<angle>` in degrees; a unitless zero is accepted when `allow_unitless_zero`.
///
/// # Errors
///
/// Fails when the next value is not an angle.
pub fn parse_angle(cursor: &mut Cursor<'_>, allow_unitless_zero: bool) -> ParseResult<f64> {
    if allow_unitless_zero
        && let Ok(value) = cursor.try_parse(|cursor| match cursor.expect_number()? {
            n if n.value == 0.0 => Ok(0.0),
            _ => Err(cursor.error("expected an angle")),
        })
    {
        return Ok(value);
    }
    parse_dimension(cursor, UnitCategory::Angle)
}

/// Parses a `<time>` in seconds.
///
/// # Errors
///
/// Fails when the next value is not a time.
pub fn parse_time(cursor: &mut Cursor<'_>) -> ParseResult<f64> {
    parse_dimension(cursor, UnitCategory::Time)
}

/// Parses a hue: a number (degrees), an angle, or `none` when allowed. Returns degrees.
///
/// # Errors
///
/// Fails when the next value is not a hue.
pub fn parse_hue(cursor: &mut Cursor<'_>, allow_none: bool) -> ParseResult<Option<f64>> {
    if allow_none && cursor.expect_ident_matching("none").is_ok() {
        return Ok(None);
    }
    if let Ok(value) = parse_number(cursor) {
        return Ok(Some(value));
    }
    parse_dimension(cursor, UnitCategory::Angle).map(Some)
}
