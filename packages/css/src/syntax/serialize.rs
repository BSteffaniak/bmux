//! Serialization of tokens and component values (CSSOM, section 2.1 and CSS Syntax 3,
//! section 9).

use std::fmt::Write as _;

use super::parser::{BlockKind, ComponentValue};
use super::token::Token;

/// Appends `value` serialized as a CSS identifier.
pub fn write_identifier(out: &mut String, value: &str) {
    let mut chars = value.chars().peekable();
    if value == "-" {
        out.push_str("\\-");
        return;
    }
    let mut index = 0;
    let first_is_dash = value.starts_with('-');
    while let Some(c) = chars.next() {
        match c {
            '\0' => out.push('\u{FFFD}'),
            '\u{1}'..='\u{1f}' | '\u{7f}' => {
                let _ = write!(out, "\\{:x} ", u32::from(c));
            }
            '0'..='9' if index == 0 || (index == 1 && first_is_dash) => {
                let _ = write!(out, "\\{:x} ", u32::from(c));
            }
            c if c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() => {
                out.push(c);
            }
            c => {
                out.push('\\');
                out.push(c);
            }
        }
        index += 1;
    }
}

/// Appends `value` serialized as a double-quoted CSS string.
pub fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '\0' => out.push('\u{FFFD}'),
            '\u{1}'..='\u{1f}' | '\u{7f}' => {
                let _ = write!(out, "\\{:x} ", u32::from(c));
            }
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Appends a number in its shortest round-tripping form.
pub fn write_number(out: &mut String, value: f64) {
    if value == 0.0 {
        out.push('0');
    } else if value.fract() == 0.0 && value.abs() < 1e15 {
        let _ = write!(out, "{value:.0}");
    } else {
        let _ = write!(out, "{value}");
    }
}

fn number_string(value: f64) -> String {
    let mut out = String::new();
    write_number(&mut out, value);
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Ident,
    Function,
    Url,
    Number,
    Percentage,
    Dimension,
    AtKeyword,
    Hash,
    Cdc,
    OpenParen,
    Delim(char),
    Other,
}

fn class(value: &ComponentValue) -> Class {
    match value {
        ComponentValue::Function(function) => {
            if function.name.eq_ignore_ascii_case("url") {
                Class::Url
            } else {
                Class::Function
            }
        }
        ComponentValue::Block(block) if block.kind == BlockKind::Paren => Class::OpenParen,
        ComponentValue::Block(_) => Class::Other,
        ComponentValue::Token(token, _) => match token {
            Token::Ident(_) => Class::Ident,
            Token::Url(_) | Token::BadUrl => Class::Url,
            Token::Number(_) => Class::Number,
            Token::Percentage(_) => Class::Percentage,
            Token::Dimension { .. } => Class::Dimension,
            Token::AtKeyword(_) => Class::AtKeyword,
            Token::Hash { .. } => Class::Hash,
            Token::Cdc => Class::Cdc,
            Token::Delim(c) => Class::Delim(*c),
            _ => Class::Other,
        },
    }
}

/// Whether a comment is needed between two adjacent values so they re-tokenize the same.
fn needs_comment(first: Class, second: Class) -> bool {
    use Class::{
        AtKeyword, Cdc, Delim, Dimension, Function, Hash, Ident, Number, OpenParen, Percentage,
        Url,
    };
    let numeric_or_word = matches!(
        second,
        Ident | Function | Url | Delim('-') | Number | Percentage | Dimension
    );
    match first {
        Ident => numeric_or_word || matches!(second, Cdc | OpenParen),
        AtKeyword | Hash | Dimension => numeric_or_word || second == Cdc,
        Delim('#' | '-') => {
            matches!(second, Ident | Function | Url | Number | Percentage | Dimension)
                || (first == Delim('#') && second == Delim('-'))
        }
        Number => matches!(
            second,
            Ident | Function | Url | Number | Percentage | Dimension | Delim('%')
        ),
        Delim('@') => matches!(second, Ident | Function | Url | Delim('-')),
        Delim('.' | '+') => matches!(second, Number | Percentage | Dimension),
        Delim('/') => second == Delim('*'),
        _ => false,
    }
}

