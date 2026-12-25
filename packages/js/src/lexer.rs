//! The ECMAScript lexical grammar (ECMA-262 clause 12).
//!
//! The lexer works over UTF-8 source text and reports byte offsets. Goal symbols that the lexer
//! cannot decide by itself (a `/` that starts a regular expression, a `}` that continues a
//! template) are resolved by the parser through [`Lexer::rescan_regexp`] and
//! [`Lexer::rescan_template_continuation`].

use crate::unicode::{is_id_continue, is_id_start, is_js_whitespace, is_line_terminator};

/// A source range in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    /// Inclusive start offset.
    pub start: u32,
    /// Exclusive end offset.
    pub end: u32,
}

impl Span {
    /// Creates a span.
    #[must_use]
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }
}

/// A syntax error with the byte offset where it was detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    /// Human readable description.
    pub message: String,
    /// Byte offset into the source.
    pub offset: u32,
    /// Not the source's fault: it nests deeper than the stack allows (see [`crate::stack`]),
    /// which scripts see as a `RangeError`.
    pub too_deep: bool,
    /// Not the source's fault either: compiling it takes more memory than the heap bound
    /// leaves, which ends the script like any allocation past the bound.
    pub out_of_memory: bool,
}

impl SyntaxError {
    /// Whether `source`, which this error is about, may only be the beginning of a script:
    /// text after it could make it one. A prompt asks for another line then.
    #[must_use]
    pub fn is_unfinished(&self, source: &str) -> bool {
        match self.message.as_str() {
            // Reported where they start.
            "unterminated comment" | "unterminated template" => true,
            // Cannot go on in the next line.
            "unterminated regular expression" => false,
            _ => !self.too_deep && self.offset as usize >= source.trim_end().len(),
        }
    }

    /// The error for source nested deeper than the stack allows.
    #[must_use]
    pub fn too_deep(offset: u32) -> Self {
        Self {
            too_deep: true,
            out_of_memory: crate::stack::exhausted(),
            ..Self::new(crate::stack::TOO_DEEP, offset)
        }
    }

    /// Creates an error at `offset`.
    #[must_use]
    pub fn new(message: impl Into<String>, offset: u32) -> Self {
        Self {
            message: message.into(),
            offset,
            too_deep: false,
            out_of_memory: false,
        }
    }
}

impl core::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "SyntaxError: {} (at offset {})",
            self.message, self.offset
        )
    }
}

impl std::error::Error for SyntaxError {}

/// Punctuators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[allow(missing_docs)]
pub enum Punct {
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    Ellipsis,
    Semicolon,
    Comma,
    Lt,
    Gt,
    LtEq,
    GtEq,
    EqEq,
    NotEq,
    EqEqEq,
    NotEqEq,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    StarStar,
    PlusPlus,
    MinusMinus,
    Shl,
    Shr,
    UShr,
    Amp,
    Pipe,
    Caret,
    Bang,
    Tilde,
    AmpAmp,
    PipePipe,
    QuestionQuestion,
    Question,
    QuestionDot,
    Colon,
    Eq,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    StarStarEq,
    ShlEq,
    ShrEq,
    UShrEq,
    AmpEq,
    PipeEq,
    CaretEq,
    AmpAmpEq,
    PipePipeEq,
    QuestionQuestionEq,
    Arrow,
}

/// A template literal piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplatePart<'a> {
    /// The cooked value, or `None` when it has an invalid escape (allowed in tagged templates).
    pub cooked: Option<&'a [u16]>,
    /// The raw source text with line terminators normalized to LF.
    pub raw: &'a [u16],
    /// Whether this piece ends the template (`` ` ``) rather than a substitution (`${`).
    pub tail: bool,
    /// Offset of the first invalid escape, for an error in untagged templates.
    pub invalid_escape: Option<u32>,
}

/// Token kinds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TokenKind<'a> {
    /// An identifier name, including reserved words.
    Identifier {
        /// The name with escapes decoded (a slice of the source unless it has escapes).
        name: crate::ast::Name<'a>,
        /// Whether the source spelled it with a `\u` escape.
        escaped: bool,
    },
    /// `#name`.
    PrivateName(&'a str),
    /// A punctuator.
    Punct(Punct),
    /// A numeric literal.
    Number {
        /// The value.
        value: f64,
        /// A legacy octal (`017`) or non-octal decimal (`08`) literal.
        legacy_octal: bool,
    },
    /// A `BigInt` literal: radix and digits without separators or suffix.
    BigInt {
        /// 2, 8, 10 or 16.
        radix: u32,
        /// ASCII digits.
        digits: &'a str,
    },
    /// A string literal.
    String {
        /// The UTF-16 value.
        value: &'a [u16],
        /// Offset of a legacy octal or `\8`/`\9` escape (forbidden in strict code).
        octal_escape: Option<u32>,
    },
    /// A template piece: `` `...` `` or `` `...${ `` or `` }...${ `` or `` }...` ``.
    Template(TemplatePart<'a>),
    /// A regular expression literal.
    RegExp {
        /// The pattern source.
        body: &'a str,
        /// The flags.
        flags: &'a str,
    },
    /// End of input.
    Eof,
}

/// A token with its span and whether a line terminator precedes it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Token<'a> {
    /// What was scanned.
    pub kind: TokenKind<'a>,
    /// Where.
    pub span: Span,
    /// A line terminator (or a multi-line comment containing one) precedes this token.
    pub newline_before: bool,
}

impl Token<'_> {
    /// Whether the token is the punctuator `p`.
    #[must_use]
    pub fn is(&self, p: Punct) -> bool {
        matches!(self.kind, TokenKind::Punct(q) if q == p)
    }

    /// The identifier name if this is an unescaped identifier with that name.
    #[must_use]
    pub fn is_keyword(&self, kw: &str) -> bool {
        matches!(&self.kind, TokenKind::Identifier { name, escaped: false } if &**name == kw)
    }
}

