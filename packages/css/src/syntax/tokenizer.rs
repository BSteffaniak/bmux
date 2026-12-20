//! The CSS Syntax Level 3 tokenizer (section 4).

use std::borrow::Cow;

use super::token::{Number, Span, SyntaxError, SyntaxErrorKind, Token};

/// Preprocesses the input stream (CSS Syntax 3, section 3.3): CR, CRLF and FF become LF and
/// NUL becomes U+FFFD. Borrowed when nothing changes.
#[must_use]
pub fn preprocess(input: &str) -> Cow<'_, str> {
    if !input.bytes().any(|byte| matches!(byte, b'\r' | 0x0c | 0)) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len() + 8);
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\u{c}' => out.push('\n'),
            '\0' => out.push('\u{FFFD}'),
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

/// Tokenizer options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenizerOptions {
    /// Produce `<unicode-range-token>` for `U+...` as the 2014 Candidate Recommendation did.
    /// The current specification only reads unicode ranges inside the `unicode-range`
    /// descriptor, so this is off by default (it would turn the selector `u+a` into a range).
    pub unicode_range_tokens: bool,
}

/// A tokenizer over preprocessed input.
#[derive(Debug, Clone)]
pub struct Tokenizer<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
    options: TokenizerOptions,
    errors: Vec<SyntaxError>,
}

const fn is_name_start_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

const fn is_name_byte(byte: u8) -> bool {
    is_name_start_byte(byte) || byte.is_ascii_digit() || byte == b'-'
}

const fn is_whitespace_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n')
}

const fn is_non_printable(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{e}'..='\u{1f}' | '\u{7f}')
}

impl<'a> Tokenizer<'a> {
    /// A tokenizer over `input`, which must already be preprocessed (see [`preprocess`]).
    #[must_use]
    pub const fn new(input: &'a str) -> Self {
        Self::with_options(
            input,
            TokenizerOptions {
                unicode_range_tokens: false,
            },
        )
    }

