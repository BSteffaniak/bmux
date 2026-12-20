//! Parsing of component values, rules and declarations (CSS Syntax Level 3, section 5).
//!
//! The token stream is first grouped into component values (functions and simple blocks),
//! which is context free. Every rule and declaration algorithm then runs over component
//! value slices: a simple block's closing token becomes the end of its contents, which is
//! exactly where the specification's "ending token" stops nested consumption.

use super::token::{Span, SyntaxError, Token};
use super::tokenizer::{Tokenizer, TokenizerOptions, preprocess};

/// The kind of a simple block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlockKind {
    /// `( ... )`.
    Paren,
    /// `[ ... ]`.
    Square,
    /// `{ ... }`.
    Curly,
}

impl BlockKind {
    const fn closing(self) -> Token {
        match self {
            Self::Paren => Token::CloseParen,
            Self::Square => Token::CloseSquare,
            Self::Curly => Token::CloseCurly,
        }
    }
}

/// A function: a name and its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    /// The name, as written (not lowercased).
    pub name: String,
    /// The arguments.
    pub arguments: Vec<ComponentValue>,
    /// Source span, including the closing parenthesis when present.
    pub span: Span,
}

/// A simple block.
#[derive(Debug, Clone, PartialEq)]
pub struct SimpleBlock {
    /// Which bracket opened it.
    pub kind: BlockKind,
    /// The contents.
    pub contents: Vec<ComponentValue>,
    /// Source span, including the brackets.
    pub span: Span,
}

/// A component value: a preserved token, a function, or a simple block.
#[derive(Debug, Clone, PartialEq)]
pub enum ComponentValue {
    /// Any token other than `{`, `[`, `(` and function tokens.
    Token(Token, Span),
    /// A function.
    Function(Function),
    /// A simple block.
    Block(SimpleBlock),
}

impl ComponentValue {
    /// The source span.
    #[must_use]
    pub const fn span(&self) -> Span {
        match self {
            Self::Token(_, span) => *span,
            Self::Function(function) => function.span,
            Self::Block(block) => block.span,
        }
    }

    /// The token when this is a preserved token.
    #[must_use]
    pub const fn token(&self) -> Option<&Token> {
        match self {
            Self::Token(token, _) => Some(token),
            _ => None,
        }
    }

    /// Whether this is a whitespace token.
    #[must_use]
    pub const fn is_whitespace(&self) -> bool {
        matches!(self, Self::Token(Token::Whitespace, _))
    }

    /// Whether this is the given preserved token.
    #[must_use]
    pub fn is_token(&self, token: &Token) -> bool {
        matches!(self, Self::Token(own, _) if own == token)
    }

    /// The simple block when this is one of `kind`.
    #[must_use]
    pub fn block(&self, kind: BlockKind) -> Option<&SimpleBlock> {
        match self {
            Self::Block(block) if block.kind == kind => Some(block),
            _ => None,
        }
    }
}

/// A qualified rule.
#[derive(Debug, Clone, PartialEq)]
pub struct QualifiedRule {
    /// The prelude.
    pub prelude: Vec<ComponentValue>,
    /// The `{}` block.
    pub block: SimpleBlock,
    /// Source span.
    pub span: Span,
}

/// An at-rule.
#[derive(Debug, Clone, PartialEq)]
pub struct AtRule {
    /// The name, without `@`, as written.
    pub name: String,
    /// The prelude.
    pub prelude: Vec<ComponentValue>,
    /// The `{}` block, if any.
    pub block: Option<SimpleBlock>,
    /// Source span.
    pub span: Span,
}

/// A rule.
#[derive(Debug, Clone, PartialEq)]
pub enum Rule {
    /// A qualified rule.
    Qualified(QualifiedRule),
    /// An at-rule.
    At(AtRule),
}

/// A declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    /// The property name, as written.
    pub name: String,
    /// The value, with `!important` removed. Whitespace around the value is kept; property
    /// grammars skip it.
    pub value: Vec<ComponentValue>,
    /// Whether `!important` was present.
    pub important: bool,
    /// Source span of the whole declaration.
    pub span: Span,
}

