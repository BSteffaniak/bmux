//! The `An+B` microsyntax (CSS Syntax Level 3, section 6).

use super::cursor::{Cursor, ParseResult};
use super::parser::ComponentValue;
use super::token::Token;

fn digits_value(digits: &str) -> Option<i32> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Saturate absurdly long values instead of rejecting them.
    Some(
        digits
            .parse::<i64>()
            .map_or(i32::MAX, |v| i32::try_from(v).unwrap_or(i32::MAX)),
    )
}

fn signless_integer(cursor: &mut Cursor<'_>) -> ParseResult<i32> {
    cursor.try_parse(|cursor| match cursor.next_token()? {
        Token::Number(number) if number.is_integer && !number.has_sign => number
            .int_value()
            .ok_or_else(|| cursor.error("expected an integer")),
        _ => Err(cursor.error("expected a signless integer")),
    })
}

/// Parses the optional `B` part after `An`.
fn parse_b(cursor: &mut Cursor<'_>, a: i32) -> (i32, i32) {
    let parsed = cursor.try_parse(|cursor| match cursor.next_token()? {
        Token::Number(number) if number.is_integer && number.has_sign => number
            .int_value()
            .ok_or_else(|| cursor.error("expected an integer")),
        Token::Delim('+') => signless_integer(cursor),
        Token::Delim('-') => signless_integer(cursor).map(i32::saturating_neg),
        _ => Err(cursor.error("expected B")),
    });
    (a, parsed.unwrap_or(0))
}

/// Parses an identifier-led form (`n`, `-n`, `n-`, `n-3`, `-n-3`, `even`, `odd`), where
/// `ident` is the identifier's unescaped value and `allow_dash_prefix` is false after `+`.
fn parse_ident_form(
    cursor: &mut Cursor<'_>,
    ident: &str,
    allow_dash_prefix: bool,
) -> ParseResult<(i32, i32)> {
    let lower = ident.to_ascii_lowercase();
    if allow_dash_prefix {
        match lower.as_str() {
            "even" => return Ok((2, 0)),
            "odd" => return Ok((2, 1)),
            _ => {}
        }
    }
    let (a, rest) = match lower.strip_prefix('-') {
        Some(rest) if allow_dash_prefix => (-1, rest),
        Some(_) => return Err(cursor.error("invalid An+B")),
        None => (1, lower.as_str()),
    };
    match rest {
        "n" => Ok(parse_b(cursor, a)),
        "n-" => Ok((a, signless_integer(cursor)?.saturating_neg())),
        _ => rest
            .strip_prefix("n-")
            .and_then(digits_value)
            .map(|b| (a, b.saturating_neg()))
            .ok_or_else(|| cursor.error("invalid An+B")),
    }
}

/// Parses `An+B`, returning `(A, B)`. Trailing input is left for the caller.
///
/// # Errors
///
/// Fails when the input does not start with a valid `An+B`.
pub fn parse_anb(cursor: &mut Cursor<'_>) -> ParseResult<(i32, i32)> {
    cursor.try_parse(|cursor| {
        let token = cursor.next_token()?;
        match token {
            Token::Number(number) if number.is_integer => Ok((0, number.int_value().unwrap_or(0))),
            Token::Dimension { number, unit } if number.is_integer => {
                let a = number.int_value().unwrap_or(0);
                let unit = unit.to_ascii_lowercase();
                match unit.as_str() {
                    "n" => Ok(parse_b(cursor, a)),
                    "n-" => Ok((a, signless_integer(cursor)?.saturating_neg())),
                    _ => unit
                        .strip_prefix("n-")
                        .and_then(digits_value)
                        .map(|b| (a, b.saturating_neg()))
                        .ok_or_else(|| cursor.error("invalid An+B")),
                }
            }
            Token::Ident(ident) => parse_ident_form(cursor, ident, true),
            Token::Delim('+') => match cursor.next_including_whitespace() {
                Some(ComponentValue::Token(Token::Ident(ident), _)) => {
                    parse_ident_form(cursor, ident, false)
                }
                _ => Err(cursor.error("invalid An+B")),
            },
            _ => Err(cursor.error("invalid An+B")),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::super::parser::parse_component_values;
    use super::*;

    fn anb(input: &str) -> Option<(i32, i32)> {
        let values = parse_component_values(input);
        let mut cursor = Cursor::new(&values);
        let value = parse_anb(&mut cursor).ok()?;
        cursor.expect_exhausted().ok()?;
        Some(value)
    }

    #[test]
    fn forms() {
        assert_eq!(anb("odd"), Some((2, 1)));
        assert_eq!(anb("-n+3"), Some((-1, 3)));
        assert_eq!(anb("+n - 2"), Some((1, -2)));
        assert_eq!(anb("2n- 1"), Some((2, -1)));
        assert_eq!(anb("+ n"), None);
        assert_eq!(anb("3 n"), None);
    }
}
