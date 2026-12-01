//! Checks the TOML grammar over tokens and turns them into a flat list of events.
//!
//! The parser recovers from every error so later stages always see balanced events; only the
//! first diagnostic is kept. Nesting deeper than [`MAX_DEPTH`] arrays and inline tables is
//! reported and skipped, which bounds recursion here and in every reader of the events.

use crate::decode::{validate_comment, validate_newline};
use crate::error::{Diagnostic, Diagnostics, Expected};
use crate::lexer::{Encoding, Token, TokenKind, lex};
use crate::span::Span;

/// Deepest nesting of arrays and inline tables, and longest dotted key path.
pub(crate) const MAX_DEPTH: usize = 80;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum EventKind {
    StdTableOpen,
    StdTableClose,
    ArrayTableOpen,
    ArrayTableClose,
    InlineTableOpen,
    InlineTableClose,
    ArrayOpen,
    ArrayClose,
    SimpleKey,
    KeySep,
    KeyValSep,
    Scalar,
    ValueSep,
    Whitespace,
    Comment,
    Newline,
    Error,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct Event {
    pub(crate) kind: EventKind,
    /// The string form of a key or scalar, `None` for unquoted text.
    pub(crate) encoding: Option<Encoding>,
    pub(crate) span: Span,
}

/// Parses a whole document into events, reporting grammar errors.
pub(crate) fn parse_document(input: &str, diagnostics: &mut Diagnostics) -> Vec<Event> {
    let tokens = lex(input);
    let mut parser = Parser {
        input,
        tokens: &tokens,
        pos: 0,
        events: Vec::with_capacity(tokens.len()),
        depth: 0,
        diagnostics,
    };
    parser.document();
    parser.eof();
    parser.events
}

const INVALID_KEY_EXPECTED: &[Expected] = &[Expected::Description("key")];

struct Parser<'a> {
    input: &'a str,
    tokens: &'a [Token],
    pos: usize,
    events: Vec<Event>,
    depth: usize,
    diagnostics: &'a mut Diagnostics,
}

/// What an inline table expects next.
#[derive(Copy, Clone, Debug)]
enum InlineState {
    Key,
    Equals,
    Value,
    Comma,
}

impl InlineState {
    const fn expected(self) -> &'static [Expected] {
        match self {
            Self::Key => &[Expected::Description("key")],
            Self::Equals => &[Expected::Literal("=")],
            Self::Value => &[Expected::Description("value")],
            Self::Comma => &[Expected::Literal(",")],
        }
    }
}