/// [`ASCII_IDENT`] bit: the byte can start an identifier.
const IDENT_START: u8 = 1;
/// [`ASCII_IDENT`] bit: the byte can continue an identifier.
const IDENT_PART: u8 = 2;

/// ASCII bytes that start or continue identifiers (`$`, `_`, letters, and digits after the
/// first); non-ASCII bytes are zero (decoded and checked against Unicode on the slow path).
static ASCII_IDENT: [u8; 256] = {
    let mut t = [0_u8; 256];
    let mut c: u8 = 0;
    while c < 128 {
        if c.is_ascii_alphabetic() || c == b'$' || c == b'_' {
            t[c as usize] = IDENT_START | IDENT_PART;
        } else if c.is_ascii_digit() {
            t[c as usize] = IDENT_PART;
        }
        c += 1;
    }
    t
};

/// Lexer state. Cloning it is cheap, which the parser uses for backtracking.
#[derive(Debug, Clone)]
pub struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    module: bool,
    /// Where decoded strings, escaped names and template pieces go.
    arena: &'a crate::arena::Arena,
    /// Scratch space for decoding (shared by clones, used one token at a time).
    scratch: std::rc::Rc<Scratch>,
}

/// Reusable buffers for decoding tokens.
#[derive(Debug, Default)]
pub(crate) struct Scratch {
    units: std::cell::RefCell<Vec<u16>>,
    raw: std::cell::RefCell<Vec<u16>>,
    text: std::cell::RefCell<String>,
}

/// Pushes a code point as UTF-16.
pub fn push_utf16(out: &mut Vec<u16>, c: u32) {
    if c >= 0x1_0000 {
        let c = c - 0x1_0000;
        out.push(u16::try_from(0xD800 + (c >> 10)).unwrap_or(0xFFFD));
        out.push(u16::try_from(0xDC00 + (c & 0x3FF)).unwrap_or(0xFFFD));
    } else {
        out.push(u16::try_from(c).unwrap_or(0xFFFD));
    }
}

fn offset(pos: usize) -> u32 {
    u32::try_from(pos).unwrap_or(u32::MAX)
}

impl<'a> Lexer<'a> {
    /// Creates a lexer. `module` disables HTML-like comments (Annex B).
    #[must_use]
    pub fn new(src: &'a str, arena: &'a crate::arena::Arena, module: bool) -> Self {
        Self {
            src,
            pos: 0,
            module,
            arena,
            // Shared with every lexer of the arena (each uses it one token at a time).
            scratch: std::rc::Rc::clone(
                arena.spare().lexer.get_or_insert_with(std::rc::Rc::default),
            ),
        }
    }

