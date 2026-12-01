//! Decodes and validates the text of single tokens: keys, scalars, comments and newlines.
//!
//! Spans in reported diagnostics are relative to the token and moved to the whole input by
//! [`Diagnostics::report_in`].

use std::borrow::Cow;

use crate::error::{Diagnostic, Diagnostics, Expected};
use crate::lexer::Encoding;
use crate::span::Span;

/// What an unquoted scalar turned out to be.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum ScalarKind {
    String,
    Boolean(bool),
    DateTime,
    Float,
    Integer(Radix),
}

impl ScalarKind {
    const fn invalid_description(self) -> &'static str {
        match self {
            Self::String => "invalid string",
            Self::Boolean(_) => "invalid boolean",
            Self::DateTime => "invalid date-time",
            Self::Float => "invalid float",
            Self::Integer(radix) => radix.invalid_description(),
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum Radix {
    Dec,
    Hex,
    Oct,
    Bin,
}

impl Radix {
    pub(crate) const fn value(self) -> u32 {
        match self {
            Self::Dec => 10,
            Self::Hex => 16,
            Self::Oct => 8,
            Self::Bin => 2,
        }
    }

    const fn invalid_description(self) -> &'static str {
        match self {
            Self::Dec => "invalid integer number",
            Self::Hex => "invalid hexadecimal number",
            Self::Oct => "invalid octal number",
            Self::Bin => "invalid binary number",
        }
    }

    const fn accepts(self, c: char) -> bool {
        match self {
            Self::Dec => c.is_ascii_digit(),
            Self::Hex => c.is_ascii_hexdigit(),
            Self::Oct => matches!(c, '0'..='7'),
            Self::Bin => matches!(c, '0'..='1'),
        }
    }
}

/// Decoded text: borrowed from the input until an escape forces a copy.
struct Output<'i>(Cow<'i, str>);

impl<'i> Output<'i> {
    const fn new() -> Self {
        Self(Cow::Borrowed(""))
    }

    fn push_str(&mut self, text: &'i str) {
        match &mut self.0 {
            Cow::Borrowed(current) if current.is_empty() => *current = text,
            current => current.to_mut().push_str(text),
        }
    }

    fn push_char(&mut self, c: char) {
        self.0.to_mut().push(c);
    }

    fn clear(&mut self) {
        self.0 = Cow::Borrowed("");
    }
}

/// A token's text and its position, for reporting diagnostics relative to the token.
struct Raw<'i, 'd> {
    text: &'i str,
    offset: usize,
    diagnostics: &'d mut Diagnostics,
}

impl Raw<'_, '_> {
    fn report(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.report_in(self.offset, diagnostic);
    }

    fn len(&self) -> usize {
        self.text.len()
    }
}

/// A cursor over part of a token: the remaining text and where it starts within the token.
#[derive(Copy, Clone)]
struct Cursor<'i> {
    rest: &'i str,
    at: usize,
}

impl<'i> Cursor<'i> {
    const fn new(rest: &'i str, at: usize) -> Self {
        Self { rest, at }
    }

    fn take(&mut self, len: usize) -> &'i str {
        let (taken, rest) = self.rest.split_at(len);
        self.rest = rest;
        self.at += len;
        taken
    }

    fn take_while(&mut self, keep: impl Fn(u8) -> bool) -> &'i str {
        let len = self
            .rest
            .bytes()
            .position(|b| !keep(b))
            .unwrap_or(self.rest.len());
        self.take(len)
    }

    fn next_char(&mut self) -> Option<char> {
        let c = self.rest.chars().next()?;
        self.take(c.len_utf8());
        Some(c)
    }

    fn first_byte(&self) -> Option<u8> {
        self.rest.as_bytes().first().copied()
    }

    fn here(&self) -> Span {
        Span::new(self.at, self.at)
    }
}

