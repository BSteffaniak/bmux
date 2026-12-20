//! A cursor over component values for writing grammars (selectors, values, media queries).

use super::parser::{BlockKind, ComponentValue, Function, SimpleBlock};
use super::token::{Number, Span, Token};

/// Why a grammar rejected its input.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParseError {
    /// Where.
    pub span: Span,
    /// What was expected, for diagnostics.
    pub message: &'static str,
}

impl ParseError {
    /// An error at `span`.
    #[must_use]
    pub const fn new(span: Span, message: &'static str) -> Self {
        Self { span, message }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} at {}..{}",
            self.message, self.span.start, self.span.end
        )
    }
}

impl std::error::Error for ParseError {}

/// The result type of grammar functions.
pub type ParseResult<T> = Result<T, ParseError>;

/// A saved cursor position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorState(usize);

/// A cursor over a slice of component values.
#[derive(Debug, Clone)]
pub struct Cursor<'i> {
    items: &'i [ComponentValue],
    pos: usize,
    /// Span used for errors at the end of input.
    end_span: Span,
}

impl<'i> Cursor<'i> {
    /// A cursor over `items`.
    #[must_use]
    pub fn new(items: &'i [ComponentValue]) -> Self {
        let end = items.last().map_or(0, |v| v.span().end);
        Self {
            items,
            pos: 0,
            end_span: Span::new(end, end),
        }
    }

    /// A cursor over a function's arguments.
    #[must_use]
    pub fn of_function(function: &'i Function) -> Self {
        let mut cursor = Self::new(&function.arguments);
        cursor.end_span = Span::new(function.span.end, function.span.end);
        cursor
    }

    /// A cursor over a block's contents.
    #[must_use]
    pub fn of_block(block: &'i SimpleBlock) -> Self {
        let mut cursor = Self::new(&block.contents);
        cursor.end_span = Span::new(block.span.end, block.span.end);
        cursor
    }