impl Declaration {
    /// The span of the value (excluding `!important`), when not empty.
    #[must_use]
    pub fn value_span(&self) -> Option<Span> {
        let first = self.value.iter().find(|v| !v.is_whitespace())?;
        let last = self.value.iter().rev().find(|v| !v.is_whitespace())?;
        Some(first.span().join(last.span()))
    }
}

/// Why a parse function could not produce a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ParseFailure {
    /// The input was empty (only whitespace or comments).
    Empty,
    /// The input was not valid for the grammar.
    Invalid,
    /// A valid item was followed by more input.
    ExtraInput,
}

/// An item of a rule list.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleListItem {
    /// A rule.
    Rule(Rule),
    /// An invalid construct that was skipped.
    Invalid(Span),
}

/// An item of a block's contents or a declaration list.
#[derive(Debug, Clone, PartialEq)]
pub enum BlockItem {
    /// A declaration.
    Declaration(Declaration),
    /// A nested rule.
    Rule(Rule),
    /// An invalid construct that was skipped.
    Invalid(Span),
}

/// The deepest function and block nesting kept as a tree.
///
/// Deeper opening tokens are kept as preserved tokens, so recursive consumers (cloning,
/// dropping, grammars) stay within a bounded stack on hostile input.
pub const MAX_NESTING: usize = 256;

/// Groups a token stream into component values without recursion, so hostile nesting depth
/// cannot overflow the stack.
#[must_use]
pub fn group_tokens(tokens: Vec<(Token, Span)>) -> Vec<ComponentValue> {
    enum Frame {
        Function(String, Span),
        Block(BlockKind, Span),
    }
    let mut stack: Vec<(Frame, Vec<ComponentValue>)> = Vec::new();
    let mut current: Vec<ComponentValue> = Vec::new();
    let mut last_end = 0;
    for (token, span) in tokens {
        last_end = span.end;
        let open = match &token {
            Token::OpenParen => Some(Frame::Block(BlockKind::Paren, span)),
            Token::OpenSquare => Some(Frame::Block(BlockKind::Square, span)),
            Token::OpenCurly => Some(Frame::Block(BlockKind::Curly, span)),
            Token::Function(name) => Some(Frame::Function(name.clone(), span)),
            _ => None,
        };
        if let Some(frame) = open {
            if stack.len() < MAX_NESTING {
                stack.push((frame, std::mem::take(&mut current)));
                continue;
            }
            // Past the depth limit the opening token is preserved as is.
            current.push(ComponentValue::Token(token, span));
            continue;
        }
        let closes = stack.last().is_some_and(|(frame, _)| match frame {
            Frame::Function(..) => token == Token::CloseParen,
            Frame::Block(kind, _) => token == kind.closing(),
        });
        if closes {
            close_frame(&mut stack, &mut current, span.end);
            continue;
        }
        current.push(ComponentValue::Token(token, span));
    }
    while !stack.is_empty() {
        close_frame(&mut stack, &mut current, last_end);
    }
    return current;

    #[allow(clippy::items_after_statements)]
    // A helper local to the grouping loop, defined after it for readability.
    fn close_frame(
        stack: &mut Vec<(Frame, Vec<ComponentValue>)>,
        current: &mut Vec<ComponentValue>,
        end: u32,
    ) {
        let Some((frame, parent)) = stack.pop() else {
            return;
        };
        let contents = std::mem::replace(current, parent);
        let value = match frame {
            Frame::Function(name, open) => ComponentValue::Function(Function {
                name,
                arguments: contents,
                span: Span::new(open.start, end),
            }),
            Frame::Block(kind, open) => ComponentValue::Block(SimpleBlock {
                kind,
                contents,
                span: Span::new(open.start, end),
            }),
        };
        current.push(value);
    }
}