const ESCAPES: &[Expected] = &[
    Expected::Literal("b"),
    Expected::Literal("e"),
    Expected::Literal("f"),
    Expected::Literal("n"),
    Expected::Literal("r"),
    Expected::Literal("\\"),
    Expected::Literal("\""),
    Expected::Literal("x"),
    Expected::Literal("u"),
    Expected::Literal("U"),
];
const UNQUOTED_KEY_CHARS: &[Expected] = &[
    Expected::Description("letters"),
    Expected::Description("numbers"),
    Expected::Literal("-"),
    Expected::Literal("_"),
];
const CR_WITHOUT_LF: &str = "carriage return must be followed by newline";
const LF: &[Expected] = &[Expected::Literal("\n")];

const fn is_non_ascii(b: u8) -> bool {
    b >= 0x80
}

/// `literal-char`: tab, printable ASCII except `'`, and non-ASCII.
const fn is_literal_char(b: u8) -> bool {
    matches!(b, 0x09 | 0x20..=0x26 | 0x28..=0x7E) || is_non_ascii(b)
}

/// `basic-unescaped`: space, tab, printable ASCII except `"` and `\`, and non-ASCII.
const fn is_basic_unescaped(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | 0x21 | 0x23..=0x5B | 0x5D..=0x7E) || is_non_ascii(b)
}

const fn is_unquoted_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

/// Decodes a key token. Multi-line strings are reported but still decoded.
pub(crate) fn decode_key<'i>(
    text: &'i str,
    encoding: Option<Encoding>,
    offset: usize,
    diagnostics: &mut Diagnostics,
) -> Cow<'i, str> {
    let mut raw = Raw {
        text,
        offset,
        diagnostics,
    };
    let mut output = Output::new();
    match encoding {
        Some(Encoding::Literal) => literal_string(&mut raw, &mut output),
        Some(Encoding::Basic) => basic_string(&mut raw, &mut output),
        Some(multi_line @ (Encoding::MlLiteral | Encoding::MlBasic)) => {
            let description = if multi_line == Encoding::MlLiteral {
                "keys cannot be multi-line literal strings"
            } else {
                "keys cannot be multi-line basic strings"
            };
            let len = raw.len();
            raw.report(
                Diagnostic::new(description)
                    .expected(&[
                        Expected::Description("basic string"),
                        Expected::Description("literal string"),
                    ])
                    .at(Span::new(0, len)),
            );
            if multi_line == Encoding::MlLiteral {
                ml_literal_string(&mut raw, &mut output);
            } else {
                ml_basic_string(&mut raw, &mut output);
            }
        }
        None => unquoted_key(&mut raw, &mut output),
    }
    output.0
}

/// Decodes a value token, telling what kind of scalar it holds.
pub(crate) fn decode_scalar<'i>(
    text: &'i str,
    encoding: Option<Encoding>,
    offset: usize,
    diagnostics: &mut Diagnostics,
) -> (Cow<'i, str>, ScalarKind) {
    let mut raw = Raw {
        text,
        offset,
        diagnostics,
    };
    let mut output = Output::new();
    let kind = match encoding {
        Some(Encoding::Literal) => {
            literal_string(&mut raw, &mut output);
            ScalarKind::String
        }
        Some(Encoding::Basic) => {
            basic_string(&mut raw, &mut output);
            ScalarKind::String
        }
        Some(Encoding::MlLiteral) => {
            ml_literal_string(&mut raw, &mut output);
            ScalarKind::String
        }
        Some(Encoding::MlBasic) => {
            ml_basic_string(&mut raw, &mut output);
            ScalarKind::String
        }
        None => unquoted_scalar(&mut raw, &mut output),
    };
    (output.0, kind)
}

/// Comments hold tabs, printable ASCII and non-ASCII only.
pub(crate) fn validate_comment(text: &str, offset: usize, diagnostics: &mut Diagnostics) {
    if !text.starts_with('#') {
        diagnostics.report_in(
            offset,
            Diagnostic::new("missing comment start")
                .expected(&[Expected::Literal("#")])
                .at(Span::new(0, 0)),
        );
    }
    for (index, b) in text.bytes().enumerate() {
        if !(b == 0x09 || (0x20..=0x7E).contains(&b) || is_non_ascii(b)) {
            diagnostics.report_in(
                offset,
                Diagnostic::new("invalid comment character")
                    .expected(&[Expected::Description("printable characters")])
                    .at(Span::new(index, index)),
            );
        }
    }
}

