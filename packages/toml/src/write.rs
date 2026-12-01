//! Spelling keys and scalars as TOML text.
//!
//! Strings pick the most readable form that represents them exactly: basic (`"..."`) when
//! nothing needs escaping, then literal (`'...'`), then the multi-line forms, and escaped
//! basic strings as the last resort. Keys are bare when they can be.

use std::fmt::Write as _;

/// Bytes allowed in a bare key.
const fn is_bare_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Form {
    Literal,
    Basic,
    MlLiteral,
    MlBasic,
}

impl Form {
    const fn delimiter(self) -> &'static str {
        match self {
            Self::Literal => "'",
            Self::Basic => "\"",
            Self::MlLiteral => "'''",
            Self::MlBasic => "\"\"\"",
        }
    }

    const fn escaped(self) -> bool {
        matches!(self, Self::Basic | Self::MlBasic)
    }

    const fn multi_line(self) -> bool {
        matches!(self, Self::MlLiteral | Self::MlBasic)
    }
}

/// What a string contains that limits how it can be spelled.
#[derive(Default)]
struct StringTraits {
    /// Only bare-key characters, `.`, `/`, space and `:`: every form spells it as is.
    plain: bool,
    max_single_quotes: u8,
    max_double_quotes: u8,
    /// ASCII control characters other than tab and line feed.
    control: bool,
    backslash: bool,
    newline: bool,
}

impl StringTraits {
    fn of(text: &str) -> Self {
        let mut traits = Self::default();
        if text
            .bytes()
            .all(|b| is_bare_key_byte(b) || matches!(b, b'.' | b'/' | b' ' | b':'))
        {
            traits.plain = true;
            return traits;
        }
        let mut single_quotes = 0u8;
        let mut double_quotes = 0u8;
        for b in text.bytes() {
            single_quotes = if b == b'\'' {
                single_quotes.saturating_add(1)
            } else {
                0
            };
            double_quotes = if b == b'"' {
                double_quotes.saturating_add(1)
            } else {
                0
            };
            traits.max_single_quotes = traits.max_single_quotes.max(single_quotes);
            traits.max_double_quotes = traits.max_double_quotes.max(double_quotes);
            match b {
                b'\\' => traits.backslash = true,
                b'\t' => {}
                b'\n' => traits.newline = true,
                c if c <= 0x1f || c == 0x7f => traits.control = true,
                _ => {}
            }
        }
        traits
    }

    const fn form(&self) -> Form {
        let no_escapes = !self.control && !self.backslash;
        if no_escapes && self.max_double_quotes == 0 && !self.newline {
            Form::Basic
        } else if !self.control && self.max_single_quotes == 0 && !self.newline {
            Form::Literal
        } else if no_escapes && self.max_double_quotes <= 2 {
            Form::MlBasic
        } else if !self.control && self.max_single_quotes <= 2 {
            Form::MlLiteral
        } else if self.newline {
            Form::MlBasic
        } else {
            Form::Basic
        }
    }
}

/// Appends `text` as a TOML string value.
pub(crate) fn write_string(out: &mut String, text: &str) {
    let traits = StringTraits::of(text);
    write_quoted(out, text, traits.form(), traits.plain, traits.newline);
}

/// Appends `key` as a TOML key: bare when possible, otherwise quoted.
pub(crate) fn write_key(out: &mut String, key: &str) {
    let mut single_quote = false;
    let mut double_quote = false;
    let mut backslash = false;
    let mut control = false;
    if !key.is_empty() && key.bytes().all(is_bare_key_byte) {
        out.push_str(key);
        return;
    }
    for b in key.bytes() {
        match b {
            b'\'' => single_quote = true,
            b'"' => double_quote = true,
            b'\\' => backslash = true,
            b'\t' => {}
            c if c <= 0x1f || c == 0x7f => control = true,
            _ => {}
        }
    }
    let form = if !control && !backslash && !double_quote {
        Form::Basic
    } else if !control && !single_quote {
        Form::Literal
    } else {
        Form::Basic
    };
    write_quoted(out, key, form, false, false);
}

fn write_quoted(out: &mut String, text: &str, form: Form, plain: bool, newline: bool) {
    let delimiter = form.delimiter();
    out.push_str(delimiter);
    if plain {
        out.push_str(text);
        out.push_str(delimiter);
        return;
    }
    if newline && form.multi_line() {
        out.push('\n');
    }
    if form.escaped() {
        write_escaped(out, text, form.multi_line());
    } else {
        out.push_str(text);
    }
    out.push_str(delimiter);
}