/// Parses a list of component values from preprocessed text, returning the recoverable
/// tokenizer errors too.
#[must_use]
pub fn parse_component_values_with_errors(
    input: &str,
    options: TokenizerOptions,
) -> (Vec<ComponentValue>, Vec<SyntaxError>) {
    let mut tokenizer = Tokenizer::with_options(input, options);
    let tokens: Vec<_> = tokenizer.by_ref().collect();
    let errors = tokenizer.take_errors();
    (group_tokens(tokens), errors)
}

/// "Parse a list of component values" from preprocessed text.
#[must_use]
pub fn parse_component_values(input: &str) -> Vec<ComponentValue> {
    parse_component_values_with_errors(input, TokenizerOptions::default()).0
}

/// A cursor over component values used by the rule algorithms.
struct Stream<'a> {
    items: &'a [ComponentValue],
    pos: usize,
}

impl<'a> Stream<'a> {
    const fn new(items: &'a [ComponentValue]) -> Self {
        Self { items, pos: 0 }
    }

    fn peek(&self) -> Option<&'a ComponentValue> {
        self.items.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a ComponentValue> {
        let item = self.items.get(self.pos)?;
        self.pos += 1;
        Some(item)
    }

    fn peek_token(&self) -> Option<&'a Token> {
        self.peek().and_then(ComponentValue::token)
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(ComponentValue::is_whitespace) {
            self.pos += 1;
        }
    }

    fn span_from(&self, start: usize) -> Span {
        let first = self.items.get(start).map(ComponentValue::span);
        let last = self.items[..self.pos.min(self.items.len())]
            .last()
            .map(ComponentValue::span);
        match (first, last) {
            (Some(first), Some(last)) if start < self.pos => first.join(last),
            (Some(first), _) => Span::new(first.start, first.start),
            _ => self
                .items
                .last()
                .map_or_else(Span::default, |v| Span::new(v.span().end, v.span().end)),
        }
    }
}

/// "Consume a list of rules" / "consume a stylesheet's contents".
fn consume_rule_list(stream: &mut Stream<'_>, top_level: bool) -> Vec<RuleListItem> {
    let mut rules = Vec::new();
    loop {
        let Some(item) = stream.peek() else {
            return rules;
        };
        match item {
            ComponentValue::Token(Token::Whitespace, _) => {
                stream.pos += 1;
            }
            ComponentValue::Token(Token::Cdo | Token::Cdc, _) if top_level => {
                stream.pos += 1;
            }
            ComponentValue::Token(Token::AtKeyword(_), _) => {
                if let Some(rule) = consume_at_rule(stream, false) {
                    rules.push(RuleListItem::Rule(Rule::At(rule)));
                }
            }
            _ => {
                let start = stream.pos;
                match consume_qualified_rule(stream, false, false) {
                    Some(rule) => rules.push(RuleListItem::Rule(Rule::Qualified(rule))),
                    None => rules.push(RuleListItem::Invalid(stream.span_from(start))),
                }
            }
        }
    }
}

/// "Consume an at-rule"; the stream is at the at-keyword.
fn consume_at_rule(stream: &mut Stream<'_>, nested: bool) -> Option<AtRule> {
    let start = stream.pos;
    let Some(ComponentValue::Token(Token::AtKeyword(name), _)) = stream.next() else {
        return None;
    };
    let mut prelude = Vec::new();
    loop {
        match stream.peek() {
            None => break,
            Some(ComponentValue::Token(Token::Semicolon, _)) => {
                stream.pos += 1;
                break;
            }
            Some(ComponentValue::Token(Token::CloseCurly, _)) if nested => break,
            Some(ComponentValue::Block(block)) if block.kind == BlockKind::Curly => {
                stream.pos += 1;
                return Some(AtRule {
                    name: name.clone(),
                    prelude,
                    block: Some(block.clone()),
                    span: stream.span_from(start),
                });
            }
            Some(value) => {
                stream.pos += 1;
                prelude.push(value.clone());
            }
        }
    }
    Some(AtRule {
        name: name.clone(),
        prelude,
        block: None,
        span: stream.span_from(start),
    })
}