    /// A tokenizer with options.
    #[must_use]
    pub const fn with_options(input: &'a str, options: TokenizerOptions) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
            options,
            errors: Vec::new(),
        }
    }

    /// The recoverable errors seen so far.
    #[must_use]
    pub fn errors(&self) -> &[SyntaxError] {
        &self.errors
    }

    /// Takes the recorded errors.
    pub fn take_errors(&mut self) -> Vec<SyntaxError> {
        std::mem::take(&mut self.errors)
    }

    /// The current byte offset.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.pos
    }

    fn error(&mut self, kind: SyntaxErrorKind) {
        self.errors.push(SyntaxError {
            kind,
            offset: u32::try_from(self.pos).unwrap_or(u32::MAX),
        });
    }

    fn byte_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn advance_char(&mut self) -> Option<char> {
        let c = self.peek_char()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    /// Whether the two code points at `offset` are a valid escape.
    fn is_valid_escape_at(&self, offset: usize) -> bool {
        self.byte_at(offset) == Some(b'\\') && self.byte_at(offset + 1) != Some(b'\n')
    }

    /// Whether the three code points at `offset` would start an ident sequence.
    fn would_start_ident_at(&self, offset: usize) -> bool {
        match self.byte_at(offset) {
            Some(b'-') => match self.byte_at(offset + 1) {
                Some(byte) if is_name_start_byte(byte) || byte == b'-' => true,
                Some(b'\\') => self.is_valid_escape_at(offset + 1),
                _ => false,
            },
            Some(byte) if is_name_start_byte(byte) => true,
            Some(b'\\') => self.is_valid_escape_at(offset),
            _ => false,
        }
    }

    /// Whether the three code points at `offset` would start a number.
    fn would_start_number_at(&self, offset: usize) -> bool {
        match self.byte_at(offset) {
            Some(b'+' | b'-') => match self.byte_at(offset + 1) {
                Some(byte) if byte.is_ascii_digit() => true,
                Some(b'.') => self.byte_at(offset + 2).is_some_and(|b| b.is_ascii_digit()),
                _ => false,
            },
            Some(b'.') => self.byte_at(offset + 1).is_some_and(|b| b.is_ascii_digit()),
            Some(byte) => byte.is_ascii_digit(),
            None => false,
        }
    }

    /// Consumes comments (section 4.3.2).
    fn consume_comments(&mut self) {
        while self.byte_at(0) == Some(b'/') && self.byte_at(1) == Some(b'*') {
            if let Some(end) = self.input[self.pos + 2..].find("*/") {
                self.pos += 2 + end + 2;
            } else {
                self.pos = self.bytes.len();
                self.error(SyntaxErrorKind::EofInComment);
            }
        }
    }

    /// Consumes an escaped code point (section 4.3.7); the backslash is already consumed.
    fn consume_escape(&mut self) -> char {
        let Some(byte) = self.byte_at(0) else {
            self.error(SyntaxErrorKind::InvalidEscape);
            return '\u{FFFD}';
        };
        if byte.is_ascii_hexdigit() {
            let mut value = 0u32;
            let mut digits = 0;
            while digits < 6 {
                match self.byte_at(0) {
                    Some(b) if b.is_ascii_hexdigit() => {
                        value = value * 16 + char::from(b).to_digit(16).unwrap_or(0);
                        self.pos += 1;
                        digits += 1;
                    }
                    _ => break,
                }
            }
            if self.byte_at(0).is_some_and(is_whitespace_byte) {
                self.pos += 1;
            }
            if value == 0 {
                return '\u{FFFD}';
            }
            return char::from_u32(value).unwrap_or('\u{FFFD}');
        }
        self.advance_char().unwrap_or('\u{FFFD}')
    }

    /// Consumes an ident sequence (section 4.3.11).
    fn consume_ident_sequence(&mut self) -> String {
        let mut out = String::new();
        loop {
            let start = self.pos;
            while self.byte_at(0).is_some_and(is_name_byte) {
                self.pos += 1;
            }
            // Name bytes include every byte >= 0x80, so this always ends on a char boundary.
            out.push_str(&self.input[start..self.pos]);
            if self.is_valid_escape_at(0) {
                self.pos += 1;
                out.push(self.consume_escape());
            } else {
                return out;
            }
        }
    }

    /// Consumes a number (section 4.3.12).
    fn consume_number(&mut self) -> Number {
        let start = self.pos;
        let mut is_integer = true;
        let has_sign = matches!(self.byte_at(0), Some(b'+' | b'-'));
        if has_sign {
            self.pos += 1;
        }
        while self.byte_at(0).is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.byte_at(0) == Some(b'.') && self.byte_at(1).is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 2;
            is_integer = false;
            while self.byte_at(0).is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.byte_at(0), Some(b'e' | b'E')) {
            let digits_at = if matches!(self.byte_at(1), Some(b'+' | b'-')) {
                2
            } else {
                1
            };
            if self.byte_at(digits_at).is_some_and(|b| b.is_ascii_digit()) {
                self.pos += digits_at + 1;
                is_integer = false;
                while self.byte_at(0).is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
        }
        let repr = &self.input[start..self.pos];
        let value = repr.parse::<f64>().unwrap_or(0.0);
        Number {
            value,
            is_integer,
            has_sign,
            repr_len: u32::try_from(self.pos - start).unwrap_or(u32::MAX),
        }
    }

    /// Consumes a numeric token (section 4.3.3).
    fn consume_numeric(&mut self) -> Token {
        let number = self.consume_number();
        if self.would_start_ident_at(0) {
            let unit = self.consume_ident_sequence();
            return Token::Dimension { number, unit };
        }
        if self.byte_at(0) == Some(b'%') {
            self.pos += 1;
            return Token::Percentage(number);
        }
        Token::Number(number)
    }

    /// Consumes a string token (section 4.3.5); the opening quote is already consumed.
    fn consume_string(&mut self, quote: u8) -> Token {
        let mut out = String::new();
        loop {
            let start = self.pos;
            while let Some(byte) = self.byte_at(0) {
                if byte == quote || byte == b'\\' || byte == b'\n' {
                    break;
                }
                self.pos += 1;
            }
            out.push_str(&self.input[start..self.pos]);
            match self.byte_at(0) {
                None => {
                    self.error(SyntaxErrorKind::EofInString);
                    return Token::QuotedString(out);
                }
                Some(b'\n') => {
                    self.error(SyntaxErrorKind::NewlineInString);
                    return Token::BadString;
                }
                Some(b'\\') => {
                    self.pos += 1;
                    match self.byte_at(0) {
                        None => {}
                        Some(b'\n') => self.pos += 1,
                        Some(_) => out.push(self.consume_escape()),
                    }
                }
                Some(_) => {
                    self.pos += 1;
                    return Token::QuotedString(out);
                }
            }
        }
    }

    fn consume_whitespace(&mut self) {
        while self.byte_at(0).is_some_and(is_whitespace_byte) {
            self.pos += 1;
        }
    }

    /// Consumes the remnants of a bad url (section 4.3.14).
    fn consume_bad_url_remnants(&mut self) {
        loop {
            match self.byte_at(0) {
                None => return,
                Some(b')') => {
                    self.pos += 1;
                    return;
                }
                Some(b'\\') if self.is_valid_escape_at(0) => {
                    self.pos += 1;
                    self.consume_escape();
                }
                Some(_) => {
                    self.advance_char();
                }
            }
        }
    }

    /// Consumes a url token (section 4.3.6); `url(` is already consumed.
    fn consume_url(&mut self) -> Token {
        let mut out = String::new();
        self.consume_whitespace();
        loop {
            let Some(c) = self.peek_char() else {
                self.error(SyntaxErrorKind::EofInUrl);
                return Token::Url(out);
            };
            match c {
                ')' => {
                    self.pos += 1;
                    return Token::Url(out);
                }
                ' ' | '\t' | '\n' => {
                    self.consume_whitespace();
                    match self.byte_at(0) {
                        None => {
                            self.error(SyntaxErrorKind::EofInUrl);
                            return Token::Url(out);
                        }
                        Some(b')') => {
                            self.pos += 1;
                            return Token::Url(out);
                        }
                        Some(_) => {
                            self.error(SyntaxErrorKind::BadUrl);
                            self.consume_bad_url_remnants();
                            return Token::BadUrl;
                        }
                    }
                }
                '"' | '\'' | '(' => {
                    self.error(SyntaxErrorKind::BadUrl);
                    self.consume_bad_url_remnants();
                    return Token::BadUrl;
                }
                c if is_non_printable(c) => {
                    self.error(SyntaxErrorKind::BadUrl);
                    self.consume_bad_url_remnants();
                    return Token::BadUrl;
                }
                '\\' => {
                    if self.is_valid_escape_at(0) {
                        self.pos += 1;
                        out.push(self.consume_escape());
                    } else {
                        self.error(SyntaxErrorKind::InvalidEscape);
                        self.consume_bad_url_remnants();
                        return Token::BadUrl;
                    }
                }
                c => {
                    self.pos += c.len_utf8();
                    out.push(c);
                }
            }
        }
    }

    /// Consumes an ident-like token (section 4.3.4).
    fn consume_ident_like(&mut self) -> Token {
        let name = self.consume_ident_sequence();
        if self.byte_at(0) == Some(b'(') {
            self.pos += 1;
            if name.eq_ignore_ascii_case("url") {
                while self.byte_at(0).is_some_and(is_whitespace_byte)
                    && self.byte_at(1).is_some_and(is_whitespace_byte)
                {
                    self.pos += 1;
                }
                let quote_next = match self.byte_at(0) {
                    Some(b'"' | b'\'') => true,
                    Some(b) if is_whitespace_byte(b) => {
                        matches!(self.byte_at(1), Some(b'"' | b'\''))
                    }
                    _ => false,
                };
                if quote_next {
                    return Token::Function(name);
                }
                return self.consume_url();
            }
            return Token::Function(name);
        }
        Token::Ident(name)
    }

    fn hex_digits(&mut self, max: usize) -> (u32, usize) {
        let mut value = 0u32;
        let mut count = 0;
        while count < max {
            match self.byte_at(0) {
                Some(b) if b.is_ascii_hexdigit() => {
                    value = value * 16 + char::from(b).to_digit(16).unwrap_or(0);
                    self.pos += 1;
                    count += 1;
                }
                _ => break,
            }
        }
        (value, count)
    }

    /// Consumes a unicode-range token; `U+` is already consumed.
    fn consume_unicode_range(&mut self) -> Token {
        let (value, digits) = self.hex_digits(6);
        let mut questions = 0;
        while digits + questions < 6 && self.byte_at(0) == Some(b'?') {
            self.pos += 1;
            questions += 1;
        }
        if questions > 0 {
            let shift = 4 * u32::try_from(questions).unwrap_or(0);
            let start = value.checked_shl(shift).unwrap_or(0);
            let end = start | (1u32.checked_shl(shift).unwrap_or(0).wrapping_sub(1));
            return Token::UnicodeRange { start, end };
        }
        let start = value;
        if self.byte_at(0) == Some(b'-') && self.byte_at(1).is_some_and(|b| b.is_ascii_hexdigit()) {
            self.pos += 1;
            let (end, _) = self.hex_digits(6);
            return Token::UnicodeRange { start, end };
        }
        Token::UnicodeRange { start, end: start }
    }

    /// Consumes the next token with its span, or `None` at the end of input.
    pub fn next_token(&mut self) -> Option<(Token, Span)> {
        self.consume_comments();
        let start = self.pos;
        let token = self.consume_token()?;
        let span = Span::new(
            u32::try_from(start).unwrap_or(u32::MAX),
            u32::try_from(self.pos).unwrap_or(u32::MAX),
        );
        Some((token, span))
    }

    /// Consumes a token (section 4.3.1), after comments.
    #[allow(clippy::too_many_lines)]
    // Mirrors the specification's single dispatch on the first code point.
    fn consume_token(&mut self) -> Option<Token> {
        let byte = self.byte_at(0)?;
        let token = match byte {
            b' ' | b'\t' | b'\n' => {
                self.consume_whitespace();
                Token::Whitespace
            }
            b'"' | b'\'' => {
                self.pos += 1;
                self.consume_string(byte)
            }
            b'#' => {
                if self.byte_at(1).is_some_and(is_name_byte) || self.is_valid_escape_at(1) {
                    self.pos += 1;
                    let is_id = self.would_start_ident_at(0);
                    let value = self.consume_ident_sequence();
                    Token::Hash { value, is_id }
                } else {
                    self.pos += 1;
                    Token::Delim('#')
                }
            }
            b'(' => self.single(Token::OpenParen),
            b')' => self.single(Token::CloseParen),
            b'[' => self.single(Token::OpenSquare),
            b']' => self.single(Token::CloseSquare),
            b'{' => self.single(Token::OpenCurly),
            b'}' => self.single(Token::CloseCurly),
            b',' => self.single(Token::Comma),
            b':' => self.single(Token::Colon),
            b';' => self.single(Token::Semicolon),
            b'+' => {
                if self.would_start_number_at(0) {
                    self.consume_numeric()
                } else {
                    self.single(Token::Delim('+'))
                }
            }
            b'-' => {
                if self.would_start_number_at(0) {
                    self.consume_numeric()
                } else if self.byte_at(1) == Some(b'-') && self.byte_at(2) == Some(b'>') {
                    self.pos += 3;
                    Token::Cdc
                } else if self.would_start_ident_at(0) {
                    self.consume_ident_like()
                } else {
                    self.single(Token::Delim('-'))
                }
            }
            b'.' => {
                if self.would_start_number_at(0) {
                    self.consume_numeric()
                } else {
                    self.single(Token::Delim('.'))
                }
            }
            b'<' => {
                if self.bytes[self.pos..].starts_with(b"<!--") {
                    self.pos += 4;
                    Token::Cdo
                } else {
                    self.single(Token::Delim('<'))
                }
            }
            b'@' => {
                if self.would_start_ident_at(1) {
                    self.pos += 1;
                    Token::AtKeyword(self.consume_ident_sequence())
                } else {
                    self.single(Token::Delim('@'))
                }
            }
            b'\\' => {
                if self.is_valid_escape_at(0) {
                    self.consume_ident_like()
                } else {
                    self.error(SyntaxErrorKind::InvalidEscape);
                    self.single(Token::Delim('\\'))
                }
            }
            b'~' | b'|' | b'^' | b'$' | b'*' => {
                if self.byte_at(1) == Some(b'=') {
                    self.pos += 2;
                    match byte {
                        b'~' => Token::IncludeMatch,
                        b'|' => Token::DashMatch,
                        b'^' => Token::PrefixMatch,
                        b'$' => Token::SuffixMatch,
                        _ => Token::SubstringMatch,
                    }
                } else if byte == b'|' && self.byte_at(1) == Some(b'|') {
                    self.pos += 2;
                    Token::Column
                } else {
                    self.single(Token::Delim(char::from(byte)))
                }
            }
            b'0'..=b'9' => self.consume_numeric(),
            b'u' | b'U'
                if self.options.unicode_range_tokens
                    && self.byte_at(1) == Some(b'+')
                    && self
                        .byte_at(2)
                        .is_some_and(|b| b.is_ascii_hexdigit() || b == b'?') =>
            {
                self.pos += 2;
                self.consume_unicode_range()
            }
            b if is_name_start_byte(b) => self.consume_ident_like(),
            _ => {
                let c = self.advance_char().unwrap_or('\u{FFFD}');
                Token::Delim(c)
            }
        };
        Some(token)
    }

    const fn single(&mut self, token: Token) -> Token {
        self.pos += 1;
        token
    }
}

