//! Source spans and parse errors with line / column information and caret snippets.

use std::fmt;

/// A byte range into the original diagram source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Span {
    /// First byte (inclusive).
    pub start: usize,
    /// Last byte (exclusive).
    pub end: usize,
}

impl Span {
    /// Create a span.
    #[must_use]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// The smallest span covering both spans.
    #[must_use]
    pub fn join(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    /// Return the text this span covers in `source`, or `""` if it is out of range.
    #[must_use]
    pub fn text(self, source: &str) -> &str {
        source.get(self.start..self.end).unwrap_or("")
    }
}

/// A diagram that could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// What went wrong.
    pub message: String,
    /// Where it went wrong.
    pub span: Span,
    /// One-based line of `span.start`.
    pub line: usize,
    /// One-based column (in characters) of `span.start`.
    pub column: usize,
    /// An optional hint for fixing the input.
    pub help: Option<String>,
    /// The source line containing the error, for display.
    pub snippet: String,
}

impl ParseError {
    /// Create an error at `span`; line, column and snippet are filled in by [`Self::locate`].
    #[must_use]
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            span,
            line: 0,
            column: 0,
            help: None,
            snippet: String::new(),
        }
    }

    /// Attach a hint.
    #[must_use]
    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Fill in line, column and snippet from the original source.
    #[must_use]
    pub fn locate(mut self, source: &str) -> Self {
        let start = floor_char_boundary(source, self.span.start.min(source.len()));
        let line_start = source[..start].rfind('\n').map_or(0, |index| index + 1);
        let line_end = source[start..]
            .find('\n')
            .map_or(source.len(), |index| start + index);
        self.line = source[..start].matches('\n').count() + 1;
        self.column = source[line_start..start].chars().count() + 1;
        self.snippet = crate::text::sanitize(&source[line_start..line_end]);
        self
    }
}

pub(crate) const fn floor_char_boundary(source: &str, mut index: usize) -> usize {
    while index > 0 && !source.is_char_boundary(index) {
        index -= 1;
    }
    index
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "line {}, column {}: {}",
            self.line, self.column, self.message
        )?;
        if !self.snippet.is_empty() {
            let caret_len = self.span.end.saturating_sub(self.span.start).clamp(1, 40);
            write!(
                formatter,
                "\n  | {}\n  | {}{}",
                self.snippet,
                " ".repeat(self.column.saturating_sub(1)),
                "^".repeat(caret_len.min(self.snippet.chars().count().max(1)))
            )?;
        }
        if let Some(help) = &self.help {
            write!(formatter, "\n  = help: {help}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ParseError {}

/// Result of parsing.
pub type ParseResult<T> = Result<T, ParseError>;