/// A lone carriage return is not a line ending.
pub(crate) fn validate_newline(text: &str, offset: usize, diagnostics: &mut Diagnostics) {
    if text == "\r" {
        diagnostics.report_in(
            offset,
            Diagnostic::new(CR_WITHOUT_LF)
                .expected(LF)
                .at(Span::new(1, 1)),
        );
    }
}

fn literal_string<'i>(raw: &mut Raw<'i, '_>, output: &mut Output<'i>) {
    const INVALID: &str = "invalid literal string";
    let len = raw.len();
    let text = raw.text;
    let (start, body) = match text.strip_prefix('\'') {
        Some(body) => (1, body),
        None => {
            raw.report(
                Diagnostic::new(INVALID)
                    .expected(&[Expected::Literal("'")])
                    .at(Span::new(0, 0)),
            );
            (0, text)
        }
    };
    let body = body.strip_suffix('\'').unwrap_or_else(|| {
        raw.report(
            Diagnostic::new(INVALID)
                .expected(&[Expected::Literal("'")])
                .at(Span::new(len, len)),
        );
        body
    });
    for (index, b) in body.bytes().enumerate() {
        if !is_literal_char(b) {
            let at = start + index;
            raw.report(
                Diagnostic::new(INVALID)
                    .expected(&[Expected::Description("non-single-quote visible characters")])
                    .at(Span::new(at, at)),
            );
        }
    }
    output.push_str(body);
}

/// Drops the line break directly after an opening multi-line delimiter.
fn strip_start_newline(text: &str) -> (usize, &str) {
    if let Some(rest) = text.strip_prefix('\n') {
        (1, rest)
    } else if let Some(rest) = text.strip_prefix("\r\n") {
        (2, rest)
    } else {
        (0, text)
    }
}

fn ml_literal_string<'i>(raw: &mut Raw<'i, '_>, output: &mut Output<'i>) {
    const INVALID: &str = "invalid multi-line literal string";
    let len = raw.len();
    let text = raw.text;
    let (start, body) = match text.strip_prefix("'''") {
        Some(body) => (3, body),
        None => {
            raw.report(
                Diagnostic::new(INVALID)
                    .expected(&[Expected::Literal("'")])
                    .at(Span::new(0, 0)),
            );
            (0, text)
        }
    };
    let (skipped, body) = strip_start_newline(body);
    let start = start + skipped;
    let body = body.strip_suffix("'''").unwrap_or_else(|| {
        raw.report(
            Diagnostic::new(INVALID)
                .expected(&[Expected::Literal("'")])
                .at(Span::new(len, len)),
        );
        body.trim_end_matches('\'')
    });
    let bytes = body.as_bytes();
    for (index, &b) in bytes.iter().enumerate() {
        if b == b'\'' || b == b'\n' {
            continue;
        }
        if b == b'\r' {
            if bytes.get(index + 1) != Some(&b'\n') {
                let at = start + index + 1;
                raw.report(
                    Diagnostic::new(CR_WITHOUT_LF)
                        .expected(LF)
                        .at(Span::new(at, at)),
                );
            }
        } else if !is_literal_char(b) {
            let at = start + index;
            raw.report(
                Diagnostic::new(INVALID)
                    .expected(&[Expected::Description("non-single-quote characters")])
                    .at(Span::new(at, at)),
            );
        }
    }
    output.push_str(body);
}