    /// The remaining items, including whitespace.
    #[must_use]
    pub fn remaining(&self) -> &'i [ComponentValue] {
        &self.items[self.pos.min(self.items.len())..]
    }

    /// The whole slice.
    #[must_use]
    pub const fn items(&self) -> &'i [ComponentValue] {
        self.items
    }

    /// The current state, for backtracking.
    #[must_use]
    pub const fn state(&self) -> CursorState {
        CursorState(self.pos)
    }

    /// Restores a saved state.
    pub const fn reset(&mut self, state: CursorState) {
        self.pos = state.0;
    }

    /// Runs `f`, restoring the position when it fails.
    ///
    /// # Errors
    ///
    /// Returns `f`'s error.
    pub fn try_parse<T, E>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, E>) -> Result<T, E> {
        let state = self.state();
        let result = f(self);
        if result.is_err() {
            self.reset(state);
        }
        result
    }

    /// Moves to the end of the input.
    pub const fn skip_to_end(&mut self) {
        self.pos = self.items.len();
    }

    /// Skips whitespace.
    pub fn skip_whitespace(&mut self) {
        while self
            .items
            .get(self.pos)
            .is_some_and(ComponentValue::is_whitespace)
        {
            self.pos += 1;
        }
    }

    /// The next non-whitespace item without consuming it.
    #[must_use]
    pub fn peek(&self) -> Option<&'i ComponentValue> {
        self.items[self.pos.min(self.items.len())..]
            .iter()
            .find(|v| !v.is_whitespace())
    }

    /// The next item, including whitespace, without consuming it.
    #[must_use]
    pub fn peek_including_whitespace(&self) -> Option<&'i ComponentValue> {
        self.items.get(self.pos)
    }

    /// Consumes the next non-whitespace item.
    #[allow(clippy::should_implement_trait)]
    // Not an iterator: it skips whitespace and is used alongside backtracking.
    pub fn next(&mut self) -> Option<&'i ComponentValue> {
        self.skip_whitespace();
        self.next_including_whitespace()
    }

    /// Consumes the next item, including whitespace.
    pub fn next_including_whitespace(&mut self) -> Option<&'i ComponentValue> {
        let item = self.items.get(self.pos)?;
        self.pos += 1;
        Some(item)
    }

    /// Whether only whitespace remains.
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.peek().is_none()
    }

    /// The span of the next item, or the end.
    #[must_use]
    pub fn current_span(&self) -> Span {
        self.peek().map_or(self.end_span, ComponentValue::span)
    }

    /// An error at the current position.
    #[must_use]
    pub fn error(&self, message: &'static str) -> ParseError {
        ParseError::new(self.current_span(), message)
    }

    /// Requires that only whitespace remains.
    ///
    /// # Errors
    ///
    /// Fails when anything else remains.
    pub fn expect_exhausted(&self) -> ParseResult<()> {
        if self.is_exhausted() {
            Ok(())
        } else {
            Err(self.error("unexpected input"))
        }
    }

    /// Consumes the next token, failing on functions and blocks.
    ///
    /// # Errors
    ///
    /// Fails at the end or on a non-token.
    pub fn next_token(&mut self) -> ParseResult<&'i Token> {
        let span = self.current_span();
        match self.next() {
            Some(ComponentValue::Token(token, _)) => Ok(token),
            _ => Err(ParseError::new(span, "expected a token")),
        }
    }

    /// Consumes an identifier.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not an identifier.
    pub fn expect_ident(&mut self) -> ParseResult<&'i str> {
        self.try_parse(|cursor| match cursor.next_token()? {
            Token::Ident(value) => Ok(value.as_str()),
            _ => Err(cursor.error("expected an identifier")),
        })
    }

    /// Consumes the identifier `name` (ASCII case-insensitive).
    ///
    /// # Errors
    ///
    /// Fails when the next item is not that identifier.
    pub fn expect_ident_matching(&mut self, name: &str) -> ParseResult<()> {
        self.try_parse(|cursor| {
            let ident = cursor.expect_ident()?;
            if ident.eq_ignore_ascii_case(name) {
                Ok(())
            } else {
                Err(cursor.error("unexpected identifier"))
            }
        })
    }

    /// Consumes a string token.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not a string.
    pub fn expect_string(&mut self) -> ParseResult<&'i str> {
        self.try_parse(|cursor| match cursor.next_token()? {
            Token::QuotedString(value) => Ok(value.as_str()),
            _ => Err(cursor.error("expected a string")),
        })
    }

    /// Consumes a URL: a url token or `url("...")` / `src("...")`.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not a URL.
    pub fn expect_url(&mut self) -> ParseResult<String> {
        self.try_parse(|cursor| {
            let span = cursor.current_span();
            match cursor.next() {
                Some(ComponentValue::Token(Token::Url(url), _)) => Ok(url.clone()),
                Some(ComponentValue::Function(function))
                    if function.name.eq_ignore_ascii_case("url")
                        || function.name.eq_ignore_ascii_case("src") =>
                {
                    let mut inner = Cursor::of_function(function);
                    let url = inner.expect_string()?.to_string();
                    Ok(url)
                }
                _ => Err(ParseError::new(span, "expected a URL")),
            }
        })
    }

    /// Consumes a URL or a string.
    ///
    /// # Errors
    ///
    /// Fails when the next item is neither.
    pub fn expect_url_or_string(&mut self) -> ParseResult<String> {
        if let Ok(value) = self.expect_string() {
            return Ok(value.to_string());
        }
        self.expect_url()
    }

    /// Consumes a number token.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not a number.
    pub fn expect_number(&mut self) -> ParseResult<Number> {
        self.try_parse(|cursor| match cursor.next_token()? {
            Token::Number(number) => Ok(*number),
            _ => Err(cursor.error("expected a number")),
        })
    }

    /// Consumes an integer number token.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not an integer.
    pub fn expect_integer(&mut self) -> ParseResult<i32> {
        self.try_parse(|cursor| match cursor.next_token()? {
            Token::Number(number) if number.is_integer => number
                .int_value()
                .ok_or_else(|| cursor.error("expected an integer")),
            _ => Err(cursor.error("expected an integer")),
        })
    }

    /// Consumes a token equal to `token`.
    ///
    /// # Errors
    ///
    /// Fails when the next item differs.
    pub fn expect_token(&mut self, token: &Token) -> ParseResult<()> {
        self.try_parse(|cursor| {
            if cursor.next_token()? == token {
                Ok(())
            } else {
                Err(cursor.error("unexpected token"))
            }
        })
    }

    /// Consumes a comma.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not a comma.
    pub fn expect_comma(&mut self) -> ParseResult<()> {
        self.expect_token(&Token::Comma)
    }

    /// Consumes the delim `c`.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not that delim.
    pub fn expect_delim(&mut self, c: char) -> ParseResult<()> {
        self.expect_token(&Token::Delim(c))
    }

    /// Consumes a comma if one is next.
    pub fn try_comma(&mut self) -> bool {
        self.expect_comma().is_ok()
    }

    /// Consumes a function, returning its lowercase-insensitive name and itself.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not a function.
    pub fn expect_function(&mut self) -> ParseResult<&'i Function> {
        let span = self.current_span();
        self.try_parse(|cursor| match cursor.next() {
            Some(ComponentValue::Function(function)) => Ok(function),
            _ => Err(ParseError::new(span, "expected a function")),
        })
    }

    /// Consumes the function `name` and parses its arguments with `f`, which must consume them
    /// all.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not that function or `f` fails.
    pub fn parse_function<T>(
        &mut self,
        name: &str,
        f: impl FnOnce(&mut Self) -> ParseResult<T>,
    ) -> ParseResult<T> {
        self.try_parse(|cursor| {
            let function = cursor.expect_function()?;
            if !function.name.eq_ignore_ascii_case(name) {
                return Err(ParseError::new(function.span, "unexpected function"));
            }
            let mut inner = Cursor::of_function(function);
            let value = f(&mut inner)?;
            inner.expect_exhausted()?;
            Ok(value)
        })
    }

    /// Consumes a simple block of `kind`.
    ///
    /// # Errors
    ///
    /// Fails when the next item is not such a block.
    pub fn expect_block(&mut self, kind: BlockKind) -> ParseResult<&'i SimpleBlock> {
        let span = self.current_span();
        self.try_parse(|cursor| match cursor.next() {
            Some(ComponentValue::Block(block)) if block.kind == kind => Ok(block),
            _ => Err(ParseError::new(span, "expected a block")),
        })
    }

    /// Parses `item (, item)*`, each item within its own comma-delimited range.
    ///
    /// # Errors
    ///
    /// Fails when any item fails or does not consume its range.
    pub fn parse_comma_separated<T>(
        &mut self,
        mut f: impl FnMut(&mut Self) -> ParseResult<T>,
    ) -> ParseResult<Vec<T>> {
        let mut out = Vec::new();
        loop {
            let start = self.pos;
            while self
                .items
                .get(self.pos)
                .is_some_and(|v| !v.is_token(&Token::Comma))
            {
                self.pos += 1;
            }
            let mut inner = Cursor::new(&self.items[start..self.pos]);
            inner.end_span = self
                .items
                .get(self.pos)
                .map_or(self.end_span, ComponentValue::span);
            out.push(f(&mut inner)?);
            inner.expect_exhausted()?;
            if self.pos < self.items.len() {
                // The comma.
                self.pos += 1;
            } else {
                return Ok(out);
            }
        }
    }

    /// Splits the remaining items at top-level commas without parsing them.
    #[must_use]
    pub fn split_commas(&self) -> Vec<&'i [ComponentValue]> {
        self.remaining()
            .split(|v| v.is_token(&Token::Comma))
            .collect()
    }
}
