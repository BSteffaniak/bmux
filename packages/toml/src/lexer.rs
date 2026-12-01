//! Splits TOML text into tokens.
//!
//! Tokens only mark where a construct starts and ends; validating their contents is the
//! decoder's job, so the lexer never fails. Malformed strings end at the line break (or the
//! end of input) and are reported when decoded.

use crate::span::Span;

const BOM: &[u8] = b"\xEF\xBB\xBF";
const ML_LITERAL_DELIM: &[u8] = b"'''";
const ML_BASIC_DELIM: &[u8] = b"\"\"\"";
/// Bytes that end an atom. Quotes are left off so a missing opening quote stays inside it.
const ATOM_END: &[u8] = b".=,[]{} \t#\r\n";

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum TokenKind {
    Dot,
    Equals,
    Comma,
    LeftSquareBracket,
    RightSquareBracket,
    LeftCurlyBracket,
    RightCurlyBracket,
    Whitespace,
    Comment,
    Newline,
    LiteralString,
    BasicString,
    MlLiteralString,
    MlBasicString,
    /// Anything else up to the next delimiter: bare keys, numbers, booleans, dates.
    Atom,
    Eof,
}

impl TokenKind {
    /// The string encoding this token carries, if it is a string.
    pub(crate) const fn encoding(self) -> Option<Encoding> {
        match self {
            Self::LiteralString => Some(Encoding::Literal),
            Self::BasicString => Some(Encoding::Basic),
            Self::MlLiteralString => Some(Encoding::MlLiteral),
            Self::MlBasicString => Some(Encoding::MlBasic),
            _ => None,
        }
    }
}

/// The four TOML string forms.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum Encoding {
    Literal,
    Basic,
    MlLiteral,
    MlBasic,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct Token {
    pub(crate) kind: TokenKind,
    pub(crate) span: Span,
}

/// Tokenizes `input`, ending with one [`TokenKind::Eof`] token.
pub(crate) fn lex(input: &str) -> Vec<Token> {
    let bytes = input.as_bytes();
    let mut pos = if bytes.starts_with(BOM) { BOM.len() } else { 0 };
    let mut tokens = Vec::with_capacity(bytes.len() / 7 * 2);
    while let Some(&first) = bytes.get(pos) {
        let start = pos;
        let kind = match first {
            b'.' => single(&mut pos, TokenKind::Dot),
            b'=' => single(&mut pos, TokenKind::Equals),
            b',' => single(&mut pos, TokenKind::Comma),
            b'[' => single(&mut pos, TokenKind::LeftSquareBracket),
            b']' => single(&mut pos, TokenKind::RightSquareBracket),
            b'{' => single(&mut pos, TokenKind::LeftCurlyBracket),
            b'}' => single(&mut pos, TokenKind::RightCurlyBracket),
            b' ' | b'\t' => {
                pos = scan_while(bytes, pos, |b| matches!(b, b' ' | b'\t'));
                TokenKind::Whitespace
            }
            b'#' => {
                pos = scan_while(bytes, pos, |b| !matches!(b, b'\r' | b'\n'));
                TokenKind::Comment
            }
            b'\r' => {
                pos += if bytes.get(pos + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                TokenKind::Newline
            }
            b'\n' => single(&mut pos, TokenKind::Newline),
            b'\'' if bytes[pos..].starts_with(ML_LITERAL_DELIM) => {
                pos = ml_literal_end(bytes, pos);
                TokenKind::MlLiteralString
            }
            b'\'' => {
                pos = literal_end(bytes, pos);
                TokenKind::LiteralString
            }
            b'"' if bytes[pos..].starts_with(ML_BASIC_DELIM) => {
                pos = ml_basic_end(bytes, pos);
                TokenKind::MlBasicString
            }
            b'"' => {
                pos = basic_end(bytes, pos);
                TokenKind::BasicString
            }
            _ => {
                pos = scan_while(bytes, pos, |b| !ATOM_END.contains(&b));
                TokenKind::Atom
            }
        };
        tokens.push(Token {
            kind,
            span: Span::new(start, pos),
        });
    }
    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(pos, pos),
    });
    tokens
}

fn single(pos: &mut usize, kind: TokenKind) -> TokenKind {
    *pos += 1;
    kind
}

fn scan_while(bytes: &[u8], mut pos: usize, keep: impl Fn(u8) -> bool) -> usize {
    while bytes.get(pos).is_some_and(|&b| keep(b)) {
        pos += 1;
    }
    pos
}

/// `'...'`: through the closing quote, or up to (not including) a line feed.
fn literal_end(bytes: &[u8], start: usize) -> usize {
    let body = start + 1;
    match bytes[body..].iter().position(|&b| b == b'\'' || b == b'\n') {
        Some(offset) if bytes[body + offset] == b'\'' => body + offset + 1,
        Some(offset) => body + offset,
        None => bytes.len(),
    }
}

/// `'''...'''`, absorbing up to two extra quotes that belong to the content.
fn ml_literal_end(bytes: &[u8], start: usize) -> usize {
    let body = start + ML_LITERAL_DELIM.len();
    let end = find(bytes, body, ML_LITERAL_DELIM).map_or(bytes.len(), |at| at + 3);
    absorb_quotes(bytes, end, b'\'')
}

/// `"..."`: escapes skip a following quote or backslash; ends before a line feed.
fn basic_end(bytes: &[u8], start: usize) -> usize {
    let mut pos = start + 1;
    loop {
        let Some(offset) = bytes[pos..]
            .iter()
            .position(|&b| matches!(b, b'"' | b'\\' | b'\n'))
        else {
            return bytes.len();
        };
        let at = pos + offset;
        match bytes[at] {
            b'"' => return at + 1,
            b'\\' => pos = skip_escaped_quote(bytes, at + 1),
            _ => return at,
        }
    }
}

/// `"""..."""`, absorbing up to two extra quotes that belong to the content.
fn ml_basic_end(bytes: &[u8], start: usize) -> usize {
    let mut pos = start + ML_BASIC_DELIM.len();
    let end = loop {
        let Some(at) = (pos..bytes.len())
            .find(|&at| bytes[at] == b'\\' || bytes[at..].starts_with(ML_BASIC_DELIM))
        else {
            break bytes.len();
        };
        if bytes[at] == b'\\' {
            pos = skip_escaped_quote(bytes, at + 1);
        } else {
            break at + ML_BASIC_DELIM.len();
        }
    };
    absorb_quotes(bytes, end, b'"')
}

fn skip_escaped_quote(bytes: &[u8], pos: usize) -> usize {
    if matches!(bytes.get(pos), Some(b'\\' | b'"')) {
        pos + 1
    } else {
        pos
    }
}

fn absorb_quotes(bytes: &[u8], mut end: usize, quote: u8) -> usize {
    for _ in 0..2 {
        if bytes.get(end) != Some(&quote) {
            break;
        }
        end += 1;
    }
    end
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}