fn basic_string<'i>(raw: &mut Raw<'i, '_>, output: &mut Output<'i>) {
    const INVALID: &str = "invalid basic string";
    let len = raw.len();
    let text = raw.text;
    let (start, body) = match text.strip_prefix('"') {
        Some(body) => (1, body),
        None => {
            raw.report(
                Diagnostic::new(INVALID)
                    .expected(&[Expected::Literal("\"")])
                    .at(Span::new(0, 0)),
            );
            (0, text)
        }
    };
    let body = body.strip_suffix('"').unwrap_or_else(|| {
        raw.report(
            Diagnostic::new(INVALID)
                .expected(&[Expected::Literal("\"")])
                .at(Span::new(len, len)),
        );
        body
    });
    let mut cursor = Cursor::new(body, start);
    output.push_str(cursor.take_while(is_basic_unescaped));
    while !cursor.rest.is_empty() {
        if cursor.rest.starts_with('\\') {
            cursor.take(1);
            let c = escape_seq_char(&mut cursor, raw);
            output.push_char(c);
        } else {
            let invalid_start = cursor.at;
            let invalid = cursor.take_while(|b| !(is_basic_unescaped(b) || b == b'\\'));
            raw.report(
                Diagnostic::new(INVALID)
                    .expected(&[
                        Expected::Description("non-double-quote visible characters"),
                        Expected::Literal("\\"),
                    ])
                    .at(Span::new(invalid_start, cursor.at)),
            );
            output.push_str(invalid);
        }
        output.push_str(cursor.take_while(is_basic_unescaped));
    }
}

fn escape_seq_char(cursor: &mut Cursor<'_>, raw: &mut Raw<'_, '_>) -> char {
    let start = *cursor;
    let Some(id) = cursor.next_char() else {
        raw.report(
            Diagnostic::new("missing escaped value")
                .expected(ESCAPES)
                .at(cursor.here()),
        );
        return '\\';
    };
    match id {
        'b' => '\u{8}',
        'e' => '\u{1b}',
        'f' => '\u{c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'x' => hex_escape(cursor, 2, raw),
        'u' => hex_escape(cursor, 4, raw),
        'U' => hex_escape(cursor, 8, raw),
        '\\' => '\\',
        '"' => '"',
        _ => {
            *cursor = start;
            raw.report(
                Diagnostic::new("missing escaped value")
                    .expected(ESCAPES)
                    .at(cursor.here()),
            );
            '\\'
        }
    }
}

fn hex_escape(cursor: &mut Cursor<'_>, digits: usize, raw: &mut Raw<'_, '_>) -> char {
    const UNICODE: &[Expected] = &[Expected::Description("unicode hexadecimal value")];
    let available = cursor
        .rest
        .bytes()
        .position(|b| !b.is_ascii_hexdigit())
        .unwrap_or(cursor.rest.len());
    let value_start = cursor.here();
    let value = cursor.take(available.min(digits));
    if value.len() != digits {
        raw.report(
            Diagnostic::new("too few unicode value digits")
                .expected(UNICODE)
                .at(cursor.here()),
        );
        return '\u{FFFD}';
    }
    u32::from_str_radix(value, 16)
        .ok()
        .and_then(char::from_u32)
        .unwrap_or_else(|| {
            raw.report(
                Diagnostic::new("invalid value")
                    .expected(UNICODE)
                    .at(value_start),
            );
            '\u{FFFD}'
        })
}

