//! Errors for invalid TOML text and for values that do not fit the requested type.

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::ops::Range;
use std::sync::Arc;

use crate::span::Span;

/// What a diagnostic says was expected instead.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum Expected {
    /// Exact text, rendered in backticks.
    Literal(&'static str),
    /// A description, rendered as is.
    Description(&'static str),
}

/// One problem found while reading TOML text.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Diagnostic {
    description: Cow<'static, str>,
    expected: Option<&'static [Expected]>,
    unexpected: Option<Span>,
}

impl Diagnostic {
    pub(crate) fn new(description: impl Into<Cow<'static, str>>) -> Self {
        Self {
            description: description.into(),
            expected: None,
            unexpected: None,
        }
    }

    pub(crate) const fn expected(mut self, expected: &'static [Expected]) -> Self {
        self.expected = Some(expected);
        self
    }

    pub(crate) const fn at(mut self, unexpected: Span) -> Self {
        self.unexpected = Some(unexpected);
        self
    }

    fn message(&self) -> String {
        let mut message = self.description.to_string();
        if let Some(expected) = self.expected {
            message.push_str(", expected ");
            if expected.is_empty() {
                message.push_str("nothing");
            }
            for (index, expected) in expected.iter().enumerate() {
                if index != 0 {
                    message.push_str(", ");
                }
                match expected {
                    Expected::Literal(literal) => push_literal(&mut message, literal),
                    Expected::Description(description) => message.push_str(description),
                }
            }
        }
        message
    }
}

fn push_literal(message: &mut String, literal: &str) {
    match literal {
        "\n" => message.push_str("newline"),
        "`" => message.push_str("'`'"),
        _ if literal.chars().all(|c| c.is_ascii_control()) => {
            let _ = write!(message, "`{}`", literal.escape_debug());
        }
        _ => {
            let _ = write!(message, "`{literal}`");
        }
    }
}

/// Keeps the first diagnostic reported. Readers report every problem in input order, so the
/// first one is the earliest the reader could tell apart.
#[derive(Default)]
pub(crate) struct Diagnostics {
    first: Option<Diagnostic>,
}

impl Diagnostics {
    pub(crate) fn report(&mut self, diagnostic: Diagnostic) {
        self.first.get_or_insert(diagnostic);
    }

    /// Reports a diagnostic whose span is relative to the token starting at `offset`.
    pub(crate) fn report_in(&mut self, offset: usize, diagnostic: Diagnostic) {
        if self.first.is_none() {
            let unexpected = diagnostic.unexpected.map(|span| span.offset(offset));
            self.first = Some(Diagnostic {
                unexpected,
                ..diagnostic
            });
        }
    }

    /// The first diagnostic as an [`Error`] that renders its place in `input`.
    pub(crate) fn into_error(self, input: &str) -> Option<Error> {
        self.first.map(|diagnostic| Error {
            message: diagnostic.message(),
            input: Some(Arc::from(input)),
            keys: Vec::new(),
            span: diagnostic.unexpected.map(Span::range),
        })
    }
}

/// TOML text that could not be read, or a value that does not fit the requested type.
///
/// Display shows the line and column with the offending text underlined when the error
/// came from text, otherwise the message and the path of keys to the value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Error {
    message: String,
    input: Option<Arc<str>>,
    keys: Vec<String>,
    span: Option<Range<usize>>,
}

impl Error {
    pub(crate) fn custom(message: impl fmt::Display, span: Option<Range<usize>>) -> Self {
        Self {
            message: message.to_string(),
            input: None,
            keys: Vec::new(),
            span,
        }
    }

    /// The message without position or snippet.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The byte range of the offending text, when known.
    #[must_use]
    pub fn span(&self) -> Option<Range<usize>> {
        self.span.clone()
    }

    /// The one-based line of the offending text, when known.
    #[must_use]
    pub fn line(&self) -> Option<usize> {
        let (input, span) = (self.input.as_ref()?, self.span.as_ref()?);
        Some(line_and_column(input.as_bytes(), span.start).0 + 1)
    }

    pub(crate) fn add_key(&mut self, key: String) {
        self.keys.insert(0, key);
    }

    pub(crate) fn set_span_if_missing(&mut self, span: &Range<usize>) {
        if self.span.is_none() {
            self.span = Some(span.clone());
        }
    }

    pub(crate) fn set_input(&mut self, input: &str) {
        self.input = Some(Arc::from(input));
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut located = false;
        if let (Some(input), Some(span)) = (&self.input, &self.span) {
            located = true;
            let (line, column) = line_and_column(input.as_bytes(), span.start);
            let line_number = line + 1;
            let gutter = " ".repeat(line_number.to_string().len() + 1);
            let content = input.split('\n').nth(line).unwrap_or_default();
            // The underline may run one past the end of the line but no further.
            let underline = (span.end - span.start).min(content.len().saturating_sub(column));
            writeln!(
                f,
                "TOML parse error at line {line_number}, column {}",
                column + 1
            )?;
            writeln!(f, "{gutter}|")?;
            writeln!(f, "{line_number} | {content}")?;
            // An empty span (at the end of input) still gets one marker.
            let markers = "^".repeat(underline.max(1));
            writeln!(f, "{gutter}|{}{markers}", " ".repeat(column + 1))?;
        }
        writeln!(f, "{}", self.message)?;
        if !located && !self.keys.is_empty() {
            writeln!(f, "in `{}`", self.keys.join("."))?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

/// Zero-based line and column (in characters) of byte `index`; an index past the end
/// continues counting columns on the last line.
pub(crate) fn line_and_column(input: &[u8], index: usize) -> (usize, usize) {
    if input.is_empty() {
        return (0, index);
    }
    let safe_index = index.min(input.len() - 1);
    let past_end = index - safe_index;
    let line_start = input[..safe_index]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |newline| newline + 1);
    let line = input[..line_start].iter().filter(|&&b| b == b'\n').count();
    let column = std::str::from_utf8(&input[line_start..=safe_index])
        .map_or(safe_index - line_start, |text| text.chars().count() - 1);
    (line, column + past_end)
}

#[cfg(test)]
mod tests {
    use super::line_and_column;

    #[test]
    fn positions_count_characters_and_lines() {
        assert_eq!(line_and_column(b"", 0), (0, 0));
        assert_eq!(line_and_column(b"Hello", 0), (0, 0));
        assert_eq!(line_and_column(b"Hello", 4), (0, 4));
        assert_eq!(line_and_column(b"Hello", 5), (0, 5));
        assert_eq!(line_and_column(b"Hello\nWorld\n", 2), (0, 2));
        assert_eq!(line_and_column(b"Hello\nWorld\n", 5), (0, 5));
        assert_eq!(line_and_column(b"Hello\nWorld\n", 6), (1, 0));
        assert_eq!(line_and_column(b"Hello\nWorld\n", 8), (1, 2));
        assert_eq!(line_and_column("é\nab".as_bytes(), 4), (1, 1));
    }
}