    /// The arena tokens are decoded into.
    #[must_use]
    pub const fn arena(&self) -> &'a crate::arena::Arena {
        self.arena
    }

    /// Takes the scratch text buffer (empty); give it back with [`Self::put_text`].
    fn take_text(&self) -> String {
        let mut t = std::mem::take(&mut *self.scratch.text.borrow_mut());
        t.clear();
        t
    }

    fn put_text(&self, text: String) {
        *self.scratch.text.borrow_mut() = text;
    }

    /// Continues lexing at byte offset `pos` (a token boundary).
    pub const fn seek(&mut self, pos: usize) {
        self.pos = pos;
    }

    /// The source text.
    #[must_use]
    pub const fn source(&self) -> &'a str {
        self.src
    }

    /// The current byte offset.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.pos
    }

    #[inline]
    fn peek(&self) -> Option<char> {
        match self.src.as_bytes().get(self.pos) {
            Some(&b) if b < 0x80 => Some(char::from(b)),
            Some(_) => self.src[self.pos..].chars().next(),
            None => None,
        }
    }

    #[inline]
    fn peek_at(&self, n: usize) -> Option<char> {
        let bytes = self.src.as_bytes();
        // ASCII from here on: the n-th character is the n-th byte.
        if bytes[self.pos..].iter().take(n + 1).all(u8::is_ascii) {
            return bytes.get(self.pos + n).map(|&b| char::from(b));
        }
        self.src[self.pos..].chars().nth(n)
    }

    #[inline]
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += c.len_utf8();
            true
        } else {
            false
        }
    }

    fn err<T>(&self, msg: impl Into<String>) -> Result<T, SyntaxError> {
        Err(SyntaxError::new(msg, offset(self.pos)))
    }

    /// Skips a hashbang comment at the very start of the source.
    pub fn skip_hashbang(&mut self) {
        if self.pos == 0 && self.src.starts_with("#!") {
            while let Some(c) = self.peek() {
                if is_line_terminator(u32::from(c)) {
                    break;
                }
                self.bump();
            }
        }
    }

    /// Skips whitespace and comments; returns whether a line terminator was crossed.
    fn skip_trivia(&mut self) -> Result<bool, SyntaxError> {
        let mut newline = false;
        let at_start = self.pos == 0;
        // An HTML close comment is only allowed at the start of a line.
        let mut line_start = at_start;
        loop {
            // ASCII fast path: spaces, tabs and newlines, or the start of a token.
            match self.src.as_bytes().get(self.pos) {
                None => return Ok(newline),
                Some(b' ' | b'\t' | 0x0B | 0x0C) => {
                    self.pos += 1;
                    continue;
                }
                Some(b'\n' | b'\r') => {
                    self.pos += 1;
                    newline = true;
                    line_start = true;
                    continue;
                }
                Some(b'/' | b'<' | b'-') => {}
                Some(&b) if b < 0x80 => return Ok(newline),
                Some(_) => {}
            }
            let Some(c) = self.peek() else {
                return Ok(newline);
            };
            let cu = u32::from(c);
            if is_line_terminator(cu) {
                self.bump();
                newline = true;
                line_start = true;
            } else if is_js_whitespace(cu) {
                self.bump();
            } else if c == '/' && self.peek_at(1) == Some('/') {
                self.skip_line_comment();
            } else if c == '/' && self.peek_at(1) == Some('*') {
                let start = self.pos;
                let bytes = self.src.as_bytes();
                let mut i = self.pos + 2;
                loop {
                    match bytes.get(i) {
                        None => {
                            return Err(SyntaxError::new("unterminated comment", offset(start)));
                        }
                        Some(b'*') if bytes.get(i + 1) == Some(&b'/') => {
                            i += 2;
                            break;
                        }
                        Some(b'\n' | b'\r') => {
                            newline = true;
                            line_start = true;
                        }
                        // U+2028 and U+2029 in UTF-8.
                        Some(0xE2)
                            if bytes.get(i + 1) == Some(&0x80)
                                && matches!(bytes.get(i + 2), Some(0xA8 | 0xA9)) =>
                        {
                            newline = true;
                            line_start = true;
                        }
                        Some(_) => {}
                    }
                    i += 1;
                }
                self.pos = i;
            } else if !self.module
                && ((c == '<' && self.src[self.pos..].starts_with("<!--"))
                    || (line_start
                        && (newline || at_start)
                        && c == '-'
                        && self.src[self.pos..].starts_with("-->")))
            {
                self.skip_line_comment();
            } else {
                return Ok(newline);
            }
        }
    }

    fn skip_line_comment(&mut self) {
        let bytes = self.src.as_bytes();
        let mut i = self.pos;
        while let Some(&b) = bytes.get(i) {
            if b == b'\n'
                || b == b'\r'
                || (b == 0xE2
                    && bytes.get(i + 1) == Some(&0x80)
                    && matches!(bytes.get(i + 2), Some(0xA8 | 0xA9)))
            {
                break;
            }
            i += 1;
        }
        self.pos = i;
    }

    /// Scans the next token in the `InputElementDiv` goal (a `/` is division).
    ///
    /// # Errors
    ///
    /// * The source text is not a valid token.
    pub fn next_token(&mut self) -> Result<Token<'a>, SyntaxError> {
        let newline_before = self.skip_trivia()?;
        let start = self.pos;
        let kind = self.scan()?;
        Ok(Token {
            kind,
            span: Span::new(offset(start), offset(self.pos)),
            newline_before,
        })
    }

    fn scan(&mut self) -> Result<TokenKind<'a>, SyntaxError> {
        let Some(c) = self.peek() else {
            return Ok(TokenKind::Eof);
        };
        match c {
            '0'..='9' => self.scan_number(),
            '.' if self.peek_at(1).is_some_and(|d| d.is_ascii_digit()) => self.scan_number(),
            '"' | '\'' => self.scan_string(c),
            '`' => {
                self.bump();
                self.scan_template().map(TokenKind::Template)
            }
            '#' => {
                self.bump();
                let name = self.scan_identifier_name()?;
                match name {
                    Some((name, _)) => Ok(TokenKind::PrivateName(name.0)),
                    None => self.err("invalid private name"),
                }
            }
            // ASCII that cannot start an identifier: a punctuator.
            c if c.is_ascii() && ASCII_IDENT[c as usize] & IDENT_START == 0 && c != '\\' => {
                self.scan_punct().map(TokenKind::Punct)
            }
            _ => {
                if let Some((name, escaped)) = self.scan_identifier_name()? {
                    return Ok(TokenKind::Identifier { name, escaped });
                }
                self.scan_punct().map(TokenKind::Punct)
            }
        }
    }

    fn scan_unicode_escape(&mut self) -> Result<u32, SyntaxError> {
        // After `\u`.
        if self.eat('{') {
            let mut v: u32 = 0;
            let mut any = false;
            while let Some(d) = self.peek().and_then(|c| c.to_digit(16)) {
                self.bump();
                any = true;
                v = v.saturating_mul(16).saturating_add(d);
                if v > 0x10_FFFF {
                    return self.err("code point out of range");
                }
            }
            if !any || !self.eat('}') {
                return self.err("invalid unicode escape");
            }
            Ok(v)
        } else {
            let mut v = 0;
            for _ in 0..4 {
                match self.peek().and_then(|c| c.to_digit(16)) {
                    Some(d) => {
                        self.bump();
                        v = v * 16 + d;
                    }
                    None => return self.err("invalid unicode escape"),
                }
            }
            Ok(v)
        }
    }

    /// Scans an `IdentifierName` if one starts here.
    fn scan_identifier_name(
        &mut self,
    ) -> Result<Option<(crate::ast::Name<'a>, bool)>, SyntaxError> {
        // ASCII without escapes, the common case: one slice of the source.
        let bytes = self.src.as_bytes();
        let start = self.pos;
        let mut end = start;
        if bytes
            .get(end)
            .is_some_and(|&b| ASCII_IDENT[usize::from(b)] & IDENT_START != 0)
        {
            end += 1;
            while bytes
                .get(end)
                .is_some_and(|&b| ASCII_IDENT[usize::from(b)] & IDENT_PART != 0)
            {
                end += 1;
            }
        }
        match bytes.get(end) {
            Some(&b) if b == b'\\' || b >= 0x80 => {}
            _ if end == start => return Ok(None),
            _ => {
                self.pos = end;
                return Ok(Some((crate::ast::Name(&self.src[start..end]), false)));
            }
        }
        let mut name = self.take_text();
        let mut escaped = false;
        let mut first = true;
        while let Some(c) = self.peek() {
            let cp = if c == '\\' {
                if self.peek_at(1) != Some('u') {
                    if first {
                        return self.err("unexpected backslash");
                    }
                    return self.err("invalid escape in identifier");
                }
                self.pos += 2;
                escaped = true;
                let v = self.scan_unicode_escape()?;
                let ok = if first {
                    v == u32::from('$') || v == u32::from('_') || is_id_start(v)
                } else {
                    v == u32::from('$') || v == 0x200C || v == 0x200D || is_id_continue(v)
                };
                if !ok {
                    return self.err("invalid identifier escape");
                }
                v
            } else {
                let v = u32::from(c);
                let ok = if first {
                    c == '$' || c == '_' || is_id_start(v)
                } else {
                    c == '$' || v == 0x200C || v == 0x200D || is_id_continue(v)
                };
                if !ok {
                    break;
                }
                self.bump();
                v
            };
            if let Some(ch) = char::from_u32(cp) {
                name.push(ch);
            } else {
                self.put_text(name);
                return self.err("invalid identifier");
            }
            first = false;
        }
        let result = if first {
            None
        } else if escaped {
            Some((crate::ast::Name(self.arena.alloc_str(&name)), true))
        } else {
            // Unescaped: the source spells it exactly.
            Some((crate::ast::Name(&self.src[start..self.pos]), false))
        };
        self.put_text(name);
        Ok(result)
    }

    fn scan_punct(&mut self) -> Result<Punct, SyntaxError> {
        use Punct as P;
        let bytes = &self.src.as_bytes()[self.pos..];
        let at = |i: usize| bytes.get(i).copied().unwrap_or(0);
        // Longest match first, decided byte by byte.
        let (p, len) = match at(0) {
            b'{' => (P::LBrace, 1),
            b'}' => (P::RBrace, 1),
            b'(' => (P::LParen, 1),
            b')' => (P::RParen, 1),
            b'[' => (P::LBracket, 1),
            b']' => (P::RBracket, 1),
            b';' => (P::Semicolon, 1),
            b',' => (P::Comma, 1),
            b'~' => (P::Tilde, 1),
            b':' => (P::Colon, 1),
            b'.' if at(1) == b'.' && at(2) == b'.' => (P::Ellipsis, 3),
            b'.' => (P::Dot, 1),
            b'?' => match at(1) {
                b'?' if at(2) == b'=' => (P::QuestionQuestionEq, 3),
                b'?' => (P::QuestionQuestion, 2),
                // `?.` but not `?.5` (a conditional with a number).
                b'.' if !at(2).is_ascii_digit() => (P::QuestionDot, 2),
                _ => (P::Question, 1),
            },
            b'=' => match at(1) {
                b'=' if at(2) == b'=' => (P::EqEqEq, 3),
                b'=' => (P::EqEq, 2),
                b'>' => (P::Arrow, 2),
                _ => (P::Eq, 1),
            },
            b'!' => match at(1) {
                b'=' if at(2) == b'=' => (P::NotEqEq, 3),
                b'=' => (P::NotEq, 2),
                _ => (P::Bang, 1),
            },
            b'<' => match at(1) {
                b'<' if at(2) == b'=' => (P::ShlEq, 3),
                b'<' => (P::Shl, 2),
                b'=' => (P::LtEq, 2),
                _ => (P::Lt, 1),
            },
            b'>' => match (at(1), at(2), at(3)) {
                (b'>', b'>', b'=') => (P::UShrEq, 4),
                (b'>', b'>', _) => (P::UShr, 3),
                (b'>', b'=', _) => (P::ShrEq, 3),
                (b'>', _, _) => (P::Shr, 2),
                (b'=', _, _) => (P::GtEq, 2),
                _ => (P::Gt, 1),
            },
            b'*' => match at(1) {
                b'*' if at(2) == b'=' => (P::StarStarEq, 3),
                b'*' => (P::StarStar, 2),
                b'=' => (P::StarEq, 2),
                _ => (P::Star, 1),
            },
            b'&' => match at(1) {
                b'&' if at(2) == b'=' => (P::AmpAmpEq, 3),
                b'&' => (P::AmpAmp, 2),
                b'=' => (P::AmpEq, 2),
                _ => (P::Amp, 1),
            },
            b'|' => match at(1) {
                b'|' if at(2) == b'=' => (P::PipePipeEq, 3),
                b'|' => (P::PipePipe, 2),
                b'=' => (P::PipeEq, 2),
                _ => (P::Pipe, 1),
            },
            b'+' => match at(1) {
                b'+' => (P::PlusPlus, 2),
                b'=' => (P::PlusEq, 2),
                _ => (P::Plus, 1),
            },
            b'-' => match at(1) {
                b'-' => (P::MinusMinus, 2),
                b'=' => (P::MinusEq, 2),
                _ => (P::Minus, 1),
            },
            b'/' if at(1) == b'=' => (P::SlashEq, 2),
            b'/' => (P::Slash, 1),
            b'%' if at(1) == b'=' => (P::PercentEq, 2),
            b'%' => (P::Percent, 1),
            b'^' if at(1) == b'=' => (P::CaretEq, 2),
            b'^' => (P::Caret, 1),
            _ => {
                let c = self.peek().unwrap_or('\0');
                return self.err(format!("unexpected character {c:?}"));
            }
        };
        self.pos += len;
        Ok(p)
    }

    fn scan_digits(
        &mut self,
        radix: u32,
        out: &mut String,
        allow_sep: bool,
    ) -> Result<bool, SyntaxError> {
        let mut any = false;
        let mut last_sep = false;
        loop {
            match self.peek() {
                Some('_') if allow_sep => {
                    if !any || last_sep {
                        return self.err("invalid numeric separator");
                    }
                    self.bump();
                    last_sep = true;
                }
                Some(c) if c.is_digit(radix) => {
                    self.bump();
                    out.push(c);
                    any = true;
                    last_sep = false;
                }
                _ => break,
            }
        }
        if last_sep {
            return self.err("trailing numeric separator");
        }
        Ok(any)
    }

    fn check_after_number(&self) -> Result<(), SyntaxError> {
        if let Some(c) = self.peek() {
            let cu = u32::from(c);
            if c.is_ascii_digit() || c == '$' || c == '_' || c == '\\' || is_id_start(cu) {
                return self.err("identifier starts immediately after numeric literal");
            }
        }
        Ok(())
    }

    /// A plain decimal integer of up to fifteen digits (exact in a double) that nothing
    /// (fraction, exponent, separator, `n`, identifier) continues, scanned without building
    /// text; `None` leaves the position for the general scanner.
    fn scan_plain_integer(&mut self) -> Option<TokenKind<'a>> {
        let bytes = self.src.as_bytes();
        let mut end = self.pos;
        let mut value: u64 = 0;
        while let Some(&b) = bytes.get(end).filter(|b| b.is_ascii_digit()) {
            value = value * 10 + u64::from(b - b'0');
            end += 1;
            if end - self.pos > 15 {
                break;
            }
        }
        let digits = end - self.pos;
        let leading_zero = bytes.get(self.pos) == Some(&b'0') && digits > 1;
        let continues = bytes.get(end).is_some_and(|&b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'$' | b'\\') || b >= 0x80
        });
        if (1..=15).contains(&digits) && !leading_zero && !continues {
            self.pos = end;
            #[allow(clippy::cast_precision_loss)] // At most fifteen digits: exact.
            return Some(TokenKind::Number {
                value: value as f64,
                legacy_octal: false,
            });
        }
        None
    }

    fn scan_number(&mut self) -> Result<TokenKind<'a>, SyntaxError> {
        if let Some(token) = self.scan_plain_integer() {
            return Ok(token);
        }
        let mut buf = self.take_text();
        let r = self.scan_number_with(&mut buf);
        self.put_text(buf);
        r
    }

    /// Scans a number using `buf` for its digits.
    fn scan_number_with(&mut self, buf: &mut String) -> Result<TokenKind<'a>, SyntaxError> {
        let start = self.pos;
        if self.peek() == Some('0') {
            let radix = match self.peek_at(1) {
                Some('x' | 'X') => 16,
                Some('o' | 'O') => 8,
                Some('b' | 'B') => 2,
                _ => 0,
            };
            if radix != 0 {
                self.pos += 2;
                buf.clear();
                let digits = &mut *buf;
                if !self.scan_digits(radix, digits, true)? {
                    return self.err("missing digits");
                }
                if self.eat('n') {
                    self.check_after_number()?;
                    return Ok(TokenKind::BigInt {
                        radix,
                        digits: self.arena.alloc_str(digits),
                    });
                }
                self.check_after_number()?;
                return Ok(TokenKind::Number {
                    value: radix_to_f64(digits, radix),
                    legacy_octal: false,
                });
            }
            // Legacy octal / non-octal decimal integer.
            if self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
                self.bump();
                buf.clear();
                let digits = &mut *buf;
                while let Some(c) = self.peek().filter(char::is_ascii_digit) {
                    self.bump();
                    digits.push(c);
                }
                if self.peek() == Some('_') {
                    return self.err("separator in legacy literal");
                }
                if digits.bytes().all(|b| b < b'8') {
                    self.check_after_number()?;
                    return Ok(TokenKind::Number {
                        value: radix_to_f64(digits, 8),
                        legacy_octal: true,
                    });
                }
                // NonOctalDecimalIntegerLiteral may continue as a decimal with fraction/exponent.
                let text = digits;
                if self.peek() == Some('.') {
                    self.bump();
                    text.push('.');
                    while let Some(c) = self.peek().filter(char::is_ascii_digit) {
                        self.bump();
                        text.push(c);
                    }
                }
                self.scan_exponent(text)?;
                self.check_after_number()?;
                return Ok(TokenKind::Number {
                    value: crate::number::parse_decimal(text),
                    legacy_octal: true,
                });
            }
        }
        buf.clear();
        let text = &mut *buf;
        if self.peek() == Some('0') && self.peek_at(1) == Some('_') {
            return self.err("numeric separator after leading zero");
        }
        let int_any = self.scan_digits(10, text, true)?;
        let mut is_int = true;
        if int_any && self.peek() == Some('n') {
            if text.len() > 1 && text.starts_with('0') {
                return self.err("invalid BigInt literal");
            }
            self.bump();
            self.check_after_number()?;
            return Ok(TokenKind::BigInt {
                radix: 10,
                digits: self.arena.alloc_str(text),
            });
        }
        if self.peek() == Some('.') {
            self.bump();
            is_int = false;
            text.push('.');
            if self.peek() == Some('_') {
                return self.err("invalid numeric separator");
            }
            self.scan_digits(10, text, true)?;
        }
        let _ = is_int;
        self.scan_exponent(text)?;
        if self.pos == start {
            return self.err("invalid number");
        }
        self.check_after_number()?;
        Ok(TokenKind::Number {
            value: crate::number::parse_decimal(text),
            legacy_octal: false,
        })
    }

    fn scan_exponent(&mut self, text: &mut String) -> Result<(), SyntaxError> {
        if matches!(self.peek(), Some('e' | 'E')) {
            self.bump();
            text.push('e');
            if let Some(s @ ('+' | '-')) = self.peek() {
                self.bump();
                text.push(s);
            }
            if self.peek() == Some('_') {
                return self.err("invalid numeric separator");
            }
            if !self.scan_digits(10, text, true)? {
                return self.err("missing exponent");
            }
        }
        Ok(())
    }

    fn scan_string(&mut self, quote: char) -> Result<TokenKind<'a>, SyntaxError> {
        let scratch = std::rc::Rc::clone(&self.scratch);
        let mut value = scratch.units.borrow_mut();
        value.clear();
        let start = self.pos;
        self.bump();
        let mut octal_escape = None;
        loop {
            // Runs of plain ASCII copy straight across.
            let bytes = self.src.as_bytes();
            let run = bytes[self.pos..]
                .iter()
                .position(|&b| {
                    b == quote as u8 || b == b'\\' || b == b'\n' || b == b'\r' || b >= 0x80
                })
                .unwrap_or(bytes.len() - self.pos);
            value.extend(
                bytes[self.pos..self.pos + run]
                    .iter()
                    .map(|&b| u16::from(b)),
            );
            self.pos += run;
            let Some(c) = self.peek() else {
                return Err(SyntaxError::new("unterminated string", offset(start)));
            };
            if c == quote {
                self.bump();
                break;
            }
            match c {
                '\\' => {
                    let esc_pos = offset(self.pos);
                    self.bump();
                    match self.scan_escape(false)? {
                        Escape::Code(cp) => push_utf16(&mut value, cp),
                        Escape::Unit(u) => value.push(u),
                        Escape::Continuation => {}
                        Escape::Octal(cp) => {
                            octal_escape.get_or_insert(esc_pos);
                            push_utf16(&mut value, cp);
                        }
                    }
                }
                '\n' | '\r' => return self.err("unterminated string"),
                _ => {
                    self.bump();
                    push_utf16(&mut value, u32::from(c));
                }
            }
        }
        Ok(TokenKind::String {
            value: self.arena.alloc_slice(&value),
            octal_escape,
        })
    }

    /// Scans an escape after `\`. In templates, octal escapes are errors.
    fn scan_escape(&mut self, template: bool) -> Result<Escape, SyntaxError> {
        let Some(c) = self.bump() else {
            return self.err("unterminated escape");
        };
        Ok(match c {
            'n' => Escape::Code(0x0A),
            't' => Escape::Code(0x09),
            'r' => Escape::Code(0x0D),
            'b' => Escape::Code(0x08),
            'f' => Escape::Code(0x0C),
            'v' => Escape::Code(0x0B),
            '\r' => {
                self.eat('\n');
                Escape::Continuation
            }
            '\n' | '\u{2028}' | '\u{2029}' => Escape::Continuation,
            'x' => {
                let mut v = 0;
                for _ in 0..2 {
                    match self.peek().and_then(|c| c.to_digit(16)) {
                        Some(d) => {
                            self.bump();
                            v = v * 16 + d;
                        }
                        None => return self.err("invalid hex escape"),
                    }
                }
                Escape::Code(v)
            }
            'u' => {
                let braced = self.peek() == Some('{');
                let v = self.scan_unicode_escape()?;
                if !braced && (0xD800..0xE000).contains(&v) {
                    Escape::Unit(u16::try_from(v).unwrap_or(0xFFFD))
                } else {
                    Escape::Code(v)
                }
            }
            '0' if !self.peek().is_some_and(|c| c.is_ascii_digit()) => Escape::Code(0),
            '0'..='7' => {
                if template {
                    return self.err("octal escape in template");
                }
                let mut v = c.to_digit(8).unwrap_or(0);
                let max_len = if c <= '3' { 3 } else { 2 };
                for _ in 1..max_len {
                    match self.peek().and_then(|c| c.to_digit(8)) {
                        Some(d) => {
                            self.bump();
                            v = v * 8 + d;
                        }
                        None => break,
                    }
                }
                Escape::Octal(v)
            }
            '8' | '9' => {
                if template {
                    return self.err("invalid escape in template");
                }
                Escape::Octal(u32::from(c))
            }
            other => Escape::Code(u32::from(other)),
        })
    }

    /// Scans template characters after `` ` `` or `}` up to `${` or `` ` ``.
    fn scan_template(&mut self) -> Result<TemplatePart<'a>, SyntaxError> {
        let scratch = std::rc::Rc::clone(&self.scratch);
        let mut cooked_buf = scratch.units.borrow_mut();
        let mut raw = scratch.raw.borrow_mut();
        cooked_buf.clear();
        raw.clear();
        let mut cooked: Option<&mut Vec<u16>> = Some(&mut cooked_buf);
        let start = self.pos;
        let mut invalid_escape = None;
        loop {
            let Some(c) = self.peek() else {
                return Err(SyntaxError::new("unterminated template", offset(start)));
            };
            match c {
                '`' => {
                    self.bump();
                    return Ok(TemplatePart {
                        cooked: cooked.map(|c| self.arena.alloc_slice(c)),
                        raw: self.arena.alloc_slice(&raw),
                        tail: true,
                        invalid_escape,
                    });
                }
                '$' if self.peek_at(1) == Some('{') => {
                    self.pos += 2;
                    return Ok(TemplatePart {
                        cooked: cooked.map(|c| self.arena.alloc_slice(c)),
                        raw: self.arena.alloc_slice(&raw),
                        tail: false,
                        invalid_escape,
                    });
                }
                '\\' => {
                    let esc_start = self.pos;
                    self.bump();
                    let saved = self.pos;
                    if let Ok(esc) = self.scan_escape(true) {
                        if let Some(cooked) = cooked.as_mut() {
                            match esc {
                                Escape::Code(cp) | Escape::Octal(cp) => push_utf16(cooked, cp),
                                Escape::Unit(u) => cooked.push(u),
                                Escape::Continuation => {}
                            }
                        }
                    } else {
                        // Invalid escapes make the cooked value undefined; skip one char.
                        invalid_escape.get_or_insert_with(|| offset(esc_start));
                        cooked = None;
                        self.pos = saved;
                        if self.peek().is_some_and(|c| c != '`') {
                            // Leave `${` and the backtick for the main loop.
                            if !(self.peek() == Some('$') && self.peek_at(1) == Some('{')) {
                                self.bump();
                            }
                        }
                    }
                    // Raw text, with CR / CRLF normalized to LF.
                    let text = &self.src[esc_start..self.pos];
                    let mut units = text.encode_utf16().peekable();
                    while let Some(u) = units.next() {
                        if u == 0x0D {
                            if units.peek() == Some(&0x0A) {
                                units.next();
                            }
                            raw.push(0x0A);
                        } else {
                            raw.push(u);
                        }
                    }
                }
                '\r' => {
                    self.bump();
                    self.eat('\n');
                    raw.push(0x0A);
                    if let Some(cooked) = cooked.as_mut() {
                        cooked.push(0x0A);
                    }
                }
                _ => {
                    self.bump();
                    let mut buf = [0u16; 2];
                    let units = c.encode_utf16(&mut buf);
                    raw.extend_from_slice(units);
                    if let Some(cooked) = cooked.as_mut() {
                        cooked.extend_from_slice(units);
                    }
                }
            }
        }
    }

    /// Rescans from `start` (the offset of a `}` token) as a template continuation.
    ///
    /// # Errors
    ///
    /// * The template is unterminated.
    pub fn rescan_template_continuation(&mut self, start: u32) -> Result<Token<'a>, SyntaxError> {
        self.pos = start as usize + 1;
        let part = self.scan_template()?;
        Ok(Token {
            kind: TokenKind::Template(part),
            span: Span::new(start, offset(self.pos)),
            newline_before: false,
        })
    }

    /// Rescans from `start` (the offset of a `/` or `/=` token) as a regular expression literal.
    ///
    /// # Errors
    ///
    /// * The literal is unterminated or its flags contain non-identifier characters.
    pub fn rescan_regexp(
        &mut self,
        start: u32,
        newline_before: bool,
    ) -> Result<Token<'a>, SyntaxError> {
        self.pos = start as usize + 1;
        let mut in_class = false;
        let body_start = self.pos;
        loop {
            let Some(c) = self.peek() else {
                return self.err("unterminated regular expression");
            };
            if is_line_terminator(u32::from(c)) {
                return self.err("unterminated regular expression");
            }
            self.bump();
            match c {
                '\\' => match self.peek() {
                    Some(n) if !is_line_terminator(u32::from(n)) => {
                        self.bump();
                    }
                    _ => return self.err("unterminated regular expression"),
                },
                '[' => in_class = true,
                ']' => in_class = false,
                '/' if !in_class => break,
                _ => {}
            }
        }
        let body = &self.src[body_start..self.pos - 1];
        let flags_start = self.pos;
        while let Some(c) = self.peek() {
            if c == '\\' {
                return self.err("escape in regular expression flags");
            }
            if !(c == '$' || c == '_' || is_id_continue(u32::from(c))) {
                break;
            }
            self.bump();
        }
        let flags = &self.src[flags_start..self.pos];
        Ok(Token {
            kind: TokenKind::RegExp { body, flags },
            span: Span::new(start, offset(self.pos)),
            newline_before,
        })
    }

    /// Resets the position (for parser backtracking to a token boundary).
    pub const fn reset_to(&mut self, pos: usize) {
        self.pos = pos;
    }
}