fn ml_basic_string<'i>(raw: &mut Raw<'i, '_>, output: &mut Output<'i>) {
    const INVALID: &str = "invalid multi-line basic string";
    let len = raw.len();
    let text = raw.text;
    let (start, body) = match text.strip_prefix("\"\"\"") {
        Some(body) => (3, body),
        None => {
            raw.report(
                Diagnostic::new(INVALID)
                    .expected(&[Expected::Literal("\"")])
                    .at(Span::new(0, 0)),
            );
            (0, text)
        }
    };
    let (skipped, body) = strip_start_newline(body);
    let body = body.strip_suffix("\"\"\"").unwrap_or_else(|| {
        raw.report(
            Diagnostic::new(INVALID)
                .expected(&[Expected::Literal("\"")])
                .at(Span::new(len, len)),
        );
        body
    });
    let is_unescaped = |b: u8| is_basic_unescaped(b) || b == b'"' || b == b'\n';
    let mut cursor = Cursor::new(body, start + skipped);
    output.push_str(cursor.take_while(is_unescaped));
    while !cursor.rest.is_empty() {
        if cursor.rest.starts_with('\\') {
            cursor.take(1);
            if matches!(cursor.first_byte(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                escaped_line_ending(&mut cursor, raw);
            } else {
                let c = escape_seq_char(&mut cursor, raw);
                output.push_char(c);
            }
        } else if cursor.rest.starts_with('\r') {
            let newline_len = if cursor.rest.starts_with("\r\n") {
                2
            } else {
                let at = cursor.at + 1;
                raw.report(
                    Diagnostic::new(CR_WITHOUT_LF)
                        .expected(LF)
                        .at(Span::new(at, at)),
                );
                1
            };
            output.push_str(cursor.take(newline_len));
        } else {
            let invalid_start = cursor.at;
            let invalid = cursor.take_while(|b| !(is_unescaped(b) || b == b'\\' || b == b'\r'));
            raw.report(
                Diagnostic::new(INVALID)
                    .expected(&[Expected::Literal("\\"), Expected::Description("characters")])
                    .at(Span::new(invalid_start, cursor.at)),
            );
            output.push_str(invalid);
        }
        output.push_str(cursor.take_while(is_unescaped));
    }
}

/// A backslash ending a line in a multi-line basic string trims the line break and all
/// whitespace up to the next non-whitespace character.
fn escaped_line_ending(cursor: &mut Cursor<'_>, raw: &mut Raw<'_, '_>) {
    cursor.take_while(|b| matches!(b, b' ' | b'\t'));
    let start = *cursor;
    match cursor.next_char() {
        Some('\n') => {}
        Some('\r') => {
            if cursor.first_byte() == Some(b'\n') {
                cursor.take(1);
            } else {
                raw.report(
                    Diagnostic::new(CR_WITHOUT_LF)
                        .expected(LF)
                        .at(cursor.here()),
                );
            }
        }
        _ => {
            *cursor = start;
            raw.report(
                Diagnostic::new("invalid multi-line basic string")
                    .expected(LF)
                    .at(cursor.here()),
            );
        }
    }
    loop {
        let before = cursor.at;
        cursor.take_while(|b| matches!(b, b' ' | b'\t' | b'\n'));
        if cursor.rest.starts_with('\r') {
            let newline_len = if cursor.rest.starts_with("\r\n") {
                2
            } else {
                let at = cursor.at + 1;
                raw.report(
                    Diagnostic::new(CR_WITHOUT_LF)
                        .expected(LF)
                        .at(Span::new(at, at)),
                );
                1
            };
            cursor.take(newline_len);
        }
        if cursor.at == before {
            break;
        }
    }
}

fn unquoted_key<'i>(raw: &mut Raw<'i, '_>, output: &mut Output<'i>) {
    let text = raw.text;
    if text.is_empty() {
        raw.report(
            Diagnostic::new("unquoted keys cannot be empty")
                .expected(UNQUOTED_KEY_CHARS)
                .at(Span::new(0, 0)),
        );
    }
    let mut run: Option<(usize, usize)> = None;
    for (index, _) in text
        .bytes()
        .enumerate()
        .filter(|&(_, b)| !is_unquoted_key_char(b))
    {
        match run {
            Some((start, end)) if index == end => run = Some((start, index + 1)),
            Some((start, end)) => {
                raw.report(
                    Diagnostic::new("invalid unquoted key")
                        .expected(UNQUOTED_KEY_CHARS)
                        .at(Span::new(start, end)),
                );
                run = Some((index, index + 1));
            }
            None => run = Some((index, index + 1)),
        }
    }
    if let Some((start, end)) = run {
        raw.report(
            Diagnostic::new("invalid unquoted key")
                .expected(UNQUOTED_KEY_CHARS)
                .at(Span::new(start, end)),
        );
    }
    output.push_str(text);
}

