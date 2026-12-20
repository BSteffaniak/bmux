//! Tokens of CSS Syntax Level 3.

/// A byte range in the preprocessed source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Span {
    /// Offset of the first byte.
    pub start: u32,
    /// Offset one past the last byte.
    pub end: u32,
}

impl Span {
    /// A span from `start` to `end`.
    #[must_use]
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    /// The smallest span covering both spans.
    #[must_use]
    pub const fn join(self, other: Self) -> Self {
        Self {
            start: if self.start < other.start {
                self.start
            } else {
                other.start
            },
            end: if self.end > other.end {
                self.end
            } else {
                other.end
            },
        }
    }

    /// The covered text of `source`, or an empty string when out of range.
    #[must_use]
    pub fn slice(self, source: &str) -> &str {
        source
            .get(self.start as usize..self.end as usize)
            .unwrap_or("")
    }
}

/// A one-based line and column (in Unicode scalar values) of a source offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SourceLocation {
    /// One-based line.
    pub line: u32,
    /// One-based column, counted in code points.
    pub column: u32,
}

impl SourceLocation {
    /// The location of byte `offset` in `source`.
    #[must_use]
    pub fn of(source: &str, offset: u32) -> Self {
        let offset = (offset as usize).min(source.len());
        let before = source.get(..offset).unwrap_or(source);
        let line_start = before.rfind('\n').map_or(0, |index| index + 1);
        let line = before.bytes().filter(|&byte| byte == b'\n').count() + 1;
        let column = before[line_start..].chars().count() + 1;
        Self {
            line: u32::try_from(line).unwrap_or(u32::MAX),
            column: u32::try_from(column).unwrap_or(u32::MAX),
        }
    }
}

/// The numeric part of a number, percentage or dimension token.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Number {
    /// The numeric value.
    pub value: f64,
    /// Whether the source had the "integer" type flag.
    pub is_integer: bool,
    /// Whether the source started with `+` or `-`.
    pub has_sign: bool,
    /// Byte length of the numeric representation in the source.
    pub repr_len: u32,
}

impl Number {
    /// The value as an integer, when the token has the integer flag.
    #[must_use]
    pub const fn int_value(&self) -> Option<i32> {
        if !self.is_integer {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        // Saturating float-to-int casts clamp out-of-range values.
        Some(self.value as i32)
    }
}

/// A CSS token.
#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// `<ident-token>`.
    Ident(String),
    /// `<function-token>` (the name, without the parenthesis).
    Function(String),
    /// `<at-keyword-token>` (the name, without `@`).
    AtKeyword(String),
    /// `<hash-token>`.
    Hash {
        /// The value, without `#`.
        value: String,
        /// Whether the type flag is "id" (the value would start an identifier).
        is_id: bool,
    },
    /// `<string-token>`.
    QuotedString(String),
    /// `<bad-string-token>`.
    BadString,
    /// `<url-token>`.
    Url(String),
    /// `<bad-url-token>`.
    BadUrl,
    /// `<delim-token>`.
    Delim(char),
    /// `<number-token>`.
    Number(Number),
    /// `<percentage-token>`.
    Percentage(Number),
    /// `<dimension-token>`.
    Dimension {
        /// The numeric part.
        number: Number,
        /// The unit, unescaped.
        unit: String,
    },
    /// `<unicode-range-token>`, only produced when the tokenizer option is on.
    UnicodeRange {
        /// First code point.
        start: u32,
        /// Last code point.
        end: u32,
    },
    /// `<whitespace-token>`.
    Whitespace,
    /// `<CDO-token>` (`<!--`).
    Cdo,
    /// `<CDC-token>` (`-->`).
    Cdc,
    /// `<colon-token>`.
    Colon,
    /// `<semicolon-token>`.
    Semicolon,
    /// `<comma-token>`.
    Comma,
    /// `~=`.
    IncludeMatch,
    /// `|=`.
    DashMatch,
    /// `^=`.
    PrefixMatch,
    /// `$=`.
    SuffixMatch,
    /// `*=`.
    SubstringMatch,
    /// `||`.
    Column,
    /// `(`.
    OpenParen,
    /// `)`.
    CloseParen,
    /// `[`.
    OpenSquare,
    /// `]`.
    CloseSquare,
    /// `{`.
    OpenCurly,
    /// `}`.
    CloseCurly,
}

impl Token {
    /// Whether this is a whitespace token.
    #[must_use]
    pub const fn is_whitespace(&self) -> bool {
        matches!(self, Self::Whitespace)
    }

    /// The identifier value when this is an ident token.
    #[must_use]
    pub fn ident(&self) -> Option<&str> {
        match self {
            Self::Ident(value) => Some(value),
            _ => None,
        }
    }

    /// Whether this is the delim `c`.
    #[must_use]
    pub const fn is_delim(&self, c: char) -> bool {
        matches!(self, Self::Delim(value) if *value == c)
    }
}

/// A recoverable syntax error, recorded for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SyntaxErrorKind {
    /// End of input inside a string.
    EofInString,
    /// End of input inside a `url(` token.
    EofInUrl,
    /// End of input inside a comment.
    EofInComment,
    /// A newline inside a string.
    NewlineInString,
    /// An invalid character inside an unquoted URL.
    BadUrl,
    /// A backslash not starting a valid escape.
    InvalidEscape,
}

/// A recoverable syntax error and where it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SyntaxError {
    /// What went wrong.
    pub kind: SyntaxErrorKind,
    /// Byte offset in the preprocessed source.
    pub offset: u32,
}