enum Escape {
    Code(u32),
    Unit(u16),
    Continuation,
    Octal(u32),
}

/// Converts digits in a power-of-two or octal/decimal radix to the nearest `f64`.
#[must_use]
pub fn radix_to_f64(digits: &str, radix: u32) -> f64 {
    if radix == 10 {
        return crate::number::parse_decimal(digits);
    }
    // Exact accumulation into a big integer of 32-bit limbs (little endian).
    let mut limbs: Vec<u32> = vec![0];
    for c in digits.chars() {
        let d = c.to_digit(radix).unwrap_or(0);
        let mut carry = u64::from(d);
        for limb in &mut limbs {
            let v = u64::from(*limb) * u64::from(radix) + carry;
            *limb = (v & 0xFFFF_FFFF) as u32;
            carry = v >> 32;
        }
        if carry != 0 {
            limbs.push(u32::try_from(carry).unwrap_or(0));
        }
    }
    limbs_to_f64(&limbs)
}

/// Converts a little-endian magnitude to the nearest `f64` (round half to even).
#[must_use]
pub fn limbs_to_f64(limbs: &[u32]) -> f64 {
    let mut n = limbs.len();
    while n > 0 && limbs[n - 1] == 0 {
        n -= 1;
    }
    if n == 0 {
        return 0.0;
    }
    let bits = (n as u64 - 1) * 32 + u64::from(32 - limbs[n - 1].leading_zeros());
    if bits <= 64 {
        let mut v: u64 = 0;
        for i in (0..n).rev() {
            v = (v << 32) | u64::from(limbs[i]);
        }
        return u64_to_f64_exact_round(v);
    }
    // Take the top 64 bits and a sticky bit for everything below.
    let shift = bits - 64;
    let get_bit = |i: u64| -> u64 {
        let limb = (i / 32) as usize;
        u64::from((limbs[limb] >> (i % 32)) & 1)
    };
    let mut top: u64 = 0;
    for i in (shift..bits).rev() {
        top = (top << 1) | get_bit(i);
    }
    let sticky = (0..shift).any(|i| get_bit(i) == 1);
    // Round 64 bits to 53 bits.
    let mant = top >> 11;
    let rem = top & 0x7FF;
    let half = 0x400;
    let round_up = rem > half || (rem == half && (sticky || mant & 1 == 1));
    let mant = if round_up { mant + 1 } else { mant };
    let exp = i32::try_from(shift + 11).unwrap_or(i32::MAX);
    #[allow(clippy::cast_precision_loss)]
    let m = mant as f64;
    if exp > 1100 {
        return f64::INFINITY;
    }
    m * 2f64.powi(exp)
}