fn unquoted_scalar<'i>(raw: &mut Raw<'i, '_>, output: &mut Output<'i>) -> ScalarKind {
    let text = raw.text;
    let Some(&first) = text.as_bytes().first() else {
        return invalid_scalar(raw, output);
    };
    if !first.is_ascii_digit() && text.contains(' ') {
        return invalid_scalar(raw, output);
    }
    match first {
        b'+' | b'-' => signed_scalar(raw, output),
        b'_' | b'1'..=b'9' => datetime_or_number(raw, 0, output),
        b'0' => zero_prefixed(raw, 0, false, output),
        b'.' => {
            if valid_float(raw, 0) {
                number(raw, 0, ScalarKind::Float, output)
            } else {
                ScalarKind::Float
            }
        }
        b't' | b'T' => symbol(raw, "true", ScalarKind::Boolean(true), output),
        b'f' | b'F' => symbol(raw, "false", ScalarKind::Boolean(false), output),
        b'i' | b'I' => symbol(raw, "inf", ScalarKind::Float, output),
        b'n' | b'N' => symbol(raw, "nan", ScalarKind::Float, output),
        _ => invalid_scalar(raw, output),
    }
}

fn signed_scalar<'i>(raw: &mut Raw<'i, '_>, output: &mut Output<'i>) -> ScalarKind {
    let text = raw.text;
    let mut start = 1;
    let first = loop {
        let Some(&first) = text.as_bytes().get(start) else {
            return invalid_scalar(raw, output);
        };
        if !matches!(first, b'+' | b'-') {
            break first;
        }
        raw.report(
            Diagnostic::new("redundant numeric sign")
                .expected(&[])
                .at(Span::new(start, start + 1)),
        );
        start += 1;
    };
    match first {
        b'_' | b'1'..=b'9' => datetime_or_number(raw, start, output),
        b'0' => zero_prefixed(raw, start, true, output),
        b'.' => {
            if valid_float(raw, 0) {
                number(raw, 0, ScalarKind::Float, output)
            } else {
                ScalarKind::Float
            }
        }
        b'i' | b'I' => signed_symbol(raw, start, "inf", output),
        b'n' | b'N' => signed_symbol(raw, start, "nan", output),
        _ => invalid_scalar(raw, output),
    }
}

fn signed_symbol<'i>(
    raw: &mut Raw<'i, '_>,
    start: usize,
    symbol: &'static str,
    output: &mut Output<'i>,
) -> ScalarKind {
    let text = raw.text;
    output.clear();
    if &text[start..] == symbol {
        output.push_str(text);
    } else {
        let expected: &'static [Expected] = if symbol == "inf" {
            &[Expected::Literal("inf")]
        } else {
            &[Expected::Literal("nan")]
        };
        raw.report(
            Diagnostic::new(ScalarKind::Float.invalid_description())
                .expected(expected)
                .at(Span::new(start, text.len())),
        );
        output.push_str(symbol);
    }
    ScalarKind::Float
}

fn zero_prefixed<'i>(
    raw: &mut Raw<'i, '_>,
    start: usize,
    signed: bool,
    output: &mut Output<'i>,
) -> ScalarKind {
    let text = raw.text;
    let value = &text[start..];
    if value.len() == 1 {
        return number(raw, 0, ScalarKind::Integer(Radix::Dec), output);
    }
    let radix = match value.as_bytes()[1] {
        b'x' | b'X' => Radix::Hex,
        b'o' | b'O' => Radix::Oct,
        b'b' | b'B' => Radix::Bin,
        b'd' | b'D' => Radix::Dec,
        _ => return datetime_or_number(raw, start, output),
    };
    if value.contains(' ') {
        return invalid_scalar(raw, output);
    }
    if signed {
        raw.report(
            Diagnostic::new("integers with a radix cannot be signed")
                .expected(&[])
                .at(Span::new(0, 1)),
        );
    }
    if radix == Radix::Dec {
        raw.report(
            Diagnostic::new("redundant integer number prefix")
                .expected(&[])
                .at(Span::new(0, 2)),
        );
    } else if value.as_bytes()[1].is_ascii_uppercase() {
        let expected: &'static [Expected] = match radix {
            Radix::Hex => &[Expected::Literal("0x")],
            Radix::Oct => &[Expected::Literal("0o")],
            _ => &[Expected::Literal("0b")],
        };
        raw.report(
            Diagnostic::new("radix must be lowercase")
                .expected(expected)
                .at(Span::new(start, start + 2)),
        );
    }
    let kind = ScalarKind::Integer(radix);
    if valid_radixed(raw, start + 2, radix) {
        number(raw, start + 2, kind, output)
    } else {
        kind
    }
}

