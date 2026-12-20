//! A byte cursor shared by the hand-written parsers.

use crate::error::{ParseError, Span};

/// A cursor over diagram source.
#[derive(Debug, Clone)]
pub struct Cursor<'a> {
    /// The full (preprocessed) source.
    pub src: &'a str,
    /// Current byte offset.
    pub pos: usize,
}

impl<'a> Cursor<'a> {
    /// Start at `pos`.
    #[must_use]
    pub const fn new(src: &'a str, pos: usize) -> Self {
        Self { src, pos }
    }

    /// Remaining text.
    #[must_use]
    pub fn rest(&self) -> &'a str {
        self.src.get(self.pos..).unwrap_or("")
    }

    /// Whether the input is exhausted.
    #[must_use]
    pub fn eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    /// Next character.
    #[must_use]
    pub fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    /// Character after the next one.
    #[must_use]
    pub fn peek2(&self) -> Option<char> {
        let mut chars = self.rest().chars();
        chars.next();
        chars.next()
    }

    /// Whether the rest starts with `text`.
    #[must_use]
    pub fn starts_with(&self, text: &str) -> bool {
        self.rest().starts_with(text)
    }

    /// Advance one character.
    pub fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    /// Consume `text` if present.
    pub fn eat(&mut self, text: &str) -> bool {
        if self.starts_with(text) {
            self.pos += text.len();
            true
        } else {
            false
        }
    }

    /// Consume a keyword (`text` followed by a non-identifier character).
    pub fn eat_keyword(&mut self, text: &str) -> bool {
        if self.starts_with(text) {
            let after = self.rest()[text.len()..].chars().next();
            if after.is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-')) {
                self.pos += text.len();
                return true;
            }
        }
        false
    }

    /// Skip spaces and tabs.
    pub fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\r')) {
            self.pos += 1;
        }
    }

    /// Skip all whitespace including newlines.
    pub fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
    }

    /// Consume characters while `predicate` holds.
    pub fn take_while(&mut self, predicate: impl Fn(char) -> bool) -> &'a str {
        let start = self.pos;
        while self.peek().is_some_and(&predicate) {
            self.bump();
        }
        &self.src[start..self.pos]
    }

    /// Consume to the end of the line (not including the newline).
    pub fn take_line(&mut self) -> &'a str {
        self.take_while(|c| c != '\n')
    }

    /// Whether only spaces remain before the end of the line.
    #[must_use]
    pub fn at_line_end(&self) -> bool {
        let rest = self.rest();
        let line = rest.split('\n').next().unwrap_or("");
        line.trim().is_empty()
    }

    /// Span from `start` to here.
    #[must_use]
    pub const fn span_from(&self, start: usize) -> Span {
        Span::new(start, self.pos)
    }

    /// An error at the current position covering the next token-ish run.
    #[must_use]
    pub fn error(&self, message: impl Into<String>) -> ParseError {
        let len = self
            .rest()
            .find(|c: char| c.is_whitespace())
            .unwrap_or(self.rest().len())
            .clamp(1, 32);
        ParseError::new(Span::new(self.pos, (self.pos + len).min(self.src.len())), message)
    }
}

/// Iterate `(span, trimmed line)` pairs of non-blank lines after `start`.
pub fn lines_from(src: &str, start: usize) -> impl Iterator<Item = (Span, &str)> {
    let mut offset = start;
    src.get(start..)
        .unwrap_or("")
        .split_inclusive('\n')
        .filter_map(move |raw| {
            let line_start = offset;
            offset += raw.len();
            let trimmed_start = raw.len() - raw.trim_start().len();
            let text = raw.trim();
            (!text.is_empty()).then(|| {
                let begin = line_start + trimmed_start;
                (Span::new(begin, begin + text.len()), text)
            })
        })
}

/// Skip the diagram keyword line (the keyword and anything after it on the same line).
#[must_use]
pub fn after_keyword_line(src: &str, keyword_end: usize) -> usize {
    src[keyword_end..]
        .find('\n')
        .map_or(src.len(), |i| keyword_end + i + 1)
}