/// Whether a prelude starts like a custom property declaration (`--name:`).
fn looks_like_custom_property(prelude: &[ComponentValue]) -> bool {
    let mut significant = prelude.iter().filter(|v| !v.is_whitespace());
    matches!(
        (significant.next(), significant.next()),
        (
            Some(ComponentValue::Token(Token::Ident(name), _)),
            Some(ComponentValue::Token(Token::Colon, _))
        ) if name.starts_with("--")
    )
}

/// "Consume a qualified rule". `stop_at_semicolon` is the optional stop token.
fn consume_qualified_rule(
    stream: &mut Stream<'_>,
    nested: bool,
    stop_at_semicolon: bool,
) -> Option<QualifiedRule> {
    let start = stream.pos;
    let mut prelude = Vec::new();
    loop {
        match stream.peek() {
            None => return None,
            Some(ComponentValue::Token(Token::Semicolon, _)) if stop_at_semicolon => return None,
            Some(ComponentValue::Token(Token::CloseCurly, _)) if nested => return None,
            Some(ComponentValue::Block(block)) if block.kind == BlockKind::Curly => {
                if looks_like_custom_property(&prelude) {
                    if nested {
                        consume_bad_declaration_remnants(stream, nested);
                    } else {
                        stream.pos += 1;
                    }
                    return None;
                }
                stream.pos += 1;
                return Some(QualifiedRule {
                    prelude,
                    block: block.clone(),
                    span: stream.span_from(start),
                });
            }
            Some(value) => {
                stream.pos += 1;
                prelude.push(value.clone());
            }
        }
    }
}

/// "Consume the remnants of a bad declaration".
fn consume_bad_declaration_remnants(stream: &mut Stream<'_>, nested: bool) {
    loop {
        match stream.peek() {
            None => return,
            Some(ComponentValue::Token(Token::Semicolon, _)) => {
                stream.pos += 1;
                return;
            }
            Some(ComponentValue::Token(Token::CloseCurly, _)) if nested => return,
            Some(_) => stream.pos += 1,
        }
    }
}

/// Builds a declaration from its name and the component values after the colon.
fn finish_declaration(name: &str, mut value: Vec<ComponentValue>, span: Span) -> Declaration {
    let mut important = false;
    let significant: Vec<usize> = value
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, v)| !v.is_whitespace())
        .take(2)
        .map(|(index, _)| index)
        .collect();
    if let [last, bang] = significant[..]
        && matches!(&value[last], ComponentValue::Token(Token::Ident(word), _) if word.eq_ignore_ascii_case("important"))
        && value[bang].is_token(&Token::Delim('!'))
    {
        important = true;
        value.truncate(bang);
    }
    Declaration {
        name: name.to_string(),
        value,
        important,
        span,
    }
}

/// "Consume a declaration" over a stream that ends at the declaration's end (the 2021
/// algorithm, used by [`parse_declaration`] and [`parse_declaration_list`]).
fn consume_declaration_to_end(stream: &mut Stream<'_>) -> Option<Declaration> {
    let start = stream.pos;
    let Some(ComponentValue::Token(Token::Ident(name), _)) = stream.next() else {
        return None;
    };
    stream.skip_whitespace();
    if !stream.peek().is_some_and(|v| v.is_token(&Token::Colon)) {
        return None;
    }
    stream.pos += 1;
    let value: Vec<ComponentValue> = stream.items[stream.pos..].to_vec();
    stream.pos = stream.items.len();
    Some(finish_declaration(name, value, stream.span_from(start)))
}