fn datetime_or_number<'i>(
    raw: &mut Raw<'i, '_>,
    start: usize,
    output: &mut Output<'i>,
) -> ScalarKind {
    let text = raw.text;
    let value = &text[start..];
    let Some(digits) = value.bytes().position(|b| !b.is_ascii_digit()) else {
        let kind = ScalarKind::Integer(Radix::Dec);
        return if no_leading_zero(raw, start) {
            number(raw, 0, kind, output)
        } else {
            kind
        };
    };
    let rest = &value[digits..];
    if rest.starts_with(['-', ':']) {
        output.clear();
        output.push_str(text);
        ScalarKind::DateTime
    } else if rest.contains(' ') {
        invalid_scalar(raw, output)
    } else if rest.contains(['.', 'e', 'E']) {
        if valid_float(raw, start) {
            number(raw, 0, ScalarKind::Float, output)
        } else {
            ScalarKind::Float
        }
    } else if rest.starts_with('_') {
        let kind = ScalarKind::Integer(Radix::Dec);
        if no_leading_zero(raw, start) {
            number(raw, 0, kind, output)
        } else {
            kind
        }
    } else {
        invalid_scalar(raw, output)
    }
}

/// Checks `mantissa[.fraction][e[sign]exponent]` from `start` to the end of the token.
fn valid_float(raw: &mut Raw<'_, '_>, start: usize) -> bool {
    let text = raw.text;
    let mut cursor = Cursor::new(&text[start..], start);
    let mut valid = dec_uint(&mut cursor, raw, false, "invalid mantissa");
    if cursor.rest.starts_with('.') {
        cursor.take(1);
        valid &= dec_uint(&mut cursor, raw, true, "invalid fraction");
    }
    if cursor.rest.starts_with(['e', 'E']) {
        cursor.take(1);
        if cursor.rest.starts_with(['+', '-']) {
            cursor.take(1);
        }
        valid &= dec_uint(&mut cursor, raw, true, "invalid exponent");
    }
    if !cursor.rest.is_empty() {
        let len = raw.len();
        raw.report(
            Diagnostic::new(ScalarKind::Float.invalid_description())
                .expected(&[])
                .at(Span::new(cursor.at, len)),
        );
        valid = false;
    }
    valid
}

fn dec_uint(
    cursor: &mut Cursor<'_>,
    raw: &mut Raw<'_, '_>,
    zero_prefix: bool,
    invalid_description: &'static str,
) -> bool {
    let start = *cursor;
    let mut digits = 0;
    while let Some(c) = cursor.rest.chars().next() {
        if c.is_ascii_digit() {
            digits += 1;
        } else if c != '_' {
            break;
        }
        cursor.next_char();
    }
    match digits {
        0 => {
            raw.report(
                Diagnostic::new(invalid_description)
                    .expected(&[Expected::Description("digits")])
                    .at(start.here()),
            );
            false
        }
        1 => true,
        _ if start.rest.starts_with('0') && !zero_prefix => {
            raw.report(
                Diagnostic::new("unexpected leading zero")
                    .expected(&[])
                    .at(Span::new(start.at, start.at + 1)),
            );
            false
        }
        _ => true,
    }
}

fn no_leading_zero(raw: &mut Raw<'_, '_>, start: usize) -> bool {
    if raw.text[start..].starts_with('0') {
        raw.report(
            Diagnostic::new("unexpected leading zero")
                .expected(&[])
                .at(Span::new(start, start + 1)),
        );
        false
    } else {
        true
    }
}