impl Iterator for Tokenizer<'_> {
    type Item = (Token, Span);

    fn next(&mut self) -> Option<Self::Item> {
        self.next_token()
    }
}

/// Tokenizes preprocessed `input` into tokens with spans.
#[must_use]
pub fn tokenize(input: &str) -> Vec<(Token, Span)> {
    Tokenizer::new(input).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(input: &str) -> Vec<Token> {
        tokenize(input)
            .into_iter()
            .map(|(token, _)| token)
            .collect()
    }

    #[test]
    fn preprocessing_normalises_newlines_and_nul() {
        assert_eq!(preprocess("a\r\nb\rc\u{c}d\0"), "a\nb\nc\nd\u{FFFD}");
        assert!(matches!(preprocess("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn spans_cover_tokens() {
        let tokens = tokenize("a /* c */ 12px");
        assert_eq!(tokens[0].1, Span::new(0, 1));
        assert_eq!(tokens.last().map(|t| t.1), Some(Span::new(10, 14)));
    }

    #[test]
    fn unicode_range_option() {
        assert_eq!(kinds("u+a")[0], Token::Ident("u".into()));
        let mut tokenizer = Tokenizer::with_options(
            "u+a?",
            TokenizerOptions {
                unicode_range_tokens: true,
            },
        );
        assert_eq!(
            tokenizer.next_token().map(|t| t.0),
            Some(Token::UnicodeRange {
                start: 0xa0,
                end: 0xaf
            })
        );
    }
}
