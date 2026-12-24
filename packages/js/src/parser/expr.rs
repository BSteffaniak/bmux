//! Expressions, the arrow / destructuring cover grammar, and patterns.

use std::fmt::Write as _;

use super::Parser;
use crate::ast::{
    AssignOp, BinaryOp, Expr, ExprOrSpread, LogicalOp, MemberProp, Name, Param, PatProp, Pattern,
    Prop, PropKey, Str16, TemplateStrings, UnaryOp,
};
use crate::lexer::{Punct, Span, SyntaxError, TokenKind};

/// Arrow-only parenthesized forms (`()`, `(a, ...b)`, `(a,)`), kept until `=>` is seen.
#[derive(Debug, Clone)]
pub struct ArrowCover<'a> {
    pub start: u32,
    pub items: Vec<ExprOrSpread<'a>>,
}

const fn binary_op(p: Punct, no_in: bool, is_in: bool, is_instanceof: bool) -> Option<(u8, Op)> {
    use Punct as P;
    if is_in {
        return if no_in {
            None
        } else {
            Some((8, Op::Bin(BinaryOp::In)))
        };
    }
    if is_instanceof {
        return Some((8, Op::Bin(BinaryOp::InstanceOf)));
    }
    Some(match p {
        P::QuestionQuestion => (1, Op::Log(LogicalOp::Nullish)),
        P::PipePipe => (1, Op::Log(LogicalOp::Or)),
        P::AmpAmp => (2, Op::Log(LogicalOp::And)),
        P::Pipe => (3, Op::Bin(BinaryOp::BitOr)),
        P::Caret => (4, Op::Bin(BinaryOp::BitXor)),
        P::Amp => (5, Op::Bin(BinaryOp::BitAnd)),
        P::EqEq => (6, Op::Bin(BinaryOp::Eq)),
        P::NotEq => (6, Op::Bin(BinaryOp::NotEq)),
        P::EqEqEq => (6, Op::Bin(BinaryOp::StrictEq)),
        P::NotEqEq => (6, Op::Bin(BinaryOp::StrictNotEq)),
        P::Lt => (8, Op::Bin(BinaryOp::Lt)),
        P::Gt => (8, Op::Bin(BinaryOp::Gt)),
        P::LtEq => (8, Op::Bin(BinaryOp::LtEq)),
        P::GtEq => (8, Op::Bin(BinaryOp::GtEq)),
        P::Shl => (9, Op::Bin(BinaryOp::Shl)),
        P::Shr => (9, Op::Bin(BinaryOp::Shr)),
        P::UShr => (9, Op::Bin(BinaryOp::UShr)),
        P::Plus => (10, Op::Bin(BinaryOp::Add)),
        P::Minus => (10, Op::Bin(BinaryOp::Sub)),
        P::Star => (11, Op::Bin(BinaryOp::Mul)),
        P::Slash => (11, Op::Bin(BinaryOp::Div)),
        P::Percent => (11, Op::Bin(BinaryOp::Mod)),
        P::StarStar => (12, Op::Bin(BinaryOp::Exp)),
        _ => return None,
    })
}

#[derive(Clone, Copy)]
enum Op {
    Bin(BinaryOp),
    Log(LogicalOp),
}

const fn assign_op(p: Punct) -> Option<AssignOp> {
    use Punct as P;
    Some(match p {
        P::Eq => AssignOp::Assign,
        P::PlusEq => AssignOp::Binary(BinaryOp::Add),
        P::MinusEq => AssignOp::Binary(BinaryOp::Sub),
        P::StarEq => AssignOp::Binary(BinaryOp::Mul),
        P::SlashEq => AssignOp::Binary(BinaryOp::Div),
        P::PercentEq => AssignOp::Binary(BinaryOp::Mod),
        P::StarStarEq => AssignOp::Binary(BinaryOp::Exp),
        P::ShlEq => AssignOp::Binary(BinaryOp::Shl),
        P::ShrEq => AssignOp::Binary(BinaryOp::Shr),
        P::UShrEq => AssignOp::Binary(BinaryOp::UShr),
        P::AmpEq => AssignOp::Binary(BinaryOp::BitAnd),
        P::PipeEq => AssignOp::Binary(BinaryOp::BitOr),
        P::CaretEq => AssignOp::Binary(BinaryOp::BitXor),
        P::AmpAmpEq => AssignOp::Logical(LogicalOp::And),
        P::PipePipeEq => AssignOp::Logical(LogicalOp::Or),
        P::QuestionQuestionEq => AssignOp::Logical(LogicalOp::Nullish),
        _ => return None,
    })
}

/// `__proto__` as UTF-16.
const PROTO: &[u16] = &[0x5F, 0x5F, 0x70, 0x72, 0x6F, 0x74, 0x6F, 0x5F, 0x5F];

/// `s` as UTF-16 in `arena`.
pub fn str16<'a>(arena: &'a crate::arena::Arena, s: &str) -> Str16<'a> {
    arena.alloc_utf16(s)
}

impl<'a> Parser<'a> {
    /// `Expression`: comma-separated assignment expressions.
    pub fn parse_expression(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        let first = self.parse_assignment()?;
        self.continue_sequence(first, start)
    }

    fn continue_sequence(&mut self, first: Expr<'a>, start: u32) -> Result<Expr<'a>, SyntaxError> {
        if !self.is(Punct::Comma) {
            return Ok(first);
        }
        let mut items = self.take_vec();
        items.push(first);
        while self.eat(Punct::Comma)? {
            self.grown(&items);
            items.push(self.parse_assignment()?);
        }
        Ok(Expr::Seq(self.slice(items), self.span_from(start)))
    }

    /// Parses a left-hand-side expression or a full expression (for `for (` heads): returns
    /// after a conditional expression so the caller can check for `in` / `of`.
    pub fn parse_lhs_or_expression(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        if self.is_arrow_start()? || (self.ctx.yield_kw && self.is_kw("yield")) {
            return self.parse_assignment();
        }
        let e = self.parse_conditional()?;
        if self.is(Punct::Arrow) || assign_op_at(self).is_some() {
            return self.finish_assignment(e, start, false);
        }
        Ok(e)
    }

    /// Continues `expr` (already parsed from `start`) into a full expression.
    pub fn continue_expression(
        &mut self,
        expr: Expr<'a>,
        start: u32,
    ) -> Result<Expr<'a>, SyntaxError> {
        self.continue_sequence(expr, start)
    }

    fn is_arrow_start(&self) -> Result<bool, SyntaxError> {
        if let TokenKind::Identifier { name, .. } = &self.tok.kind {
            let next = self.peek()?;
            if next.is(Punct::Arrow) && !next.newline_before {
                return Ok(true);
            }
            if &**name == "async"
                && !next.newline_before
                && let TokenKind::Identifier { .. } = next.kind
            {
                let mut lx = self.lx.clone();
                lx.next_token()?;
                let after = lx.next_token()?;
                return Ok(after.is(Punct::Arrow) && !after.newline_before);
            }
        }
        Ok(false)
    }