fn valid_radixed(raw: &mut Raw<'_, '_>, start: usize, radix: Radix) -> bool {
    let text = raw.text;
    let mut valid = true;
    let mut start = start;
    if text[start..].starts_with(['+', '-']) {
        let sign = text.find(['+', '-']).unwrap_or(start);
        raw.report(
            Diagnostic::new("unexpected sign")
                .expected(&[])
                .at(Span::new(sign, sign + 1)),
        );
        valid = false;
        start += 1;
    }
    for (index, c) in text[start..].char_indices() {
        if !radix.accepts(c) && c != '_' {
            let at = start + index;
            raw.report(Diagnostic::new(radix.invalid_description()).at(Span::new(at, at)));
            valid = false;
        }
    }
    valid
}

/// Copies the digits from `start`, dropping `_` separators and reporting misplaced ones.
fn number<'i>(
    raw: &mut Raw<'i, '_>,
    start: usize,
    kind: ScalarKind,
    output: &mut Output<'i>,
) -> ScalarKind {
    let text = raw.text;
    let bytes = text.as_bytes();
    let is_digit = |b: u8| {
        if kind == ScalarKind::Float {
            b.is_ascii_digit()
        } else {
            b.is_ascii_hexdigit()
        }
    };
    output.clear();
    let mut part_start = start;
    while part_start < text.len() {
        let separator = text[part_start..].find('_').map(|at| part_start + at);
        let part_end = separator.unwrap_or(text.len());
        if let Some(separator) = separator {
            let after = separator + 1;
            let misplaced = if separator > part_start {
                !is_digit(bytes[separator - 1])
            } else {
                part_start == start
            } || bytes.get(after).is_none_or(|&next| !is_digit(next));
            if misplaced {
                raw.report(
                    Diagnostic::new("`_` may only go between digits")
                        .expected(&[])
                        .at(Span::new(separator, after)),
                );
            }
        }
        if part_end > part_start {
            output.push_str(&text[part_start..part_end]);
        }
        part_start = separator.map_or(text.len(), |separator| separator + 1);
    }
    kind
}

fn symbol<'i>(
    raw: &mut Raw<'i, '_>,
    symbol: &'static str,
    kind: ScalarKind,
    output: &mut Output<'i>,
) -> ScalarKind {
    let text = raw.text;
    if text != symbol {
        if text.contains(' ') {
            return invalid_scalar(raw, output);
        }
        let expected: &'static [Expected] = match symbol {
            "true" => &[Expected::Literal("true")],
            "false" => &[Expected::Literal("false")],
            "inf" => &[Expected::Literal("inf")],
            _ => &[Expected::Literal("nan")],
        };
        let len = raw.len();
        raw.report(
            Diagnostic::new(kind.invalid_description())
                .expected(expected)
                .at(Span::new(0, len)),
        );
    }
    output.clear();
    output.push_str(symbol);
    kind
}

fn invalid_scalar<'i>(raw: &mut Raw<'i, '_>, output: &mut Output<'i>) -> ScalarKind {
    let text = raw.text;
    let quote: Option<&'static [Expected]> = if text.ends_with("'''") {
        Some(&[Expected::Literal("'''")])
    } else if text.ends_with("\"\"\"") {
        Some(&[Expected::Literal("\"\"\"")])
    } else if text.ends_with('\'') {
        Some(&[Expected::Literal("'")])
    } else if text.ends_with('"') {
        Some(&[Expected::Literal("\"")])
    } else {
        None
    };
    let diagnostic = match quote {
        Some(expected) => Diagnostic::new("missing opening quote")
            .expected(expected)
            .at(Span::new(0, 0)),
        None => Diagnostic::new("string values must be quoted")
            .expected(&[Expected::Description("literal string")])
            .at(Span::new(0, text.len())),
    };
    raw.report(diagnostic);
    output.clear();
    output.push_str(text);
    ScalarKind::String
}