fn write_token(out: &mut String, token: &Token) {
    match token {
        Token::Ident(value) => write_identifier(out, value),
        Token::Function(name) => {
            write_identifier(out, name);
            out.push('(');
        }
        Token::AtKeyword(name) => {
            out.push('@');
            write_identifier(out, name);
        }
        Token::Hash { value, .. } => {
            out.push('#');
            write_identifier(out, value);
            if value.starts_with(|c: char| c.is_ascii_digit()) {
                // An unrestricted hash may start with a digit; keep it readable.
            }
        }
        Token::QuotedString(value) => write_string(out, value),
        Token::BadString => out.push_str("\"\n"),
        Token::Url(value) => {
            out.push_str("url(");
            write_string(out, value);
            out.push(')');
        }
        Token::BadUrl => out.push_str("url(())"),
        Token::Delim(c) => {
            if *c == '\\' {
                out.push_str("\\\n");
            } else {
                out.push(*c);
            }
        }
        Token::Number(number) => out.push_str(&number_string(number.value)),
        Token::Percentage(number) => {
            out.push_str(&number_string(number.value));
            out.push('%');
        }
        Token::Dimension { number, unit } => {
            out.push_str(&number_string(number.value));
            // A unit that starts like an exponent must be escaped.
            if unit.starts_with(['e', 'E'])
                && unit[1..].starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+')
            {
                let _ = write!(out, "\\{:x} ", u32::from(unit.as_bytes()[0]));
                write_identifier(out, &unit[1..]);
            } else {
                write_identifier(out, unit);
            }
        }
        Token::UnicodeRange { start, end } => {
            if start == end {
                let _ = write!(out, "U+{start:X}");
            } else {
                let _ = write!(out, "U+{start:X}-{end:X}");
            }
        }
        Token::Whitespace => out.push(' '),
        Token::Cdo => out.push_str("<!--"),
        Token::Cdc => out.push_str("-->"),
        Token::Colon => out.push(':'),
        Token::Semicolon => out.push(';'),
        Token::Comma => out.push(','),
        Token::IncludeMatch => out.push_str("~="),
        Token::DashMatch => out.push_str("|="),
        Token::PrefixMatch => out.push_str("^="),
        Token::SuffixMatch => out.push_str("$="),
        Token::SubstringMatch => out.push_str("*="),
        Token::Column => out.push_str("||"),
        Token::OpenParen => out.push('('),
        Token::CloseParen => out.push(')'),
        Token::OpenSquare => out.push('['),
        Token::CloseSquare => out.push(']'),
        Token::OpenCurly => out.push('{'),
        Token::CloseCurly => out.push('}'),
    }
}

/// Appends component values as CSS text that re-tokenizes to the same values.
pub fn write_component_values(out: &mut String, values: &[ComponentValue]) {
    let mut previous: Option<Class> = None;
    for value in values {
        let current = class(value);
        if let Some(previous) = previous
            && needs_comment(previous, current)
        {
            out.push_str("/**/");
        }
        write_component_value(out, value);
        previous = Some(current);
    }
}

/// Appends one component value.
pub fn write_component_value(out: &mut String, value: &ComponentValue) {
    match value {
        ComponentValue::Token(token, _) => write_token(out, token),
        ComponentValue::Function(function) => {
            write_identifier(out, &function.name);
            out.push('(');
            write_component_values(out, &function.arguments);
            out.push(')');
        }
        ComponentValue::Block(block) => {
            let (open, close) = match block.kind {
                BlockKind::Paren => ('(', ')'),
                BlockKind::Square => ('[', ']'),
                BlockKind::Curly => ('{', '}'),
            };
            out.push(open);
            write_component_values(out, &block.contents);
            out.push(close);
        }
    }
}

/// Serializes component values to CSS text.
#[must_use]
pub fn to_css(values: &[ComponentValue]) -> String {
    let mut out = String::new();
    write_component_values(&mut out, values);
    out
}

#[cfg(test)]
mod tests {
    use super::super::parser::parse_component_values;
    use super::*;

    fn round_trip(input: &str) {
        let values = parse_component_values(input);
        let css = to_css(&values);
        let again = parse_component_values(&css);
        let strip = |v: &[ComponentValue]| to_css(v);
        assert_eq!(strip(&again), css, "{input} -> {css}");
    }

    #[test]
    fn round_trips() {
        round_trip("a/**/b");
        round_trip("1/**/2 #x/**/-y");
        round_trip("rgb(1 2 3) [a] {b: c}");
        round_trip("'a\"b' url(x)");
        assert_eq!(to_css(&parse_component_values("a/**/b")), "a/**/b");
    }
}