const fn u64_to_f64_exact_round(v: u64) -> f64 {
    // `as` rounds to nearest, ties to even.
    #[allow(clippy::cast_precision_loss)]
    let f = v as f64;
    f
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    fn arena() -> &'static crate::arena::Arena {
        Box::leak(Box::new(crate::arena::Arena::new()))
    }

    /// The tokens of `src` (the arena is leaked: tests only).
    fn kinds(src: &str) -> Vec<TokenKind<'static>> {
        let src: &'static str = Box::leak(src.to_string().into_boxed_str());
        let mut lx = Lexer::new(src, arena(), false);
        let mut out = Vec::new();
        loop {
            let t = lx.next_token().unwrap();
            if t.kind == TokenKind::Eof {
                break;
            }
            out.push(t.kind);
        }
        out
    }

    fn num(src: &str) -> f64 {
        match &kinds(src)[0] {
            TokenKind::Number { value, .. } => *value,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn numbers() {
        assert!((num("1_000") - 1000.0).abs() < f64::EPSILON);
        assert!((num("0x1F") - 31.0).abs() < f64::EPSILON);
        assert!((num("0b101") - 5.0).abs() < f64::EPSILON);
        assert!((num("0o17") - 15.0).abs() < f64::EPSILON);
        assert!((num("017") - 15.0).abs() < f64::EPSILON);
        assert!((num("019") - 19.0).abs() < f64::EPSILON);
        assert!((num(".5e1") - 5.0).abs() < f64::EPSILON);
        assert!((num("5.") - 5.0).abs() < f64::EPSILON);
        assert_eq!(num("0x20000000000001"), 9_007_199_254_740_992.0);
        assert_eq!(num("0x20000000000003"), 9_007_199_254_740_996.0);
        assert_eq!(
            kinds("10n")[0],
            TokenKind::BigInt {
                radix: 10,
                digits: "10"
            }
        );
        assert!(Lexer::new("1__0", arena(), false).next_token().is_err());
        assert!(Lexer::new("1_", arena(), false).next_token().is_err());
        assert!(Lexer::new("3in", arena(), false).next_token().is_err());
        assert!(Lexer::new("01n", arena(), false).next_token().is_err());
    }

    #[test]
    fn strings_and_escapes() {
        let k = kinds(
            r"'a\x41B\u{1F600}\
b'",
        );
        let TokenKind::String { value, .. } = &k[0] else {
            panic!()
        };
        assert_eq!(String::from_utf16(value).unwrap(), "aAB\u{1F600}b");
        let k = kinds(r"'\101'");
        let TokenKind::String {
            value,
            octal_escape,
        } = &k[0]
        else {
            panic!()
        };
        assert_eq!(value, &[0x41]);
        assert!(octal_escape.is_some());
        let k = kinds(r"'\uD800'");
        assert_eq!(
            k[0],
            TokenKind::String {
                value: &[0xD800],
                octal_escape: None
            }
        );
    }

    #[test]
    fn identifiers_and_punct() {
        let k = kinds("a\\u0062 >>>= ?. ?.5 #x");
        assert_eq!(
            k[0],
            TokenKind::Identifier {
                name: crate::ast::Name("ab"),
                escaped: true
            }
        );
        assert_eq!(k[1], TokenKind::Punct(Punct::UShrEq));
        assert_eq!(k[2], TokenKind::Punct(Punct::QuestionDot));
        assert_eq!(k[3], TokenKind::Punct(Punct::Question));
        assert_eq!(k[5], TokenKind::PrivateName("x"));
    }

    #[test]
    fn templates() {
        let mut lx = Lexer::new("`a${b}c\\u{`", arena(), false);
        let t = lx.next_token().unwrap();
        let TokenKind::Template(p) = t.kind else {
            panic!()
        };
        assert!(!p.tail);
        assert_eq!(p.cooked.unwrap(), "a".encode_utf16().collect::<Vec<_>>());
        lx.next_token().unwrap();
        let close = lx.next_token().unwrap();
        assert!(close.is(Punct::RBrace));
        let t = lx.rescan_template_continuation(close.span.start).unwrap();
        let TokenKind::Template(p) = t.kind else {
            panic!()
        };
        assert!(p.tail);
        assert!(p.cooked.is_none());
        assert_eq!(String::from_utf16(p.raw).unwrap(), "c\\u{");
    }

    #[test]
    fn regexp_rescan() {
        let mut lx = Lexer::new("/[/]a\\//gi x", arena(), false);
        let t = lx.next_token().unwrap();
        assert!(t.is(Punct::Slash));
        let t = lx.rescan_regexp(t.span.start, false).unwrap();
        assert_eq!(
            t.kind,
            TokenKind::RegExp {
                body: "[/]a\\/",
                flags: "gi"
            }
        );
    }

    #[test]
    fn comments_and_newlines() {
        let mut lx = Lexer::new("#!shebang\na /* \n */ b <!-- c\n--> d\ne", arena(), false);
        lx.skip_hashbang();
        let a = lx.next_token().unwrap();
        assert!(a.newline_before);
        let b = lx.next_token().unwrap();
        assert!(b.newline_before);
        let e = lx.next_token().unwrap();
        assert!(e.is_keyword("e"));
        assert!(Lexer::new("/* x", arena(), false).next_token().is_err());
    }
}
