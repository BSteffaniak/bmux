//! The text in elements, and the strings it becomes.

use std::fmt::Write as _;

use crate::entities::entity;
use crate::lexer::is_line_end;
use crate::parser::{Parsed, fail};

/// Blanks at the ends of a line of text. (These are more than JavaScript has.)
const fn is_blank(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200b}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// The string for the text at `start`: its lines without the blanks around their ends, and
/// without those that are empty then, with a space between them. The blanks before the first and
/// after the last line stay. There is none if nothing is left.
pub fn text(source: &str, start: usize) -> Parsed<Option<String>> {
    let mut result = None;
    let mut at = 0;
    while at <= source.len() {
        let line = &source[at..];
        let length = line.find(is_line_end);
        let mut line = &line[..length.unwrap_or(line.len())];
        let line_start = at;
        at += line.len() + 1;
        // Longer line ends leave a line that is empty.
        while !source.is_char_boundary(at.min(source.len())) {
            at += 1;
        }
        // Blanks are text only if there is no other line.
        let only = line_start == 0 && length.is_none();
        if line.is_empty() || !only && line.chars().all(is_blank) {
            continue;
        }
        let kept = if line_start == 0 {
            line
        } else {
            line.trim_start_matches(is_blank)
        };
        let skipped = line.len() - kept.len();
        if length.is_some() {
            line = line.trim_end_matches(is_blank);
        }
        let result = result.get_or_insert_with(|| "\"".to_owned());
        if result.len() > 1 {
            result.push(' ');
        }
        decode(&line[skipped..], start + line_start + skipped, result)?;
    }
    Ok(result.map(|mut text| {
        text.push('"');
        text
    }))
}

/// The JavaScript string for the one of an attribute, which has entities but no escapes.
pub fn attribute(source: &str, start: usize) -> Parsed<String> {
    let mut result = "\"".to_owned();
    decode(source, start, &mut result)?;
    result.push('"');
    Ok(result)
}

/// A JavaScript string.
pub fn quoted(text: &str) -> String {
    let mut result = String::with_capacity(text.len() + 2);
    result.push('"');
    text.chars()
        .for_each(|c| push_code(u32::from(c), &mut result));
    result.push('"');
    result
}

fn push_code(code: u32, result: &mut String) {
    match char::from_u32(code) {
        Some(c @ ('"' | '\\')) => result.extend(['\\', c]),
        Some(c) if !c.is_control() && !is_line_end(c) => result.push(c),
        // Half of a surrogate pair too.
        _ => {
            let _ = write!(result, "\\u{code:04x}");
        }
    }
}

/// The number of a character: `65` or `x41`.
fn number(text: &str) -> Option<u32> {
    let (digits, radix) = text
        .strip_prefix('x')
        .map_or((text, 10), |digits| (digits, 16));
    let is_number = !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix));
    is_number.then(|| u32::from_str_radix(digits, radix).unwrap_or(u32::MAX))
}

/// Adds text to a string, with characters for its entities. Unknown ones stay.
fn decode(source: &str, start: usize, result: &mut String) -> Parsed<()> {
    let mut rest = source;
    while let Some(c) = rest.chars().next() {
        let at = start + source.len() - rest.len();
        let name = rest.strip_prefix('&');
        let name = name.and_then(|name| {
            let end = name.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '#')));
            end.filter(|end| name[*end..].starts_with(';'))
                .map(|end| &name[..end])
        });
        let code = name.and_then(|name| {
            name.strip_prefix('#')
                .map_or_else(|| entity(name).map(u32::from), number)
        });
        match (name, code) {
            (Some(_), Some(code)) if code > u32::from(char::MAX) => {
                return fail("there is no character with this number", at);
            }
            (Some(name), Some(code)) => {
                push_code(code, result);
                rest = &rest[name.len() + 2..];
            }
            _ => {
                push_code(u32::from(c), result);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_joined_with_a_space() {
        for (source, expected) in [
            ("a", Some("a")),
            ("  a  ", Some("  a  ")),
            (" ", Some(" ")),
            ("", None),
            (" \n ", None),
            ("\n", None),
            ("  a \n  b  ", Some("  a b  ")),
            ("\n a\r\n\r\n b \n", Some("a b")),
            ("a\u{2028}\u{200b}b\u{85}\u{2029}", Some("a b")),
            ("a\u{200b}", Some("a\u{200b}")),
            ("&lt;&#65;&#x42;&no;&;&lt", Some("<AB&no;&;&lt")),
            ("&nbsp;\n&nbsp;a", Some("\u{a0} \u{a0}a")),
        ] {
            let expected = expected.map(quoted);
            assert_eq!(text(source, 0), Ok(expected), "{source:?}");
        }
        assert_eq!(
            attribute("a\\\"\n&#xd800;&#0;", 0),
            Ok("\"a\\\\\\\"\\u000a\\ud800\\u0000\"".into())
        );
        assert_eq!(attribute("a&#x110000;", 5).map_err(|e| e.offset), Err(6));
    }
}