/// "Consume a declaration" with the current algorithm: the value ends at a semicolon (or,
/// when nested, the end of the block).
fn consume_declaration(stream: &mut Stream<'_>, nested: bool) -> Option<Declaration> {
    let start = stream.pos;
    let Some(ComponentValue::Token(Token::Ident(name), _)) = stream.peek() else {
        consume_bad_declaration_remnants(stream, nested);
        return None;
    };
    stream.pos += 1;
    stream.skip_whitespace();
    if !stream.peek().is_some_and(|v| v.is_token(&Token::Colon)) {
        consume_bad_declaration_remnants(stream, nested);
        return None;
    }
    stream.pos += 1;
    let mut value = Vec::new();
    while let Some(item) = stream.peek() {
        if item.is_token(&Token::Semicolon) || (nested && item.is_token(&Token::CloseCurly)) {
            break;
        }
        value.push(item.clone());
        stream.pos += 1;
    }
    let span = stream.span_from(start);
    let declaration = finish_declaration(name, value, span);
    if !declaration.name.starts_with("--") {
        let has_block = declaration
            .value
            .iter()
            .any(|v| v.block(BlockKind::Curly).is_some());
        let others = declaration
            .value
            .iter()
            .filter(|v| !v.is_whitespace() && v.block(BlockKind::Curly).is_none())
            .count();
        let blocks = declaration
            .value
            .iter()
            .filter(|v| v.block(BlockKind::Curly).is_some())
            .count();
        if has_block && (others > 0 || blocks > 1) {
            return None;
        }
    }
    Some(declaration)
}

/// "Consume a block's contents": declarations interleaved with nested rules.
fn consume_block_contents(stream: &mut Stream<'_>) -> Vec<BlockItem> {
    let mut items = Vec::new();
    loop {
        let Some(item) = stream.peek() else {
            return items;
        };
        match item {
            ComponentValue::Token(Token::Whitespace | Token::Semicolon, _) => stream.pos += 1,
            ComponentValue::Token(Token::AtKeyword(_), _) => {
                if let Some(rule) = consume_at_rule(stream, true) {
                    items.push(BlockItem::Rule(Rule::At(rule)));
                }
            }
            _ => {
                let mark = stream.pos;
                if let Some(declaration) = consume_declaration(stream, true) {
                    items.push(BlockItem::Declaration(declaration));
                    continue;
                }
                stream.pos = mark;
                match consume_qualified_rule(stream, true, true) {
                    Some(rule) => items.push(BlockItem::Rule(Rule::Qualified(rule))),
                    None => items.push(BlockItem::Invalid(stream.span_from(mark))),
                }
            }
        }
    }
}

/// "Consume a list of declarations" (CSS Syntax 2021 algorithm, without nested rules).
fn consume_declaration_list(stream: &mut Stream<'_>) -> Vec<BlockItem> {
    let mut items = Vec::new();
    loop {
        let Some(item) = stream.peek() else {
            return items;
        };
        match item {
            ComponentValue::Token(Token::Whitespace | Token::Semicolon, _) => stream.pos += 1,
            ComponentValue::Token(Token::AtKeyword(_), _) => {
                if let Some(rule) = consume_at_rule(stream, false) {
                    items.push(BlockItem::Rule(Rule::At(rule)));
                }
            }
            ComponentValue::Token(Token::Ident(_), _) => {
                let start = stream.pos;
                while stream
                    .peek()
                    .is_some_and(|v| !v.is_token(&Token::Semicolon))
                {
                    stream.pos += 1;
                }
                let mut inner = Stream::new(&stream.items[start..stream.pos]);
                match consume_declaration_to_end(&mut inner) {
                    Some(declaration) => items.push(BlockItem::Declaration(declaration)),
                    None => items.push(BlockItem::Invalid(stream.span_from(start))),
                }
            }
            _ => {
                let start = stream.pos;
                while stream
                    .peek()
                    .is_some_and(|v| !v.is_token(&Token::Semicolon))
                {
                    stream.pos += 1;
                }
                items.push(BlockItem::Invalid(stream.span_from(start)));
            }
        }
    }
}

/// "Parse a stylesheet" from preprocessed text.
#[must_use]
pub fn parse_stylesheet(input: &str) -> Vec<RuleListItem> {
    parse_stylesheet_values(&parse_component_values(input))
}