/// Escapes for a basic string; multi-line strings keep line feeds and up to two quotes in a row.
fn write_escaped(out: &mut String, text: &str, multi_line: bool) {
    let max_quotes = if multi_line { 2 } else { 0 };
    let mut rest = text;
    while !rest.is_empty() {
        let mut clean_end = 0;
        let mut escape = None;
        let mut quotes = 0;
        for (index, &b) in rest.as_bytes().iter().enumerate() {
            if b == b'"' {
                quotes += 1;
                if quotes > max_quotes {
                    escape = Some("\\\"");
                    break;
                }
            } else {
                quotes = 0;
            }
            match b {
                0x08 => escape = Some("\\b"),
                0x09 => escape = Some("\\t"),
                0x0a if !multi_line => escape = Some("\\n"),
                0x0c => escape = Some("\\f"),
                0x0d => escape = Some("\\r"),
                b'\\' => escape = Some("\\\\"),
                c if c != b'\n' && c != b'"' && (c <= 0x1f || c == 0x7f) => break,
                _ => {}
            }
            if escape.is_some() {
                break;
            }
            clean_end = index + 1;
        }
        out.push_str(&rest[..clean_end]);
        match escape {
            Some(escape) => {
                out.push_str(escape);
                rest = &rest[clean_end + 1..];
            }
            None => {
                rest = &rest[clean_end..];
                if let Some(&b) = rest.as_bytes().first() {
                    let _ = write!(out, "\\u{:04X}", u32::from(b));
                    rest = &rest[1..];
                }
            }
        }
    }
}

/// Appends a float: always with a fraction or exponent, `inf`/`nan` spelled out.
pub(crate) fn write_float(out: &mut String, value: f64) {
    if value.is_nan() {
        out.push_str(if value.is_sign_negative() {
            "-nan"
        } else {
            "nan"
        });
    } else if value == 0.0 {
        out.push_str(if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        });
    } else if value % 1.0 == 0.0 {
        let _ = write!(out, "{value}.0");
    } else {
        let _ = write!(out, "{value}");
    }
}

/// Appends an `f32` the same way, using its own shortest spelling.
pub(crate) fn write_float32(out: &mut String, value: f32) {
    if value.is_nan() {
        out.push_str(if value.is_sign_negative() {
            "-nan"
        } else {
            "nan"
        });
    } else if value == 0.0 {
        out.push_str(if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        });
    } else if value % 1.0 == 0.0 {
        let _ = write!(out, "{value}.0");
    } else {
        let _ = write!(out, "{value}");
    }
}

#[cfg(test)]
mod tests {
    use super::{write_float, write_key, write_string};

    fn string(text: &str) -> String {
        let mut out = String::new();
        write_string(&mut out, text);
        out
    }

    fn key(text: &str) -> String {
        let mut out = String::new();
        write_key(&mut out, text);
        out
    }

    #[test]
    fn strings_pick_the_plainest_exact_form() {
        assert_eq!(string("plain text"), "\"plain text\"");
        assert_eq!(string("say \"hi\""), "'say \"hi\"'");
        assert_eq!(string("C:\\path"), "'C:\\path'");
        assert_eq!(string("two\nlines"), "\"\"\"\ntwo\nlines\"\"\"");
        assert_eq!(string("it's \\ \"x\""), "'''it's \\ \"x\"'''");
        assert_eq!(string("bell\u{7}"), "\"bell\\u0007\"");
        assert_eq!(string("tab\tand'quote\\"), "'''tab\tand'quote\\'''");
    }

    #[test]
    fn keys_are_bare_when_possible() {
        assert_eq!(key("plain_key-1"), "plain_key-1");
        assert_eq!(key(""), "\"\"");
        assert_eq!(key("a.b"), "\"a.b\"");
        assert_eq!(key("say \"x\""), "'say \"x\"'");
    }

    #[test]
    fn floats_always_look_like_floats() {
        let render = |value: f64| {
            let mut out = String::new();
            write_float(&mut out, value);
            out
        };
        assert_eq!(render(1.0), "1.0");
        assert_eq!(render(-0.0), "-0.0");
        assert_eq!(render(0.5), "0.5");
        assert_eq!(render(f64::INFINITY), "inf");
        assert_eq!(render(f64::NAN), "nan");
        assert_eq!(render(1e3), "1000.0");
    }
}