impl Parser<'_> {
    // --- token cursor -------------------------------------------------------------------

    fn next_token(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).copied()?;
        self.pos += 1;
        Some(token)
    }

    fn peek(&self, ahead: usize) -> Option<Token> {
        self.tokens.get(self.pos + ahead).copied()
    }

    fn next_token_if(&mut self, kind: TokenKind) -> Option<Token> {
        match self.peek(0) {
            Some(token) if token.kind == kind => self.next_token(),
            _ => None,
        }
    }

    fn step_back(&mut self) {
        self.pos -= 1;
    }

    /// The last token before the cursor that is not whitespace, a comment, a newline or the end.
    fn previous_content_span(&self) -> Span {
        self.tokens[..self.pos]
            .iter()
            .rev()
            .find(|token| {
                !matches!(
                    token.kind,
                    TokenKind::Whitespace
                        | TokenKind::Comment
                        | TokenKind::Newline
                        | TokenKind::Eof
                )
            })
            .map(|token| token.span)
            .unwrap_or_default()
    }

    fn report(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.report(diagnostic);
    }

    // --- events ---------------------------------------------------------------------------

    fn emit(&mut self, kind: EventKind, encoding: Option<Encoding>, span: Span) {
        self.events.push(Event {
            kind,
            encoding,
            span,
        });
    }

    fn simple_key(&mut self, span: Span, encoding: Option<Encoding>) {
        self.emit(EventKind::SimpleKey, encoding, span);
    }

    fn scalar(&mut self, span: Span, encoding: Option<Encoding>) {
        self.emit(EventKind::Scalar, encoding, span);
    }

    fn event(&mut self, kind: EventKind, span: Span) {
        self.emit(kind, None, span);
    }

    fn comment(&mut self, span: Span) {
        validate_comment(&self.input[span.range()], span.start, self.diagnostics);
        self.event(EventKind::Comment, span);
    }

    fn newline(&mut self, span: Span) {
        validate_newline(&self.input[span.range()], span.start, self.diagnostics);
        self.event(EventKind::Newline, span);
    }

    /// Opens an array or inline table, refusing once nesting passes [`MAX_DEPTH`].
    fn open_nested(&mut self, kind: EventKind, span: Span) -> bool {
        self.event(kind, span);
        self.depth += 1;
        let within = self.depth <= MAX_DEPTH;
        if !within {
            self.report(
                Diagnostic::new("cannot recurse further; max recursion depth met").at(span),
            );
        }
        within
    }

    fn close_nested(&mut self, kind: EventKind, span: Span) {
        self.depth -= 1;
        self.event(kind, span);
    }

    // --- grammar --------------------------------------------------------------------------

    fn document(&mut self) {
        while let Some(token) = self.next_token() {
            match token.kind {
                TokenKind::LeftSquareBracket => self.table_header(token),
                TokenKind::RightSquareBracket => {
                    self.report(
                        Diagnostic::new("missing table open")
                            .expected(&[Expected::Literal("[")])
                            .at(token.span.before()),
                    );
                    self.event(EventKind::Error, token.span);
                    self.ignore_to_newline();
                }
                TokenKind::LiteralString
                | TokenKind::BasicString
                | TokenKind::MlLiteralString
                | TokenKind::MlBasicString
                | TokenKind::Atom => self.expression_key(token),
                TokenKind::Equals => {
                    self.simple_key(token.span.before(), None);
                    self.key_val_sep(token);
                }
                TokenKind::Dot => self.expression_dot(token),
                TokenKind::Comma | TokenKind::RightCurlyBracket | TokenKind::LeftCurlyBracket => {
                    self.report(
                        Diagnostic::new("invalid key-value pair")
                            .expected(INVALID_KEY_EXPECTED)
                            .at(token.span.before()),
                    );
                    self.event(EventKind::Error, token.span);
                    self.ignore_to_newline();
                }
                TokenKind::Whitespace => self.event(EventKind::Whitespace, token.span),
                TokenKind::Newline => self.newline(token.span),
                TokenKind::Comment => self.after_comment(token),
                TokenKind::Eof => break,
            }
        }
    }

    fn table_header(&mut self, open: Token) {
        let is_array = if let Some(second) = self.next_token_if(TokenKind::LeftSquareBracket) {
            self.event(EventKind::ArrayTableOpen, open.span.append(second.span));
            true
        } else {
            self.event(EventKind::StdTableOpen, open.span);
            false
        };
        self.opt_whitespace();
        let valid_key = self.key("invalid table");
        self.opt_whitespace();
        let mut success = false;
        if let Some(close) = self.next_token_if(TokenKind::RightSquareBracket) {
            if !is_array {
                self.event(EventKind::StdTableClose, close.span);
                success = true;
            } else if let Some(second) = self.next_token_if(TokenKind::RightSquareBracket) {
                self.event(EventKind::ArrayTableClose, close.span.append(second.span));
                success = true;
            } else {
                self.report(
                    Diagnostic::new("unclosed array table")
                        .expected(&[Expected::Literal("]")])
                        .at(close.span.after()),
                );
            }
        } else if valid_key {
            let last_key = self.tokens[..self.pos]
                .iter()
                .rev()
                .find(|token| token.kind != TokenKind::Whitespace)
                .copied()
                .unwrap_or(open);
            let (description, expected): (&str, &'static [Expected]) = if is_array {
                ("unclosed array table", &[Expected::Literal("]]")])
            } else {
                ("unclosed table", &[Expected::Literal("]")])
            };
            self.report(
                Diagnostic::new(description)
                    .expected(expected)
                    .at(last_key.span.after()),
            );
        }
        if success {
            self.ws_comment_newline();
        } else {
            self.ignore_to_newline();
        }
    }

    /// A possibly dotted key; `false` when no key was found.
    fn key(&mut self, invalid_description: &'static str) -> bool {
        while let Some(token) = self.next_token() {
            let encoding = match token.kind {
                TokenKind::RightSquareBracket
                | TokenKind::Comment
                | TokenKind::Equals
                | TokenKind::Comma
                | TokenKind::LeftSquareBracket
                | TokenKind::LeftCurlyBracket
                | TokenKind::RightCurlyBracket
                | TokenKind::Newline
                | TokenKind::Eof => {
                    self.simple_key(token.span.before(), None);
                    self.step_back();
                    return false;
                }
                TokenKind::Whitespace => {
                    self.event(EventKind::Whitespace, token.span);
                    continue;
                }
                TokenKind::Dot => {
                    self.simple_key(token.span.before(), None);
                    self.event(EventKind::KeySep, token.span);
                    continue;
                }
                kind => kind.encoding(),
            };
            self.simple_key(token.span, encoding);
            return self.opt_dot_keys();
        }
        let previous = self.previous_content_span();
        self.report(
            Diagnostic::new(invalid_description)
                .expected(INVALID_KEY_EXPECTED)
                .at(previous.after()),
        );
        false
    }

    fn expression_key(&mut self, key: Token) {
        self.simple_key(key.span, key.kind.encoding());
        self.opt_dot_keys();
        self.opt_whitespace();
        self.expect_key_val_sep("key with no value");
    }

    fn expression_dot(&mut self, dot: Token) {
        self.simple_key(dot.span.before(), None);
        self.step_back();
        self.opt_dot_keys();
        self.opt_whitespace();
        self.expect_key_val_sep("missing value for key");
    }

    fn expect_key_val_sep(&mut self, missing_description: &'static str) {
        if let Some(equals) = self.next_token_if(TokenKind::Equals) {
            self.key_val_sep(equals);
            return;
        }
        if let Some(peek) = self.peek(0) {
            self.report(
                Diagnostic::new(missing_description)
                    .expected(&[Expected::Literal("=")])
                    .at(peek.span.before()),
            );
        }
        self.ignore_to_newline();
    }

    fn key_val_sep(&mut self, equals: Token) {
        self.event(EventKind::KeyValSep, equals.span);
        self.opt_whitespace();
        self.value();
        self.ws_comment_newline();
    }

    /// Any `.key` parts after a key; `false` when a part is missing.
    fn opt_dot_keys(&mut self) -> bool {
        self.opt_whitespace();
        let mut success = true;
        'dot: while let Some(dot) = self.next_token_if(TokenKind::Dot) {
            self.event(EventKind::KeySep, dot.span);
            while let Some(token) = self.next_token() {
                let encoding = match token.kind {
                    TokenKind::Equals
                    | TokenKind::Comma
                    | TokenKind::LeftSquareBracket
                    | TokenKind::RightSquareBracket
                    | TokenKind::LeftCurlyBracket
                    | TokenKind::RightCurlyBracket
                    | TokenKind::Comment
                    | TokenKind::Newline
                    | TokenKind::Eof => {
                        self.simple_key(token.span.before(), None);
                        self.step_back();
                        success = false;
                        break 'dot;
                    }
                    TokenKind::Whitespace => {
                        self.event(EventKind::Whitespace, token.span);
                        continue;
                    }
                    TokenKind::Dot => {
                        self.simple_key(token.span.before(), None);
                        self.event(EventKind::KeySep, token.span);
                        continue;
                    }
                    kind => kind.encoding(),
                };
                self.simple_key(token.span, encoding);
                self.opt_whitespace();
                continue 'dot;
            }
            self.simple_key(dot.span.after(), None);
        }
        success
    }

    fn value(&mut self) {
        let token = loop {
            let Some(token) = self.next_token() else {
                let previous = self.previous_content_span();
                self.report(
                    Diagnostic::new("missing value")
                        .expected(&[Expected::Description("value")])
                        .at(previous.after()),
                );
                return;
            };
            if token.kind != TokenKind::Equals {
                break token;
            }
            self.report(Diagnostic::new("extra `=`").expected(&[]).at(token.span));
            self.event(EventKind::Error, token.span);
        };
        match token.kind {
            TokenKind::Comment
            | TokenKind::Comma
            | TokenKind::Newline
            | TokenKind::Eof
            | TokenKind::Whitespace => {
                self.scalar(token.span.before(), None);
                self.step_back();
            }
            TokenKind::LeftCurlyBracket => self.inline_table(token),
            TokenKind::RightCurlyBracket => self.missing_inline_table_open(token),
            TokenKind::LeftSquareBracket => self.array(token),
            TokenKind::RightSquareBracket => self.missing_array_open(token),
            TokenKind::Equals => unreachable!("skipped above"),
            TokenKind::LiteralString
            | TokenKind::BasicString
            | TokenKind::MlLiteralString
            | TokenKind::MlBasicString
            | TokenKind::Dot
            | TokenKind::Atom => self.on_scalar(token),
        }
    }

    fn missing_inline_table_open(&mut self, close: Token) {
        self.report(
            Diagnostic::new("missing inline table opening")
                .expected(&[Expected::Literal("{")])
                .at(close.span.before()),
        );
        let _ = self.open_nested(EventKind::InlineTableOpen, close.span.before());
        self.close_nested(EventKind::InlineTableClose, close.span);
    }

    fn missing_array_open(&mut self, close: Token) {
        self.report(
            Diagnostic::new("missing array opening")
                .expected(&[Expected::Literal("[")])
                .at(close.span.before()),
        );
        let _ = self.open_nested(EventKind::ArrayOpen, close.span.before());
        self.close_nested(EventKind::ArrayClose, close.span);
    }

    /// A scalar; unquoted scalars absorb dots and `whitespace + atom` (dates with a space).
    fn on_scalar(&mut self, scalar: Token) {
        let mut span = scalar.span;
        let encoding = scalar.kind.encoding();
        if matches!(scalar.kind, TokenKind::Dot | TokenKind::Atom) {
            while let Some(next) = self.peek(0) {
                match next.kind {
                    TokenKind::Whitespace => match self.peek(1) {
                        Some(second) if second.kind == TokenKind::Atom => {
                            span = span.append(second.span);
                            self.pos += 2;
                        }
                        _ => break,
                    },
                    TokenKind::Dot | TokenKind::Atom => {
                        span = span.append(next.span);
                        self.pos += 1;
                    }
                    _ => break,
                }
            }
        }
        self.scalar(span, encoding);
    }

    fn missing_comma_in_array(&mut self, token: Token, needs_value: bool) {
        if !needs_value {
            self.report(
                Diagnostic::new("missing comma between array elements")
                    .expected(&[Expected::Literal(",")])
                    .at(token.span.before()),
            );
            self.event(EventKind::ValueSep, token.span.before());
        }
    }

    fn array(&mut self, open: Token) {
        if !self.open_nested(EventKind::ArrayOpen, open.span) {
            if let Some(span) = self.ignore_to_value_close(TokenKind::RightSquareBracket) {
                self.close_nested(EventKind::ArrayClose, span);
            }
            return;
        }
        let mut needs_value = true;
        while let Some(token) = self.next_token() {
            match token.kind {
                TokenKind::Comment => self.after_comment(token),
                TokenKind::Whitespace => self.event(EventKind::Whitespace, token.span),
                TokenKind::Newline => self.newline(token.span),
                TokenKind::Eof => break,
                TokenKind::Comma => {
                    if needs_value {
                        self.report(
                            Diagnostic::new("extra comma in array")
                                .expected(&[Expected::Description("value")])
                                .at(token.span),
                        );
                        self.event(EventKind::Error, token.span);
                    } else {
                        self.event(EventKind::ValueSep, token.span);
                        needs_value = true;
                    }
                }
                TokenKind::Equals => {
                    self.report(
                        Diagnostic::new("unexpected `=` in array")
                            .expected(&[Expected::Description("value"), Expected::Literal("]")])
                            .at(token.span),
                    );
                    self.event(EventKind::Error, token.span);
                }
                TokenKind::LeftCurlyBracket => {
                    self.missing_comma_in_array(token, needs_value);
                    self.inline_table(token);
                    needs_value = false;
                }
                TokenKind::RightCurlyBracket => {
                    self.missing_comma_in_array(token, needs_value);
                    self.missing_inline_table_open(token);
                    needs_value = false;
                }
                TokenKind::LeftSquareBracket => {
                    self.missing_comma_in_array(token, needs_value);
                    self.array(token);
                    needs_value = false;
                }
                TokenKind::RightSquareBracket => {
                    self.close_nested(EventKind::ArrayClose, token.span);
                    return;
                }
                TokenKind::LiteralString
                | TokenKind::BasicString
                | TokenKind::MlLiteralString
                | TokenKind::MlBasicString
                | TokenKind::Dot
                | TokenKind::Atom => {
                    self.missing_comma_in_array(token, needs_value);
                    self.on_scalar(token);
                    needs_value = false;
                }
            }
        }
        let previous = self.previous_content_span();
        self.report(
            Diagnostic::new("unclosed array")
                .expected(&[Expected::Literal("]")])
                .at(previous.after()),
        );
        self.close_nested(EventKind::ArrayClose, previous.after());
    }

    /// Starts a key inside an inline table; a leading dot means an empty first key.
    fn inline_key(&mut self, token: Token) {
        if token.kind == TokenKind::Dot {
            self.simple_key(token.span.before(), None);
            self.step_back();
        } else {
            self.simple_key(token.span, token.kind.encoding());
        }
        self.opt_dot_keys();
    }

    fn report_inline(&mut self, description: &'static str, state: InlineState, token: Token) {
        self.report(
            Diagnostic::new(description)
                .expected(state.expected())
                .at(token.span.before()),
        );
    }

    #[allow(clippy::too_many_lines)] // One arm per token and state, mirroring the grammar.
    fn inline_table(&mut self, open: Token) {
        if !self.open_nested(EventKind::InlineTableOpen, open.span) {
            if let Some(span) = self.ignore_to_value_close(TokenKind::RightCurlyBracket) {
                self.close_nested(EventKind::InlineTableClose, span);
            }
            return;
        }
        let mut state = InlineState::Key;
        while let Some(token) = self.next_token() {
            match token.kind {
                TokenKind::Comment => self.after_comment(token),
                TokenKind::Whitespace => self.event(EventKind::Whitespace, token.span),
                TokenKind::Newline => self.newline(token.span),
                TokenKind::Eof => break,
                TokenKind::Comma => match state {
                    InlineState::Key | InlineState::Equals | InlineState::Value => {
                        self.report_inline("extra comma in inline table", state, token);
                        self.event(EventKind::Error, token.span);
                    }
                    InlineState::Comma => {
                        self.event(EventKind::ValueSep, token.span);
                        state = InlineState::Key;
                    }
                },
                TokenKind::Equals => match state {
                    InlineState::Key => {
                        self.simple_key(token.span.before(), None);
                        self.event(EventKind::KeyValSep, token.span);
                        state = InlineState::Value;
                    }
                    InlineState::Equals => {
                        self.event(EventKind::KeyValSep, token.span);
                        state = InlineState::Value;
                    }
                    InlineState::Value | InlineState::Comma => {
                        self.report_inline(
                            "extra assignment between key-value pairs",
                            state,
                            token,
                        );
                        self.event(EventKind::Error, token.span);
                    }
                },
                TokenKind::LeftCurlyBracket | TokenKind::LeftSquareBracket => {
                    let is_table = token.kind == TokenKind::LeftCurlyBracket;
                    match state {
                        InlineState::Key | InlineState::Comma => {
                            self.report_inline(
                                "missing key for inline table element",
                                state,
                                token,
                            );
                            self.event(EventKind::Error, token.span);
                            let closing = if is_table {
                                TokenKind::RightCurlyBracket
                            } else {
                                TokenKind::RightSquareBracket
                            };
                            if let Some(span) = self.ignore_to_value_close(closing) {
                                self.event(EventKind::Error, span);
                            }
                        }
                        InlineState::Equals | InlineState::Value => {
                            if matches!(state, InlineState::Equals) {
                                self.report_inline(
                                    "missing assignment between key-value pairs",
                                    state,
                                    token,
                                );
                            }
                            if is_table {
                                self.inline_table(token);
                            } else {
                                self.array(token);
                            }
                            state = InlineState::Comma;
                        }
                    }
                }
                TokenKind::RightCurlyBracket => {
                    match state {
                        InlineState::Key | InlineState::Comma => {}
                        InlineState::Equals => {
                            self.event(EventKind::KeyValSep, token.span.before());
                            self.scalar(token.span.before(), Some(Encoding::Literal));
                        }
                        InlineState::Value => {
                            self.scalar(token.span.before(), Some(Encoding::Literal));
                        }
                    }
                    self.close_nested(EventKind::InlineTableClose, token.span);
                    return;
                }
                TokenKind::RightSquareBracket => match state {
                    InlineState::Key | InlineState::Equals | InlineState::Comma => {
                        self.report_inline("invalid inline table element", state, token);
                        self.event(EventKind::Error, token.span);
                    }
                    InlineState::Value => {
                        self.missing_array_open(token);
                        state = InlineState::Comma;
                    }
                },
                TokenKind::LiteralString
                | TokenKind::BasicString
                | TokenKind::MlLiteralString
                | TokenKind::MlBasicString
                | TokenKind::Dot
                | TokenKind::Atom => match state {
                    InlineState::Key => {
                        self.inline_key(token);
                        state = InlineState::Equals;
                    }
                    InlineState::Equals => {
                        self.report_inline(
                            "missing assignment between key-value pairs",
                            state,
                            token,
                        );
                        self.on_scalar(token);
                        state = InlineState::Comma;
                    }
                    InlineState::Value => {
                        self.on_scalar(token);
                        state = InlineState::Comma;
                    }
                    InlineState::Comma => {
                        self.report_inline("missing comma between key-value pairs", state, token);
                        self.inline_key(token);
                        state = InlineState::Equals;
                    }
                },
            }
        }
        let previous = self.previous_content_span();
        match state {
            InlineState::Key | InlineState::Comma => {}
            InlineState::Equals => {
                self.event(EventKind::KeyValSep, previous.after());
                self.scalar(previous.after(), Some(Encoding::Literal));
            }
            InlineState::Value => {
                self.scalar(previous.after(), Some(Encoding::Literal));
            }
        }
        self.report(
            Diagnostic::new("unclosed inline table")
                .expected(&[Expected::Literal("}")])
                .at(previous.after()),
        );
        self.close_nested(EventKind::InlineTableClose, previous.after());
    }

    fn opt_whitespace(&mut self) {
        if let Some(whitespace) = self.next_token_if(TokenKind::Whitespace) {
            self.event(EventKind::Whitespace, whitespace.span);
        }
    }

    /// The rest of a line after a key-value pair or table header.
    fn ws_comment_newline(&mut self) {
        while let Some(token) = self.next_token() {
            match token.kind {
                TokenKind::Comment => {
                    self.after_comment(token);
                    break;
                }
                TokenKind::Whitespace => self.event(EventKind::Whitespace, token.span),
                TokenKind::Newline => {
                    self.newline(token.span);
                    break;
                }
                TokenKind::Eof => break,
                _ => {
                    self.report(
                        Diagnostic::new("unexpected key or value")
                            .expected(&[Expected::Literal("\n"), Expected::Literal("#")])
                            .at(token.span.before()),
                    );
                    self.event(EventKind::Error, token.span);
                    self.ignore_to_newline();
                    break;
                }
            }
        }
    }

    /// A comment, which must end the line.
    fn after_comment(&mut self, comment: Token) {
        self.comment(comment.span);
        let Some(token) = self.next_token() else {
            return;
        };
        match token.kind {
            TokenKind::Newline => self.newline(token.span),
            TokenKind::Eof => {}
            _ => {
                self.report(
                    Diagnostic::new("unexpected content between comment and newline")
                        .expected(&[Expected::Literal("\n")])
                        .at(token.span.before()),
                );
                self.event(EventKind::Error, token.span);
                self.ignore_to_newline();
            }
        }
    }

    fn eof(&mut self) {
        let Some(token) = self.next_token() else {
            return;
        };
        if token.kind == TokenKind::Eof {
            return;
        }
        self.report(
            Diagnostic::new("unexpected content")
                .expected(&[])
                .at(token.span.before()),
        );
        self.event(EventKind::Error, token.span);
        while let Some(token) = self.next_token() {
            if token.kind != TokenKind::Eof {
                self.event(EventKind::Error, token.span);
            }
        }
    }

    fn ignore_to_newline(&mut self) {
        while let Some(token) = self.next_token() {
            match token.kind {
                TokenKind::Comment => {
                    self.after_comment(token);
                    break;
                }
                TokenKind::Whitespace => self.event(EventKind::Whitespace, token.span),
                TokenKind::Newline => {
                    self.newline(token.span);
                    break;
                }
                TokenKind::Eof => break,
                _ => self.event(EventKind::Error, token.span),
            }
        }
    }

    /// Skips a nested value that is too deep, returning its closing bracket's span.
    fn ignore_to_value_close(&mut self, closing: TokenKind) -> Option<Span> {
        let mut arrays = 0usize;
        let mut inline_tables = 0usize;
        while let Some(token) = self.next_token() {
            match token.kind {
                TokenKind::Comment => self.after_comment(token),
                TokenKind::Whitespace => self.event(EventKind::Whitespace, token.span),
                TokenKind::Newline => self.newline(token.span),
                TokenKind::LeftSquareBracket => {
                    self.event(EventKind::Error, token.span);
                    arrays += 1;
                }
                TokenKind::RightSquareBracket => {
                    if arrays == 0 && closing == TokenKind::RightSquareBracket {
                        return Some(token.span);
                    }
                    self.event(EventKind::Error, token.span);
                    arrays = arrays.saturating_sub(1);
                }
                TokenKind::LeftCurlyBracket => {
                    self.event(EventKind::Error, token.span);
                    inline_tables += 1;
                }
                TokenKind::RightCurlyBracket => {
                    if inline_tables == 0 && closing == TokenKind::RightCurlyBracket {
                        return Some(token.span);
                    }
                    self.event(EventKind::Error, token.span);
                    inline_tables = inline_tables.saturating_sub(1);
                }
                TokenKind::Eof => break,
                _ => self.event(EventKind::Error, token.span),
            }
        }
        None
    }
}

/// Reports a dotted key path that is too long, as the readers of events do.
pub(crate) fn path_too_long(path_len: usize) -> bool {
    MAX_DEPTH <= path_len
}