/// "Parse a stylesheet" from component values.
#[must_use]
pub fn parse_stylesheet_values(values: &[ComponentValue]) -> Vec<RuleListItem> {
    consume_rule_list(&mut Stream::new(values), true)
}

/// "Parse a list of rules" from component values (not top level, so CDO and CDC are not
/// skipped).
#[must_use]
pub fn parse_rule_list(values: &[ComponentValue]) -> Vec<RuleListItem> {
    consume_rule_list(&mut Stream::new(values), false)
}

/// "Parse a rule" from component values.
///
/// # Errors
///
/// Returns why no single rule could be read.
pub fn parse_rule(values: &[ComponentValue]) -> Result<Rule, ParseFailure> {
    let mut stream = Stream::new(values);
    stream.skip_whitespace();
    let rule = match stream.peek() {
        None => return Err(ParseFailure::Empty),
        Some(ComponentValue::Token(Token::AtKeyword(_), _)) => {
            Rule::At(consume_at_rule(&mut stream, false).ok_or(ParseFailure::Invalid)?)
        }
        Some(_) => Rule::Qualified(
            consume_qualified_rule(&mut stream, false, false).ok_or(ParseFailure::Invalid)?,
        ),
    };
    stream.skip_whitespace();
    if stream.peek().is_some() {
        return Err(ParseFailure::ExtraInput);
    }
    Ok(rule)
}

/// "Parse a declaration" from component values.
///
/// # Errors
///
/// Returns why no declaration could be read.
pub fn parse_declaration(values: &[ComponentValue]) -> Result<Declaration, ParseFailure> {
    let mut stream = Stream::new(values);
    stream.skip_whitespace();
    match stream.peek() {
        None => Err(ParseFailure::Empty),
        Some(ComponentValue::Token(Token::Ident(_), _)) => {
            consume_declaration_to_end(&mut stream).ok_or(ParseFailure::Invalid)
        }
        Some(_) => Err(ParseFailure::Invalid),
    }
}

/// "Parse a list of declarations" (CSS Syntax 2021) from component values.
#[must_use]
pub fn parse_declaration_list(values: &[ComponentValue]) -> Vec<BlockItem> {
    consume_declaration_list(&mut Stream::new(values))
}

/// "Parse a block's contents" from component values: declarations and nested rules, as used
/// for style rule blocks and `style` attributes.
#[must_use]
pub fn parse_block_contents(values: &[ComponentValue]) -> Vec<BlockItem> {
    consume_block_contents(&mut Stream::new(values))
}

/// "Parse a component value" from component values.
///
/// # Errors
///
/// Returns why no single component value could be read.
pub fn parse_one_component_value(
    values: &[ComponentValue],
) -> Result<ComponentValue, ParseFailure> {
    let mut stream = Stream::new(values);
    stream.skip_whitespace();
    let value = stream.next().ok_or(ParseFailure::Empty)?.clone();
    stream.skip_whitespace();
    if stream.peek().is_some() {
        return Err(ParseFailure::ExtraInput);
    }
    Ok(value)
}

/// Parses a `style` attribute value: its declarations (nested rules are ignored).
#[must_use]
pub fn parse_style_attribute(input: &str) -> (String, Vec<Declaration>) {
    let source = preprocess(input).into_owned();
    let values = parse_component_values(&source);
    let declarations = parse_block_contents(&values)
        .into_iter()
        .filter_map(|item| match item {
            BlockItem::Declaration(declaration) => Some(declaration),
            _ => None,
        })
        .collect();
    (source, declarations)
}

/// Token-level helpers on component values for grammars.
impl Stream<'_> {
    #[allow(dead_code)]
    fn peek_is(&self, token: &Token) -> bool {
        self.peek_token() == Some(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_nesting_does_not_overflow() {
        let input = "(".repeat(200_000);
        let values = parse_component_values(&input);
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn style_attribute() {
        let (_, declarations) = parse_style_attribute("color: red; margin : 0 !important");
        assert_eq!(declarations.len(), 2);
        assert!(declarations[1].important);
    }
}