    /// `AssignmentExpression`.
    pub fn parse_assignment(&mut self) -> Result<Expr<'a>, SyntaxError> {
        crate::stack::check(self.start())?;
        if self.ctx.yield_kw && self.is_kw("yield") {
            return self.parse_yield();
        }
        if self.ctx.yield_kw && self.is_name("yield") {
            return self.error("escaped `yield`", self.start());
        }
        let start = self.start();
        // `x => ...` and `async x => ...`.
        if let TokenKind::Identifier { name, escaped } = &self.tok.kind {
            let next = self.peek()?;
            if next.is(Punct::Arrow) {
                if next.newline_before {
                    return self.error("line break before `=>`", next.span.start);
                }
                let name: Name<'a> = *name;
                let span = self.tok.span;
                if *escaped
                    && self.is_reserved_word(&name)
                    && &*name != "yield"
                    && &*name != "await"
                {
                    return self.error("keyword must not contain escapes", span.start);
                }
                self.check_identifier(name.0, span.start, true)?;
                self.advance()?;
                let params = vec![Param {
                    pattern: Pattern::Ident(name, span),
                    rest: false,
                }];
                return self.parse_arrow_function(start, params, false, true);
            }
            if &**name == "async"
                && !*escaped
                && !next.newline_before
                && matches!(next.kind, TokenKind::Identifier { .. })
            {
                let mut lx = self.lx.clone();
                let ident = lx.next_token()?;
                let after = lx.next_token()?;
                if after.is(Punct::Arrow) {
                    if after.newline_before {
                        return self.error("line break before `=>`", after.span.start);
                    }
                    self.advance()?;
                    let TokenKind::Identifier { name, .. } = &self.tok.kind else {
                        return self.unexpected();
                    };
                    let name: Name<'a> = *name;
                    if &*name == "await" {
                        return self.error("`await` as async arrow parameter", ident.span.start);
                    }
                    let span = self.tok.span;
                    self.advance()?;
                    let params = vec![Param {
                        pattern: Pattern::Ident(name, span),
                        rest: false,
                    }];
                    return self.parse_arrow_function(start, params, true, true);
                }
            }
        }
        let defer = std::mem::replace(&mut self.defer_cover, false);
        let saved_cover = self.cover_init_error.take();
        let saved_yield = self.yield_await_pos.take();
        let saved_await_ident = self.await_ident_pos.take();
        let lhs = self.parse_conditional();
        let result = lhs.and_then(|lhs| self.finish_assignment(lhs, start, defer));
        self.defer_cover = defer;
        if self.cover_init_error.is_none() {
            self.cover_init_error = saved_cover;
        }
        if let Some(p) = saved_yield {
            self.yield_await_pos = Some(p);
        }
        if let Some(p) = saved_await_ident {
            self.await_ident_pos = Some(p);
        }
        result
    }

    fn finish_assignment(
        &mut self,
        lhs: Expr<'a>,
        start: u32,
        defer: bool,
    ) -> Result<Expr<'a>, SyntaxError> {
        if self.is(Punct::Arrow) {
            return self.arrow_from_cover(lhs, start);
        }
        if let Some(op) = assign_op_at(self) {
            let target = if op == AssignOp::Assign {
                self.expr_to_assignment_target(lhs, true)?
            } else {
                self.expr_to_assignment_target(lhs, false)?
            };
            self.cover_init_error = None;
            self.advance()?;
            let value = self.parse_assignment()?;
            return Ok(Expr::Assign {
                op,
                target: self.alloc(target),
                value: self.alloc(value),
                span: self.span_from(start),
            });
        }
        if !defer && let Some(at) = self.cover_init_error.take() {
            return self.error("invalid shorthand property initializer", at);
        }
        if let Some(cover) = &self.arrow_cover
            && cover.start == start
        {
            return self.unexpected();
        }
        Ok(lhs)
    }

    fn arrow_from_cover(&mut self, lhs: Expr<'a>, start: u32) -> Result<Expr<'a>, SyntaxError> {
        if self.tok.newline_before {
            return self.error("line break before `=>`", self.start());
        }
        let (items, is_async) = match lhs {
            Expr::Paren(inner, span) if span.start == start => {
                let items = match self.arrow_cover.take() {
                    Some(c) if c.start == start => c.items,
                    other => {
                        self.arrow_cover = other;
                        let mut v = self.take_vec();
                        match *inner {
                            Expr::Seq(items, _) => {
                                v.extend(items.iter().map(|expr| ExprOrSpread {
                                    expr: *expr,
                                    spread: false,
                                }));
                            }
                            e => v.push(ExprOrSpread {
                                expr: e,
                                spread: false,
                            }),
                        }
                        v
                    }
                };
                (items, false)
            }
            Expr::Call {
                callee,
                args,
                optional: false,
                span,
            } if span.start == start
                && self.async_arrow_cover == Some(start)
                && matches!(callee, Expr::Ident(n, _) if &**n == "async") =>
            {
                let mut v = self.take_vec();
                v.extend_from_slice(args);
                (v, true)
            }
            _ => return self.unexpected(),
        };
        self.async_arrow_cover = None;
        if let Some(at) = self.yield_await_pos
            && at >= start
        {
            return self.error("yield or await expression in arrow parameters", at);
        }
        if is_async
            && let Some(at) = self.await_ident_pos
            && at >= start
        {
            return self.error("`await` in async arrow parameters", at);
        }
        self.cover_init_error = None;
        let mut params = self.take_vec();
        let n = items.len();
        for (i, item) in items.iter().copied().enumerate() {
            let pattern = self.expr_to_binding_pattern(item.expr)?;
            if item.spread {
                if i + 1 != n {
                    return self.error("rest parameter must be last", start);
                }
                if matches!(pattern, Pattern::Assign(..)) {
                    return self.error("rest parameter may not have a default", start);
                }
            }
            params.push(Param {
                pattern,
                rest: item.spread,
            });
        }
        self.give_back(items);
        self.parse_arrow_function(start, params, is_async, false)
    }

    /// Converts an expression to an assignment target (`=`, compound assignment, `for-in/of`).
    pub fn expr_to_assignment_target(
        &mut self,
        expr: Expr<'a>,
        destructure: bool,
    ) -> Result<Pattern<'a>, SyntaxError> {
        let span = expr.span();
        match expr {
            Expr::Ident(name, span) => {
                if self.ctx.strict && (&*name == "eval" || &*name == "arguments") {
                    return self.error(
                        format!("cannot assign to `{name}` in strict mode"),
                        span.start,
                    );
                }
                Ok(Pattern::Ident(name, span))
            }
            Expr::Member {
                optional: false, ..
            }
            | Expr::SuperMember(..) => Ok(Pattern::Expr(self.alloc(expr))),
            Expr::Paren(inner, _) => self.paren_assignment_target(*inner, span),
            Expr::Array(elems, span) if destructure => {
                let mut out = self.take_vec();
                let mut rest = None;
                let n = elems.len();
                for (i, el) in elems.iter().enumerate() {
                    match el {
                        None => out.push(None),
                        Some(ExprOrSpread { expr, spread: true }) => {
                            if i + 1 != n || self.array_trailing_comma.contains(&span.start) {
                                return self.error("rest element must be last", span.start);
                            }
                            let target = self.expr_to_assignment_target(*expr, true)?;
                            if matches!(target, Pattern::Assign(..)) {
                                return self
                                    .error("rest element may not have a default", span.start);
                            }
                            rest = Some(self.alloc(target));
                        }
                        Some(ExprOrSpread { expr, .. }) => {
                            out.push(Some(self.expr_to_assignment_element(*expr)?));
                        }
                    }
                }
                Ok(Pattern::Array {
                    elems: self.slice(out),
                    rest,
                    span,
                })
            }
            Expr::Object(props, span) if destructure => {
                let mut out = self.take_vec();
                let mut rest = None;
                let n = props.len();
                for (i, prop) in props.iter().enumerate() {
                    match prop {
                        Prop::KeyValue(key, value) => out.push(PatProp {
                            key: *key,
                            value: self.expr_to_assignment_element(*value)?,
                        }),
                        Prop::Proto(value) => out.push(PatProp {
                            key: PropKey::Name(PROTO),
                            value: self.expr_to_assignment_element(*value)?,
                        }),
                        Prop::Spread(expr) => {
                            if i + 1 != n {
                                return self.error("rest element must be last", span.start);
                            }
                            let target = self.expr_to_assignment_target(*expr, false)?;
                            rest = Some(self.alloc(target));
                        }
                        Prop::Method(..) => {
                            return self.error("invalid destructuring target", span.start);
                        }
                    }
                }
                Ok(Pattern::Object {
                    props: self.slice(out),
                    rest,
                    span,
                })
            }
            Expr::Assign { .. } if destructure => {
                self.error("invalid assignment target", span.start)
            }
            _ => self.error("invalid assignment target", span.start),
        }
    }

    /// `(target)` as a simple assignment target.
    fn paren_assignment_target(
        &mut self,
        inner: Expr<'a>,
        span: crate::lexer::Span,
    ) -> Result<Pattern<'a>, SyntaxError> {
        match inner.unparen() {
            Expr::Ident(..)
            | Expr::Member {
                optional: false, ..
            }
            | Expr::SuperMember(..) => {
                let mut e = inner;
                while let Expr::Paren(i, _) = e {
                    e = *i;
                }
                // A parenthesized name is not an IdentifierRef for NamedEvaluation: its span
                // starts at the `(`, which tells the compiler not to infer a function name.
                match self.expr_to_assignment_target(e, false)? {
                    Pattern::Ident(name, s) => Ok(Pattern::Ident(
                        name,
                        crate::lexer::Span {
                            start: span.start,
                            end: s.end,
                        },
                    )),
                    p => Ok(p),
                }
            }
            _ => self.error("invalid assignment target", span.start),
        }
    }

    fn expr_to_assignment_element(&mut self, expr: Expr<'a>) -> Result<Pattern<'a>, SyntaxError> {
        crate::stack::check(self.start())?;
        match expr {
            Expr::Assign {
                op: AssignOp::Assign,
                target,
                value,
                ..
            } => Ok(Pattern::Assign(target, value)),
            e => self.expr_to_assignment_target(e, true),
        }
    }

    /// Converts a cover expression to a binding pattern (arrow parameters).
    pub fn expr_to_binding_pattern(&mut self, expr: Expr<'a>) -> Result<Pattern<'a>, SyntaxError> {
        let span = expr.span();
        let pattern = match expr {
            Expr::Ident(name, span) => Pattern::Ident(name, span),
            Expr::Assign {
                op: AssignOp::Assign,
                target,
                value,
                ..
            } => {
                let inner = self.pattern_to_binding(*target)?;
                Pattern::Assign(self.alloc(inner), value)
            }
            e @ (Expr::Array(..) | Expr::Object(..)) => {
                let p = self.expr_to_assignment_target(e, true)?;
                self.pattern_to_binding(p)?
            }
            _ => return self.error("invalid binding pattern", span.start),
        };
        Ok(pattern)
    }

    /// Validates that an assignment pattern is also a valid binding pattern.
    fn pattern_to_binding(&mut self, p: Pattern<'a>) -> Result<Pattern<'a>, SyntaxError> {
        crate::stack::check(self.start())?;
        Ok(match p {
            Pattern::Ident(..) => p,
            Pattern::Expr(e) => return self.error("invalid binding pattern", e.span().start),
            Pattern::Assign(t, v) => Pattern::Assign(
                {
                    let v = self.pattern_to_binding(*t)?;
                    self.alloc(v)
                },
                v,
            ),
            Pattern::Array { elems, rest, span } => {
                let mut out = self.take_vec();
                for e in elems {
                    out.push(match e {
                        Some(e) => Some(self.pattern_to_binding(*e)?),
                        None => None,
                    });
                }
                let rest = match rest {
                    Some(r) => Some({
                        let v = self.pattern_to_binding(*r)?;
                        self.alloc(v)
                    }),
                    None => None,
                };
                Pattern::Array {
                    elems: self.slice(out),
                    rest,
                    span,
                }
            }
            Pattern::Object { props, rest, span } => {
                let mut out = self.take_vec();
                for p in props {
                    out.push(PatProp {
                        key: p.key,
                        value: self.pattern_to_binding(p.value)?,
                    });
                }
                let rest = match rest {
                    Some(r) => {
                        let r = self.pattern_to_binding(*r)?;
                        if !r.is_ident() {
                            return self.error("invalid rest binding", span.start);
                        }
                        Some(self.alloc(r))
                    }
                    None => None,
                };
                Pattern::Object {
                    props: self.slice(out),
                    rest,
                    span,
                }
            }
        })
    }

    fn parse_yield(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        if self.ctx.in_params {
            return self.error("`yield` in formal parameters", start);
        }
        self.advance()?;
        self.yield_await_pos.get_or_insert(start);
        let mut delegate = false;
        let arg = if self.tok.newline_before {
            None
        } else if self.eat(Punct::Star)? {
            delegate = true;
            Some({
                let v = self.parse_assignment()?;
                self.alloc(v)
            })
        } else if self.is(Punct::RParen)
            || self.is(Punct::RBracket)
            || self.is(Punct::RBrace)
            || self.is(Punct::Comma)
            || self.is(Punct::Semicolon)
            || self.is(Punct::Colon)
            || self.is_kw("in")
            || self.is_kw("of")
            || self.is(Punct::Question)
            || matches!(self.tok.kind, TokenKind::Eof)
            || (matches!(self.tok.kind, TokenKind::Template(ref t) if !self.is_template_head(t)))
        {
            None
        } else {
            Some({
                let v = self.parse_assignment()?;
                self.alloc(v)
            })
        };
        Ok(Expr::Yield {
            arg,
            delegate,
            span: self.span_from(start),
        })
    }

    fn is_template_head(&self, _t: &crate::lexer::TemplatePart) -> bool {
        // A template token here always begins a new template (`yield `x``).
        self.source().as_bytes().get(self.tok.span.start as usize) == Some(&b'`')
    }

    fn parse_conditional(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        let test = self.parse_binary(0)?;
        if !self.is(Punct::Question) {
            return Ok(test);
        }
        if let Some(at) = self.cover_init_error {
            return self.error("invalid shorthand property initializer", at);
        }
        self.advance()?;
        let saved = self.ctx.no_in;
        self.ctx.no_in = false;
        let cons = self.parse_assignment();
        self.ctx.no_in = saved;
        let cons = cons?;
        self.expect(Punct::Colon)?;
        let alt = self.parse_assignment()?;
        Ok(Expr::Cond(
            self.alloc(test),
            self.alloc(cons),
            self.alloc(alt),
            self.span_from(start),
        ))
    }

    fn binary_at(&self) -> Option<(u8, Op)> {
        match &self.tok.kind {
            TokenKind::Punct(p) => binary_op(*p, self.ctx.no_in, false, false),
            TokenKind::Identifier {
                name,
                escaped: false,
            } if &**name == "in" => binary_op(Punct::Comma, self.ctx.no_in, true, false),
            TokenKind::Identifier {
                name,
                escaped: false,
            } if &**name == "instanceof" => binary_op(Punct::Comma, self.ctx.no_in, false, true),
            _ => None,
        }
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        crate::stack::check(start)?;
        let mut left = if let TokenKind::PrivateName(name) = &self.tok.kind {
            // `#x in obj`
            let name: Name<'a> = self.name_str(name);
            let at = self.start();
            self.advance()?;
            if !self.is_kw("in") || self.ctx.no_in || min_prec >= 8 {
                return self.error("unexpected private name", at);
            }
            self.reference_private(&name, at)?;
            self.advance()?;
            let right = self.parse_binary(8)?;
            Expr::PrivateIn(name, self.alloc(right), self.span_from(start))
        } else {
            self.parse_unary()?
        };
        while let Some((prec, op)) = self.binary_at() {
            if prec <= min_prec {
                break;
            }
            if prec == 12 && matches!(left, Expr::Unary(..) | Expr::Await(..)) {
                // The base of `**` must not be a unary expression.
                return self.error("unary operator before `**`", left.span().start);
            }
            if let Some(at) = self.cover_init_error {
                return self.error("invalid shorthand property initializer", at);
            }
            self.advance()?;
            let right = self.parse_binary(if prec == 12 { 11 } else { prec })?;
            left = match op {
                Op::Bin(b) => Expr::Binary(
                    b,
                    self.alloc(left),
                    self.alloc(right),
                    self.span_from(start),
                ),
                Op::Log(l) => {
                    let mixes = |e: &Expr<'a>, want_nullish: bool| match e {
                        Expr::Logical(LogicalOp::Nullish, ..) => !want_nullish,
                        Expr::Logical(..) => want_nullish,
                        _ => false,
                    };
                    let nullish = l == LogicalOp::Nullish;
                    if mixes(&left, nullish) || mixes(&right, nullish) {
                        return self.error(
                            "cannot mix `??` with `&&` or `||` without parentheses",
                            start,
                        );
                    }
                    Expr::Logical(
                        l,
                        self.alloc(left),
                        self.alloc(right),
                        self.span_from(start),
                    )
                }
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        crate::stack::check(start)?;
        let op = match &self.tok.kind {
            TokenKind::Punct(Punct::Bang) => Some(UnaryOp::Not),
            TokenKind::Punct(Punct::Tilde) => Some(UnaryOp::BitNot),
            TokenKind::Punct(Punct::Plus) => Some(UnaryOp::Plus),
            TokenKind::Punct(Punct::Minus) => Some(UnaryOp::Minus),
            TokenKind::Identifier {
                name,
                escaped: false,
            } => match name.as_ref() {
                "typeof" => Some(UnaryOp::Typeof),
                "void" => Some(UnaryOp::Void),
                "delete" => Some(UnaryOp::Delete),
                _ => None,
            },
            _ => None,
        };
        if let Some(op) = op {
            self.advance()?;
            let arg = self.parse_unary()?;
            if op == UnaryOp::Delete {
                if self.ctx.strict && matches!(arg.unparen(), Expr::Ident(..)) {
                    return self.error("delete of an unqualified identifier in strict mode", start);
                }
                if matches!(
                    arg.unparen(),
                    Expr::Member {
                        prop: MemberProp::Private(_),
                        ..
                    }
                ) || is_private_chain(&arg)
                {
                    return self.error("private fields cannot be deleted", start);
                }
            }
            return Ok(Expr::Unary(op, self.alloc(arg), self.span_from(start)));
        }
        if self.is(Punct::PlusPlus) || self.is(Punct::MinusMinus) {
            let increment = self.is(Punct::PlusPlus);
            self.advance()?;
            let at = self.start();
            let arg = self.parse_unary()?;
            self.check_simple_target(&arg, at)?;
            return Ok(Expr::Update {
                increment,
                prefix: true,
                target: self.alloc(arg),
                span: self.span_from(start),
            });
        }
        if self.is_kw("await") && self.ctx.await_kw {
            if self.ctx.in_params {
                return self.error("`await` in formal parameters", start);
            }
            self.advance()?;
            self.yield_await_pos.get_or_insert(start);
            if self.ctx.module && !self.ctx.in_function {
                self.has_top_level_await = true;
            }
            let arg = self.parse_unary()?;
            return Ok(Expr::Await(self.alloc(arg), self.span_from(start)));
        }
        if self.ctx.await_kw && self.is_name("await") {
            return self.error("escaped `await`", start);
        }
        let expr = self.parse_lhs()?;
        if (self.is(Punct::PlusPlus) || self.is(Punct::MinusMinus)) && !self.tok.newline_before {
            self.check_simple_target(&expr, start)?;
            let increment = self.is(Punct::PlusPlus);
            self.advance()?;
            return Ok(Expr::Update {
                increment,
                prefix: false,
                target: self.alloc(expr),
                span: self.span_from(start),
            });
        }
        Ok(expr)
    }

    fn check_simple_target(&self, e: &Expr<'a>, at: u32) -> Result<(), SyntaxError> {
        match e.unparen() {
            Expr::Ident(name, _) => {
                if self.ctx.strict && (&**name == "eval" || &**name == "arguments") {
                    return self.error("invalid update target in strict mode", at);
                }
                Ok(())
            }
            Expr::Member {
                optional: false, ..
            }
            | Expr::SuperMember(..) => Ok(()),
            _ => self.error("invalid update target", at),
        }
    }

    /// `LeftHandSideExpression`: member, call, `new`, optional chains.
    #[allow(clippy::too_many_lines)] // One arm per grammar production reads best as a single dispatch.
    pub fn parse_lhs(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        let mut expr = if self.is_kw("new") {
            self.parse_new()?
        } else if self.is_kw("super") {
            self.parse_super()?
        } else if self.is_kw("import") {
            self.parse_import_expr()?
        } else {
            self.parse_primary()?
        };
        let async_call_candidate = matches!(&expr, Expr::Ident(n, s) if &**n == "async"
            && !self.tok.newline_before && s.end - s.start == 5);
        let mut in_chain = false;
        loop {
            if let Some(at) = self.cover_init_error
                && (self.is(Punct::Dot)
                    || self.is(Punct::QuestionDot)
                    || self.is(Punct::LBracket)
                    || self.is(Punct::LParen)
                    || matches!(self.tok.kind, TokenKind::Template(_)))
            {
                return self.error("invalid shorthand property initializer", at);
            }
            if self.is(Punct::Dot) {
                self.advance()?;
                let prop = self.parse_member_name()?;
                expr = Expr::Member {
                    object: self.alloc(expr),
                    prop,
                    optional: false,
                    span: self.span_from(start),
                };
            } else if self.is(Punct::QuestionDot) {
                self.advance()?;
                in_chain = true;
                if self.is(Punct::LParen) {
                    let args = self.parse_arguments()?;
                    expr = Expr::Call {
                        callee: self.alloc(expr),
                        args: self.slice(args),
                        optional: true,
                        span: self.span_from(start),
                    };
                } else if self.eat(Punct::LBracket)? {
                    let saved = self.ctx.no_in;
                    self.ctx.no_in = false;
                    let prop = self.parse_expression();
                    self.ctx.no_in = saved;
                    let prop = prop?;
                    self.expect(Punct::RBracket)?;
                    expr = Expr::Member {
                        object: self.alloc(expr),
                        prop: MemberProp::Computed(self.alloc(prop)),
                        optional: true,
                        span: self.span_from(start),
                    };
                } else if matches!(self.tok.kind, TokenKind::Template(_)) {
                    return self.error("tagged template in optional chain", self.start());
                } else {
                    let prop = self.parse_member_name()?;
                    expr = Expr::Member {
                        object: self.alloc(expr),
                        prop,
                        optional: true,
                        span: self.span_from(start),
                    };
                }
            } else if self.is(Punct::LBracket) {
                self.advance()?;
                let saved = self.ctx.no_in;
                self.ctx.no_in = false;
                let prop = self.parse_expression();
                self.ctx.no_in = saved;
                let prop = prop?;
                self.expect(Punct::RBracket)?;
                expr = Expr::Member {
                    object: self.alloc(expr),
                    prop: MemberProp::Computed(self.alloc(prop)),
                    optional: false,
                    span: self.span_from(start),
                };
            } else if self.is(Punct::LParen) {
                let is_async_cover = async_call_candidate && matches!(&expr, Expr::Ident(..));
                let saved_await = self.await_ident_pos.take();
                let saved_yield = self.yield_await_pos.take();
                let saved_cover = self.cover_init_error.take();
                self.eager_args = matches!(expr.unparen(), Expr::Function(_)).then_some(start);
                let args = self.parse_arguments_deferred(is_async_cover)?;
                if is_async_cover && self.is(Punct::Arrow) {
                    self.async_arrow_cover = Some(start);
                } else {
                    if let Some(at) = self.cover_init_error {
                        return self.error("invalid shorthand property initializer", at);
                    }
                    self.cover_init_error = saved_cover;
                    if let Some(p) = saved_await {
                        self.await_ident_pos.get_or_insert(p);
                    }
                }
                if let Some(p) = saved_yield {
                    self.yield_await_pos = Some(p);
                }
                expr = Expr::Call {
                    callee: self.alloc(expr),
                    args: self.slice(args),
                    optional: false,
                    span: self.span_from(start),
                };
                if is_async_cover && self.is(Punct::Arrow) {
                    return Ok(expr);
                }
            } else if let TokenKind::Template(_) = &self.tok.kind {
                if in_chain {
                    return self.error("tagged template in optional chain", self.start());
                }
                let (strings, exprs) = self.parse_template(true)?;
                expr = Expr::TaggedTemplate {
                    tag: self.alloc(expr),
                    strings,
                    exprs: self.slice(exprs),
                    span: self.span_from(start),
                };
            } else {
                break;
            }
        }
        if in_chain {
            expr = Expr::OptionalChain(self.alloc(expr), self.span_from(start));
        }
        Ok(expr)
    }

    fn parse_member_name(&mut self) -> Result<MemberProp<'a>, SyntaxError> {
        match &self.tok.kind {
            TokenKind::Identifier { name, .. } => {
                let n: Name<'a> = *name;
                self.advance()?;
                Ok(MemberProp::Name(n))
            }
            TokenKind::PrivateName(name) => {
                let n: Name<'a> = self.name_str(name);
                let at = self.start();
                self.reference_private(&n, at)?;
                self.advance()?;
                Ok(MemberProp::Private(n))
            }
            _ => self.unexpected(),
        }
    }

    pub fn parse_arguments(&mut self) -> Result<Vec<ExprOrSpread<'a>>, SyntaxError> {
        self.parse_arguments_deferred(false)
    }

    fn parse_arguments_deferred(
        &mut self,
        defer: bool,
    ) -> Result<Vec<ExprOrSpread<'a>>, SyntaxError> {
        self.expect(Punct::LParen)?;
        let saved = self.ctx.no_in;
        self.ctx.no_in = false;
        let eager = self.eager_args.take().is_some();
        let result = (|| {
            let mut args = self.take_vec();
            while !self.eat(Punct::RParen)? {
                let spread = self.eat(Punct::Ellipsis)?;
                self.defer_cover = defer;
                self.eager_fn = (eager && !spread).then(|| self.start());
                let expr = self.parse_assignment()?;
                self.eager_fn = None;
                self.grown(&args);
                args.push(ExprOrSpread { expr, spread });
                if !self.eat(Punct::Comma)? {
                    self.expect(Punct::RParen)?;
                    break;
                }
            }
            Ok(args)
        })();
        self.ctx.no_in = saved;
        result
    }

    fn parse_new(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        crate::stack::check(start)?;
        self.advance()?;
        if self.is(Punct::Dot) {
            self.advance()?;
            if !self.is_kw("target") {
                return self.unexpected();
            }
            if !self.ctx.new_target {
                return self.error("`new.target` outside of a function", start);
            }
            self.ref_log.push(super::Logged::new(
                start,
                crate::compiler::analysis::NEW_TARGET,
            ));
            self.advance()?;
            return Ok(Expr::NewTarget(self.span_from(start)));
        }
        let callee_start = self.start();
        let mut callee = if self.is_kw("new") {
            self.parse_new()?
        } else if self.is_kw("super") {
            self.parse_super()?
        } else if self.is_kw("import") {
            let next = self.peek()?;
            if next.is(Punct::LParen) {
                return self.error("cannot use `new` with `import()`", start);
            }
            self.parse_import_expr()?
        } else {
            self.parse_primary()?
        };
        // Member accesses bind tighter than `new`.
        loop {
            if self.is(Punct::Dot) {
                self.advance()?;
                let prop = self.parse_member_name()?;
                callee = Expr::Member {
                    object: self.alloc(callee),
                    prop,
                    optional: false,
                    span: self.span_from(callee_start),
                };
            } else if self.is(Punct::LBracket) {
                self.advance()?;
                let prop = self.parse_expression()?;
                self.expect(Punct::RBracket)?;
                callee = Expr::Member {
                    object: self.alloc(callee),
                    prop: MemberProp::Computed(self.alloc(prop)),
                    optional: false,
                    span: self.span_from(callee_start),
                };
            } else if let TokenKind::Template(_) = &self.tok.kind {
                let (strings, exprs) = self.parse_template(true)?;
                callee = Expr::TaggedTemplate {
                    tag: self.alloc(callee),
                    strings,
                    exprs: self.slice(exprs),
                    span: self.span_from(callee_start),
                };
            } else if self.is(Punct::QuestionDot) {
                return self.error("optional chain in `new` expression", self.start());
            } else {
                break;
            }
        }
        let args = if self.is(Punct::LParen) {
            self.parse_arguments()?
        } else {
            Vec::new()
        };
        Ok(Expr::New {
            callee: self.alloc(callee),
            args: self.slice(args),
            span: self.span_from(start),
        })
    }

    fn parse_super(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        if self.is(Punct::LParen) {
            if !self.ctx.super_call {
                return self.error(
                    "`super()` is only valid in derived class constructors",
                    start,
                );
            }
            {
                use crate::compiler::analysis::{CALLEE, NEW_TARGET, THIS};
                self.ref_log
                    .extend([THIS, NEW_TARGET, CALLEE].map(|n| super::Logged::new(start, n)));
            }
            let args = self.parse_arguments()?;
            return Ok(Expr::SuperCall(self.slice(args), self.span_from(start)));
        }
        if !self.ctx.super_prop {
            return self.error("`super` is only valid in methods", start);
        }
        {
            use crate::compiler::analysis::{HOME, THIS};
            self.ref_log
                .extend([HOME, THIS].map(|n| super::Logged::new(start, n)));
        }
        if self.eat(Punct::Dot)? {
            let TokenKind::Identifier { name, .. } = &self.tok.kind else {
                return self.unexpected();
            };
            let n: Name<'a> = *name;
            self.advance()?;
            return Ok(Expr::SuperMember(
                MemberProp::Name(n),
                self.span_from(start),
            ));
        }
        if self.eat(Punct::LBracket)? {
            let prop = self.parse_expression()?;
            self.expect(Punct::RBracket)?;
            return Ok(Expr::SuperMember(
                MemberProp::Computed(self.alloc(prop)),
                self.span_from(start),
            ));
        }
        self.unexpected()
    }

    fn parse_import_expr(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        if matches!(self.tok.kind, TokenKind::Identifier { escaped: true, .. }) {
            return self.error("escaped `import`", start);
        }
        self.advance()?;
        if self.eat(Punct::Dot)? {
            if !self.is_kw("meta") {
                return self.unexpected();
            }
            if !self.ctx.module {
                return self.error("`import.meta` outside of a module", start);
            }
            self.advance()?;
            return Ok(Expr::ImportMeta(self.span_from(start)));
        }
        self.expect(Punct::LParen)?;
        let saved = self.ctx.no_in;
        self.ctx.no_in = false;
        let result = (|| {
            let source = self.parse_assignment()?;
            let mut options = None;
            if self.eat(Punct::Comma)? && !self.is(Punct::RParen) {
                options = Some({
                    let v = self.parse_assignment()?;
                    self.alloc(v)
                });
                self.eat(Punct::Comma)?;
            }
            self.expect(Punct::RParen)?;
            Ok((source, options))
        })();
        self.ctx.no_in = saved;
        let (source, options) = result?;
        Ok(Expr::ImportCall(
            self.alloc(source),
            options,
            self.span_from(start),
        ))
    }

    #[allow(clippy::too_many_lines)] // One arm per grammar production reads best as a single dispatch.
    fn parse_primary(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        let span = self.tok.span;
        match &self.tok.kind {
            TokenKind::Number {
                value,
                legacy_octal,
            } => {
                if *legacy_octal && self.ctx.strict {
                    return self.error("legacy octal literal in strict mode", start);
                }
                let v = *value;
                self.advance()?;
                Ok(Expr::Number(v, span))
            }
            TokenKind::BigInt { radix, digits } => {
                let decimal = bigint_to_decimal(digits, *radix);
                self.advance()?;
                Ok(Expr::BigInt(self.name_str(&decimal), span))
            }
            TokenKind::String {
                value,
                octal_escape,
            } => {
                if let Some(at) = octal_escape
                    && self.ctx.strict
                {
                    return self.error("octal escape in strict mode", *at);
                }
                let v: Str16 = value;
                self.advance()?;
                Ok(Expr::String(v, span))
            }
            TokenKind::Template(_) => {
                let (strings, exprs) = self.parse_template(false)?;
                Ok(Expr::Template {
                    strings,
                    exprs: self.slice(exprs),
                    span: self.span_from(start),
                })
            }
            TokenKind::Punct(Punct::Slash | Punct::SlashEq) => {
                let t = self.lx.rescan_regexp(start, self.tok.newline_before)?;
                self.tok = t;
                let TokenKind::RegExp { body, flags } = &self.tok.kind else {
                    return self.unexpected();
                };
                // The body and flags are slices of the source.
                let (pattern, flags): (Name<'a>, Name<'a>) = (Name(body), Name(flags));
                // A lazily compiled function's body was checked by its first parse.
                if self.reparse_offset.is_none()
                    && let Err(msg) = crate::regexp::validate(&pattern, &flags)
                {
                    return self.error(format!("invalid regular expression: {msg}"), start);
                }
                self.advance()?;
                Ok(Expr::RegExp {
                    pattern,
                    flags,
                    span: self.span_from(start),
                })
            }
            TokenKind::Punct(Punct::LParen) => self.parse_paren(),
            TokenKind::Punct(Punct::LBracket) => self.parse_array_literal(),
            TokenKind::Punct(Punct::LBrace) => self.parse_object_literal(),
            TokenKind::Identifier { name, escaped } => {
                let name_s = *name;
                let escaped = *escaped;
                if !escaped {
                    match name_s.as_ref() {
                        "this" => {
                            self.ref_log.push(super::Logged::new(
                                span.start,
                                crate::compiler::analysis::THIS,
                            ));
                            self.advance()?;
                            return Ok(Expr::This(span));
                        }
                        "null" => {
                            self.advance()?;
                            return Ok(Expr::Null(span));
                        }
                        "true" | "false" => {
                            self.advance()?;
                            return Ok(Expr::Bool(&*name_s == "true", span));
                        }
                        "function" => return self.parse_function_expression(false),
                        "class" => return self.parse_class_expression(),
                        "async" => {
                            let next = self.peek()?;
                            if next.is_keyword("function") && !next.newline_before {
                                return self.parse_function_expression(true);
                            }
                        }
                        "let" if self.ctx.strict => {
                            return self.error("`let` is reserved in strict mode", start);
                        }
                        _ => {}
                    }
                } else if matches!(
                    name_s.as_ref(),
                    "this" | "null" | "true" | "false" | "function" | "class"
                ) || (self.is_reserved_word(&name_s)
                    && &*name_s != "yield"
                    && &*name_s != "await")
                {
                    return self.error("keyword must not contain escapes", start);
                }
                self.check_identifier(name_s.0, start, false)?;
                self.advance()?;
                if &*name_s == "eval"
                    && self.is(Punct::LParen)
                    && let Some(f) = self.fn_flags.last_mut()
                {
                    f.has_direct_eval = true;
                    self.direct_evals.push(span.start);
                }
                Ok(Expr::Ident(name_s, span))
            }
            _ => self.unexpected(),
        }
    }

    fn parse_paren(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let saved = self.ctx.no_in;
        self.ctx.no_in = false;
        let result = (|| {
            let mut items: Vec<ExprOrSpread<'a>> = self.take_vec();
            let mut arrow_only = self.is(Punct::RParen);
            if arrow_only {
                self.advance()?;
            } else {
                loop {
                    if self.eat(Punct::Ellipsis)? {
                        let target_start = self.start();
                        let target = self.parse_binding_target()?;
                        let expr = pattern_to_expr(self.arena, target, target_start);
                        self.grown(&items);
                        items.push(ExprOrSpread { expr, spread: true });
                        arrow_only = true;
                        self.expect(Punct::RParen)?;
                        break;
                    }
                    self.defer_cover = true;
                    let e = self.parse_assignment()?;
                    self.grown(&items);
                    items.push(ExprOrSpread {
                        expr: e,
                        spread: false,
                    });
                    if self.eat(Punct::Comma)? {
                        if self.eat(Punct::RParen)? {
                            arrow_only = true;
                            break;
                        }
                        continue;
                    }
                    self.expect(Punct::RParen)?;
                    break;
                }
            }
            Ok((items, arrow_only))
        })();
        self.ctx.no_in = saved;
        let (mut items, arrow_only) = result?;
        let span = self.span_from(start);
        if arrow_only {
            if !self.is(Punct::Arrow) {
                return self.unexpected();
            }
            self.arrow_cover = Some(ArrowCover { start, items });
            return Ok(Expr::Paren(self.alloc(Expr::Seq(&[], span)), span));
        }
        let inner = if items.len() == 1 {
            let e = items.pop().map_or(Expr::Null(span), |i| i.expr);
            self.give_back(items);
            e
        } else {
            let s = Span::new(start + 1, self.prev_end.saturating_sub(1));
            let mut exprs: Vec<Expr<'a>> = self.take_vec();
            exprs.extend(items.iter().map(|i| i.expr));
            self.give_back(items);
            Expr::Seq(self.slice(exprs), s)
        };
        if !self.is(Punct::Arrow)
            && let Some(at) = self.cover_init_error
        {
            return self.error("invalid shorthand property initializer", at);
        }
        Ok(Expr::Paren(self.alloc(inner), span))
    }

    fn parse_array_literal(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let mut elems = self.take_vec();
        let saved = self.ctx.no_in;
        self.ctx.no_in = false;
        let mut trailing_after_spread = false;
        let result = (|| {
            loop {
                if self.eat(Punct::RBracket)? {
                    break;
                }
                if self.eat(Punct::Comma)? {
                    self.grown(&elems);
                    elems.push(None);
                    continue;
                }
                let spread = self.eat(Punct::Ellipsis)?;
                self.defer_cover = true;
                let expr = self.parse_assignment()?;
                self.grown(&elems);
                elems.push(Some(ExprOrSpread { expr, spread }));
                if self.eat(Punct::Comma)? {
                    if spread {
                        trailing_after_spread = true;
                    }
                    continue;
                }
                self.expect(Punct::RBracket)?;
                trailing_after_spread = false;
                break;
            }
            Ok(())
        })();
        self.ctx.no_in = saved;
        result?;
        if trailing_after_spread
            && matches!(elems.last(), Some(Some(ExprOrSpread { spread: true, .. })))
        {
            self.array_trailing_comma.push(start);
        }
        Ok(Expr::Array(self.slice(elems), self.span_from(start)))
    }

    /// Parses a property key. Returns the key and, for identifier keys, the identifier name.
    pub fn parse_property_key(
        &mut self,
    ) -> Result<(PropKey<'a>, Option<(Name<'a>, bool)>), SyntaxError> {
        let start = self.start();
        Ok(match &self.tok.kind {
            TokenKind::Identifier { name, escaped } => {
                let n: Name<'a> = *name;
                let escaped = *escaped;
                self.advance()?;
                (PropKey::Name(str16(self.arena, &n)), Some((n, escaped)))
            }
            TokenKind::String {
                value,
                octal_escape,
            } => {
                if let Some(at) = octal_escape
                    && self.ctx.strict
                {
                    return self.error("octal escape in strict mode", *at);
                }
                let v: Str16 = value;
                self.advance()?;
                (PropKey::Name(v), None)
            }
            TokenKind::Number {
                value,
                legacy_octal,
            } => {
                if *legacy_octal && self.ctx.strict {
                    return self.error("legacy octal literal in strict mode", start);
                }
                let v = *value;
                self.advance()?;
                (PropKey::Number(v), None)
            }
            TokenKind::BigInt { radix, digits } => {
                let d = bigint_to_decimal(digits, *radix);
                self.advance()?;
                (PropKey::BigInt(self.name_str(&d)), None)
            }
            TokenKind::Punct(Punct::LBracket) => {
                self.advance()?;
                let saved = self.ctx.no_in;
                self.ctx.no_in = false;
                let e = self.parse_assignment();
                self.ctx.no_in = saved;
                let e = e?;
                self.expect(Punct::RBracket)?;
                (PropKey::Computed(self.alloc(e)), None)
            }
            TokenKind::PrivateName(n) => {
                let n: Name<'a> = self.name_str(n);
                let at = self.start();
                self.log_private(&n, at);
                self.advance()?;
                (PropKey::Private(n), None)
            }
            _ => return self.unexpected(),
        })
    }

    fn parse_object_literal(&mut self) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let mut props = self.take_vec();
        let mut has_proto = false;
        let saved = self.ctx.no_in;
        self.ctx.no_in = false;
        let result = (|| {
            while !self.eat(Punct::RBrace)? {
                if self.eat(Punct::Ellipsis)? {
                    self.defer_cover = true;
                    self.grown(&props);
                    props.push(Prop::Spread(self.parse_assignment()?));
                } else {
                    let prop_start = self.start();
                    let prop = self.parse_object_property()?;
                    if let Prop::Proto(_) = prop {
                        if has_proto {
                            self.cover_init_error.get_or_insert(prop_start);
                        }
                        has_proto = true;
                    }
                    self.grown(&props);
                    props.push(prop);
                }
                if !self.eat(Punct::Comma)? {
                    self.expect(Punct::RBrace)?;
                    break;
                }
            }
            Ok(())
        })();
        self.ctx.no_in = saved;
        result?;
        Ok(Expr::Object(self.slice(props), self.span_from(start)))
    }

    fn parse_object_property(&mut self) -> Result<Prop<'a>, SyntaxError> {
        let start = self.start();
        let mut is_async = false;
        let mut is_generator = false;
        let mut accessor: Option<bool> = None; // Some(true) = getter
        if self.is_kw("async") {
            let next = self.peek()?;
            if !next.newline_before
                && !next.is(Punct::Comma)
                && !next.is(Punct::Colon)
                && !next.is(Punct::LParen)
                && !next.is(Punct::RBrace)
                && !next.is(Punct::Eq)
            {
                self.advance()?;
                is_async = true;
            }
        }
        if self.is(Punct::Star) {
            self.advance()?;
            is_generator = true;
        }
        if !is_async && !is_generator && (self.is_kw("get") || self.is_kw("set")) {
            let next = self.peek()?;
            if !next.is(Punct::Comma)
                && !next.is(Punct::Colon)
                && !next.is(Punct::LParen)
                && !next.is(Punct::RBrace)
                && !next.is(Punct::Eq)
            {
                accessor = Some(self.is_kw("get"));
                self.advance()?;
            }
        }
        let key_start = self.start();
        let (key, ident) = self.parse_property_key()?;
        if matches!(key, PropKey::Private(_)) {
            return self.error("private name in object literal", key_start);
        }
        if self.is(Punct::LParen) || is_async || is_generator || accessor.is_some() {
            let kind = match accessor {
                Some(true) => crate::ast::FunctionKind::Getter,
                Some(false) => crate::ast::FunctionKind::Setter,
                None => crate::ast::FunctionKind::Method,
            };
            let f = self.parse_method(start, kind, is_async, is_generator, false)?;
            return Ok(Prop::Method(key, f));
        }
        if self.eat(Punct::Colon)? {
            self.defer_cover = true;
            let value = self.parse_assignment()?;
            if let PropKey::Name(n) = &key
                && **n == *PROTO
            {
                return Ok(Prop::Proto(value));
            }
            return Ok(Prop::KeyValue(key, value));
        }
        // Shorthand: `{ a }` or cover `{ a = 1 }`.
        let Some((name, escaped)) = ident else {
            return self.unexpected();
        };
        let _ = escaped;
        if self.is_reserved_word(&name) && &*name != "yield" && &*name != "await" {
            return self.error(format!("unexpected reserved word `{name}`"), key_start);
        }
        self.check_identifier(name.0, key_start, false)?;
        let span = self.span_from(key_start);
        let ident_expr = Expr::Ident(name, span);
        if self.is(Punct::Eq) {
            let at = self.start();
            self.cover_init_error.get_or_insert(at);
            self.advance()?;
            let value = self.parse_assignment()?;
            return Ok(Prop::KeyValue(
                key,
                Expr::Assign {
                    op: AssignOp::Assign,
                    target: self.alloc(Pattern::Ident(name, span)),
                    value: self.alloc(value),
                    span: self.span_from(key_start),
                },
            ));
        }
        Ok(Prop::KeyValue(key, ident_expr))
    }

    /// Parses a template starting at the current template token.
    fn parse_template(
        &mut self,
        tagged: bool,
    ) -> Result<(&'a TemplateStrings<'a>, Vec<Expr<'a>>), SyntaxError> {
        let mut cooked = self.take_vec();
        let mut raw = self.take_vec();
        let mut exprs = self.take_vec();
        loop {
            let TokenKind::Template(part) = &self.tok.kind else {
                return self.unexpected();
            };
            if !tagged && let Some(at) = part.invalid_escape {
                return self.error("invalid escape in template", at);
            }
            cooked.push(part.cooked);
            raw.push(part.raw);
            let tail = part.tail;
            if tail {
                self.advance()?;
                break;
            }
            self.advance()?;
            let saved = self.ctx.no_in;
            self.ctx.no_in = false;
            let e = self.parse_expression();
            self.ctx.no_in = saved;
            exprs.push(e?);
            if !self.is(Punct::RBrace) {
                return self.unexpected();
            }
            let t = self.lx.rescan_template_continuation(self.tok.span.start)?;
            self.tok = t;
        }
        Ok((
            {
                let v = TemplateStrings {
                    cooked: self.slice(cooked),
                    raw: self.slice(raw),
                };
                self.alloc(v)
            },
            exprs,
        ))
    }

    /// `BindingIdentifier`, `BindingPattern`.
    pub fn parse_binding_target(&mut self) -> Result<Pattern<'a>, SyntaxError> {
        let start = self.start();
        crate::stack::check(start)?;
        if self.eat(Punct::LBracket)? {
            let mut elems = self.take_vec();
            let mut rest = None;
            loop {
                if self.eat(Punct::RBracket)? {
                    break;
                }
                if self.eat(Punct::Comma)? {
                    elems.push(None);
                    continue;
                }
                if self.eat(Punct::Ellipsis)? {
                    rest = Some({
                        let v = self.parse_binding_target()?;
                        self.alloc(v)
                    });
                    self.expect(Punct::RBracket)?;
                    break;
                }
                elems.push(Some(self.parse_binding_element()?));
                if !self.eat(Punct::Comma)? {
                    self.expect(Punct::RBracket)?;
                    break;
                }
            }
            return Ok(Pattern::Array {
                elems: self.slice(elems),
                rest,
                span: self.span_from(start),
            });
        }
        if self.eat(Punct::LBrace)? {
            let mut props = self.take_vec();
            let mut rest = None;
            while !self.eat(Punct::RBrace)? {
                if self.eat(Punct::Ellipsis)? {
                    let (name, span) = self.binding_identifier()?;
                    rest = Some(self.alloc(Pattern::Ident(name, span)));
                    self.expect(Punct::RBrace)?;
                    break;
                }
                let key_start = self.start();
                let (key, ident) = self.parse_property_key()?;
                if matches!(key, PropKey::Private(_)) {
                    return self.unexpected();
                }
                let value = if self.eat(Punct::Colon)? {
                    self.parse_binding_element()?
                } else {
                    let Some((name, escaped)) = ident else {
                        return self.unexpected();
                    };
                    if escaped && self.is_reserved_word(&name) {
                        return self.error("keyword must not contain escapes", key_start);
                    }
                    self.check_identifier(name.0, key_start, true)?;
                    let target = Pattern::Ident(name, self.span_from(key_start));
                    if self.eat(Punct::Eq)? {
                        let v = self.parse_assignment()?;
                        Pattern::Assign(self.alloc(target), self.alloc(v))
                    } else {
                        target
                    }
                };
                props.push(PatProp { key, value });
                if !self.eat(Punct::Comma)? {
                    self.expect(Punct::RBrace)?;
                    break;
                }
            }
            return Ok(Pattern::Object {
                props: self.slice(props),
                rest,
                span: self.span_from(start),
            });
        }
        let (name, span) = self.binding_identifier()?;
        Ok(Pattern::Ident(name, span))
    }

    /// A binding target with an optional default.
    pub fn parse_binding_element(&mut self) -> Result<Pattern<'a>, SyntaxError> {
        let target = self.parse_binding_target()?;
        if self.eat(Punct::Eq)? {
            let saved = self.ctx.no_in;
            self.ctx.no_in = false;
            let v = self.parse_assignment();
            self.ctx.no_in = saved;
            return Ok(Pattern::Assign(self.alloc(target), self.alloc(v?)));
        }
        Ok(target)
    }

    /// Records a private name reference for checking at the end of the class body.
    /// Logs `#name` (at `at`) as a referenced name (see [`Parser::ref_log`]).
    pub(crate) fn log_private(&mut self, name: &Name<'a>, at: u32) {
        let src = self.lx.source();
        let i = at as usize;
        let text: &'a str = if src.as_bytes().get(i) == Some(&b'#')
            && src.get(i + 1..i + 1 + name.len()) == Some(name.0)
        {
            &src[i..=i + name.len()]
        } else {
            self.arena.alloc_str(&format!("#{name}"))
        };
        self.ref_log.push(super::Logged::new(at, text));
    }

    pub fn reference_private(&mut self, name: &Name<'a>, at: u32) -> Result<(), SyntaxError> {
        self.log_private(name, at);
        match self.private_scopes.last_mut() {
            Some(scope) => {
                scope.referenced.push((*name, at));
                Ok(())
            }
            None => self.error(format!("undeclared private name #{name}"), at),
        }
    }
}

const fn assign_op_at(p: &Parser<'_>) -> Option<AssignOp> {
    match &p.tok.kind {
        TokenKind::Punct(q) => assign_op(*q),
        _ => None,
    }
}

fn is_private_chain(e: &Expr<'_>) -> bool {
    match e.unparen() {
        Expr::OptionalChain(inner, _) => is_private_chain(inner),
        Expr::Member {
            prop: MemberProp::Private(_),
            ..
        } => true,
        _ => false,
    }
}

/// Re-expresses a binding pattern (from `(...rest)` in a cover) as an expression to be
/// converted back by `expr_to_binding_pattern`.
fn pattern_to_expr<'a>(arena: &'a crate::arena::Arena, p: Pattern<'a>, start: u32) -> Expr<'a> {
    match p {
        Pattern::Ident(n, s) => Expr::Ident(n, s),
        Pattern::Assign(t, v) => Expr::Assign {
            op: AssignOp::Assign,
            target: t,
            value: v,
            span: Span::new(start, start),
        },
        Pattern::Array { elems, rest, span } => {
            let mut out: Vec<Option<ExprOrSpread<'a>>> = elems
                .iter()
                .map(|e| {
                    e.map(|p| ExprOrSpread {
                        expr: pattern_to_expr(arena, p, start),
                        spread: false,
                    })
                })
                .collect();
            if let Some(r) = rest {
                out.push(Some(ExprOrSpread {
                    expr: pattern_to_expr(arena, *r, start),
                    spread: true,
                }));
            }
            Expr::Array(arena.alloc_slice(&out), span)
        }
        Pattern::Object { props, rest, span } => {
            let mut out: Vec<Prop<'a>> = props
                .iter()
                .map(|p| Prop::KeyValue(p.key, pattern_to_expr(arena, p.value, start)))
                .collect();
            if let Some(r) = rest {
                out.push(Prop::Spread(pattern_to_expr(arena, *r, start)));
            }
            Expr::Object(arena.alloc_slice(&out), span)
        }
        Pattern::Expr(e) => *e,
    }
}

/// Converts `BigInt` literal digits in any radix to decimal digits.
#[must_use]
pub fn bigint_to_decimal(digits: &str, radix: u32) -> String {
    if radix == 10 {
        let t = digits.trim_start_matches('0');
        return if t.is_empty() { "0".into() } else { t.into() };
    }
    // Base 1e9 accumulation.
    let mut limbs: Vec<u32> = vec![0];
    for c in digits.chars() {
        let mut carry = u64::from(c.to_digit(radix).unwrap_or(0));
        for l in &mut limbs {
            let v = u64::from(*l) * u64::from(radix) + carry;
            *l = u32::try_from(v % 1_000_000_000).unwrap_or(0);
            carry = v / 1_000_000_000;
        }
        while carry > 0 {
            limbs.push(u32::try_from(carry % 1_000_000_000).unwrap_or(0));
            carry /= 1_000_000_000;
        }
    }
    let mut s = String::new();
    for (i, l) in limbs.iter().rev().enumerate() {
        if i == 0 {
            s.push_str(&l.to_string());
        } else {
            let _ = write!(s, "{l:09}");
        }
    }
    s
}
