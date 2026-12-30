//! Statements, declarations and module items.

use super::{Label, Parser, ScopeKind};
use crate::ast::{
    Block, ExportDecl, ExportSpec, Expr, ForHead, ForInit, ImportDecl, ImportSpec, ModuleSource,
    Name, Pattern, Stmt, SwitchCase, VarDecl, VarKind,
};
use crate::lexer::{Punct, SyntaxError, Token, TokenKind};

impl<'a> Parser<'a> {
    /// `StatementListItem`: a statement or a declaration.
    pub fn parse_statement_list_item(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        crate::stack::check(self.start())?;
        self.in_substatement = false;
        if self.is_kw("function") || (self.is_kw("async") && self.async_function_ahead()?) {
            return self.parse_function_declaration(false, true);
        }
        if self.is_kw("class") {
            return self.parse_class_declaration(false);
        }
        if self.is_kw("const") {
            return self.parse_lexical_declaration(VarKind::Const);
        }
        if self.is_kw("let") && self.let_declaration_ahead()? {
            return self.parse_lexical_declaration(VarKind::Let);
        }
        if let Some(kind) = self.using_declaration_ahead()? {
            return self.parse_using_declaration(kind);
        }
        self.parse_statement()
    }

    /// Whether `using x` or `await using x` starts here (with no line break inside): the names
    /// are ordinary identifiers everywhere else.
    fn using_declaration_ahead(&self) -> Result<Option<VarKind>, SyntaxError> {
        let binding = |t: &Token<'a>| {
            !t.newline_before
                && matches!(&t.kind, TokenKind::Identifier { name, .. }
                    if &**name != "in" && &**name != "instanceof")
        };
        if self.is_kw("using") {
            return Ok(binding(&self.peek()?).then_some(VarKind::Using));
        }
        if self.ctx.await_kw && self.is_kw("await") {
            let mut lx = self.lx.clone();
            let using = lx.next_token()?;
            if using.is_keyword("using") && !using.newline_before && binding(&lx.next_token()?) {
                return Ok(Some(VarKind::AwaitUsing));
            }
        }
        Ok(None)
    }

    fn parse_using_declaration(&mut self, kind: VarKind) -> Result<Stmt<'a>, SyntaxError> {
        match self.scopes.last().and_then(|s| s.kind) {
            Some(ScopeKind::Script) => {
                return self.error(
                    "`using` is not allowed at the top level of a script",
                    self.start(),
                );
            }
            Some(ScopeKind::Switch) => {
                return self.error(
                    "`using` is not allowed directly in a `switch` clause",
                    self.start(),
                );
            }
            _ => {}
        }
        if kind == VarKind::AwaitUsing {
            self.start_await_using()?;
        }
        self.parse_lexical_declaration(kind)
    }

    /// Takes the `await` of an `await using`.
    fn start_await_using(&mut self) -> Result<(), SyntaxError> {
        if self.ctx.in_params {
            return self.error("`await` in parameters", self.start());
        }
        if !self.ctx.in_function {
            self.has_top_level_await = true;
        }
        self.advance()?;
        Ok(())
    }

    /// Whether `async` here starts `async function` (no line break between).
    pub fn async_function_ahead(&self) -> Result<bool, SyntaxError> {
        let next = self.peek()?;
        Ok(next.is_keyword("function") && !next.newline_before)
    }

    /// Whether `let` here starts a lexical declaration.
    fn let_declaration_ahead(&self) -> Result<bool, SyntaxError> {
        let next = self.peek()?;
        Ok(match &next.kind {
            TokenKind::Punct(Punct::LBracket | Punct::LBrace) => true,
            TokenKind::Identifier { name, .. } => &**name != "in" && &**name != "instanceof",
            _ => false,
        })
    }

    fn parse_lexical_declaration(&mut self, kind: VarKind) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let decls = self.parse_var_declarations(kind, true)?;
        self.semicolon()?;
        Ok(Stmt::Var {
            kind,
            decls: self.slice(decls),
            span: self.span_from(start),
        })
    }

    /// Parses comma-separated declarators. `require_init` enforces `const x = ...` and
    /// destructuring initializers (false inside `for-in/of` heads).
    pub fn parse_var_declarations(
        &mut self,
        kind: VarKind,
        require_init: bool,
    ) -> Result<Vec<VarDecl<'a>>, SyntaxError> {
        let mut decls = self.take_vec();
        loop {
            let start = self.start();
            let target = self.parse_declared(kind)?;
            self.declare_pattern(&target, kind)?;
            let init = if self.eat(Punct::Eq)? {
                Some(self.parse_assignment()?)
            } else {
                if require_init && (kind.is_constant() || !target.is_ident()) {
                    return self.error("missing initializer in declaration", start);
                }
                None
            };
            decls.push(VarDecl {
                target,
                init,
                span: self.span_from(start),
            });
            if !self.eat(Punct::Comma)? {
                break;
            }
        }
        Ok(decls)
    }

    /// What a declarator of this kind binds: `using` takes plain names only.
    fn parse_declared(&mut self, kind: VarKind) -> Result<Pattern<'a>, SyntaxError> {
        let start = self.start();
        let target = self.parse_binding_target()?;
        if kind.disposes() && !target.is_ident() {
            return self.error("`using` declares names, not patterns", start);
        }
        Ok(target)
    }

    /// Declares the names bound by a pattern.
    pub fn declare_pattern(
        &mut self,
        target: &Pattern<'a>,
        kind: VarKind,
    ) -> Result<(), SyntaxError> {
        let mut names = std::mem::take(&mut self.name_scratch);
        names.clear();
        target.bound_names(&mut names);
        let r = self.declare_names(&names, kind);
        self.name_scratch = names;
        r
    }

    fn declare_names(
        &mut self,
        names: &[(Name<'a>, crate::lexer::Span)],
        kind: VarKind,
    ) -> Result<(), SyntaxError> {
        let repeat = if kind == VarKind::Var {
            None
        } else {
            crate::ast::first_repeat(names)
        };
        for (i, (name, span)) in names.iter().enumerate() {
            if kind == VarKind::Var {
                self.declare_var(name, span.start)?;
            } else {
                if repeat == Some(i) {
                    return self.error(format!("duplicate binding `{name}`"), span.start);
                }
                self.declare_lexical(name, span.start)?;
            }
        }
        Ok(())
    }

    /// `Statement`.
    #[allow(clippy::too_many_lines)] // One arm per grammar production reads best as a single dispatch.
    pub fn parse_statement(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        crate::stack::check(start)?;
        if let TokenKind::Punct(p) = &self.tok.kind {
            match p {
                Punct::LBrace => return Ok(Stmt::Block(self.parse_block(true)?)),
                Punct::Semicolon => {
                    self.advance()?;
                    return Ok(Stmt::Empty(self.span_from(start)));
                }
                _ => {}
            }
        }
        if let TokenKind::Identifier {
            name,
            escaped: false,
        } = &self.tok.kind
        {
            match name.as_ref() {
                "var" => {
                    self.advance()?;
                    let decls = self.parse_var_declarations(VarKind::Var, true)?;
                    self.semicolon()?;
                    return Ok(Stmt::Var {
                        kind: VarKind::Var,
                        decls: self.slice(decls),
                        span: self.span_from(start),
                    });
                }
                "if" => return self.parse_if(),
                "for" => return self.parse_for(),
                "while" => {
                    self.advance()?;
                    self.expect(Punct::LParen)?;
                    let test = self.parse_expression()?;
                    self.expect(Punct::RParen)?;
                    let body = self.parse_loop_body()?;
                    return Ok(Stmt::While {
                        test: self.alloc(test),
                        body: self.alloc(body),
                        span: self.span_from(start),
                    });
                }
                "do" => {
                    self.advance()?;
                    let body = self.parse_loop_body()?;
                    self.expect_kw("while")?;
                    self.expect(Punct::LParen)?;
                    let test = self.parse_expression()?;
                    self.expect(Punct::RParen)?;
                    // A semicolon is always optional after do-while.
                    self.eat(Punct::Semicolon)?;
                    return Ok(Stmt::DoWhile {
                        body: self.alloc(body),
                        test: self.alloc(test),
                        span: self.span_from(start),
                    });
                }
                "continue" | "break" => return self.parse_break_continue(&**name == "continue"),
                "return" => {
                    if !self.ctx.return_ok {
                        return self.error("`return` outside of a function", start);
                    }
                    self.advance()?;
                    let arg = if self.is(Punct::Semicolon)
                        || self.is(Punct::RBrace)
                        || matches!(self.tok.kind, TokenKind::Eof)
                        || self.tok.newline_before
                    {
                        None
                    } else {
                        Some({
                            let v = self.parse_expression()?;
                            self.alloc(v)
                        })
                    };
                    self.semicolon()?;
                    return Ok(Stmt::Return(arg, self.span_from(start)));
                }
                "with" => {
                    if self.ctx.strict {
                        return self.error("`with` in strict mode", start);
                    }
                    if let Some(f) = self.fn_flags.last_mut() {
                        f.dynamic = true;
                    }
                    self.advance()?;
                    self.expect(Punct::LParen)?;
                    let object = self.parse_expression()?;
                    self.expect(Punct::RParen)?;
                    let body = self.parse_substatement()?;
                    return Ok(Stmt::With {
                        object: self.alloc(object),
                        body: self.alloc(body),
                        span: self.span_from(start),
                    });
                }
                "switch" => return self.parse_switch(),
                "throw" => {
                    self.advance()?;
                    if self.tok.newline_before {
                        return self.error("line break after `throw`", self.start());
                    }
                    let arg = self.parse_expression()?;
                    self.semicolon()?;
                    return Ok(Stmt::Throw(self.alloc(arg), self.span_from(start)));
                }
                "try" => return self.parse_try(),
                "debugger" => {
                    self.advance()?;
                    self.semicolon()?;
                    return Ok(Stmt::Debugger(self.span_from(start)));
                }
                "function" => {
                    return self.error("function declaration not allowed here", start);
                }
                "class" | "const" => {
                    return self.error("declaration not allowed here", start);
                }
                "let" => {
                    let next = self.peek()?;
                    if next.is(Punct::LBracket) {
                        return self.error("lexical declaration not allowed here", start);
                    }
                }
                "async" => {
                    if self.async_function_ahead()? {
                        return self.error("async function declaration not allowed here", start);
                    }
                }
                "import" => {
                    let next = self.peek()?;
                    if !next.is(Punct::LParen) && !next.is(Punct::Dot) {
                        return self.error(
                            "`import` declaration only allowed at module top level",
                            start,
                        );
                    }
                }
                "export" => {
                    return self.error("`export` only allowed at module top level", start);
                }
                _ => {}
            }
        }
        // Labelled statement?
        if let TokenKind::Identifier { name, .. } = &self.tok.kind
            && (!self.is_reserved_word(name) || &**name == "yield" || &**name == "await")
            && self.peek()?.is(Punct::Colon)
        {
            let name: Name<'a> = *name;
            return self.parse_labelled(name, start);
        }
        let expr = self.parse_expression()?;
        self.semicolon()?;
        Ok(Stmt::Expr(self.alloc(expr), self.span_from(start)))
    }

    fn parse_labelled(&mut self, name: Name<'a>, start: u32) -> Result<Stmt<'a>, SyntaxError> {
        self.check_label(&name, start)?;
        let in_substatement = self.in_substatement;
        if self.labels.iter().any(|l| l.name == name) {
            return self.error(format!("duplicate label `{name}`"), start);
        }
        self.advance()?;
        self.expect(Punct::Colon)?;
        // A chain of labels before a loop makes every label in the chain a loop label.
        // The label before this one in the chain has looked already.
        let is_loop = if let Some((at, is_loop)) = self.label_chain.take()
            && at == start
        {
            is_loop
        } else {
            let mut lx = self.lx.clone();
            let mut t = self.tok;
            loop {
                if matches!(t.kind, TokenKind::Identifier { .. }) {
                    let mut lx2 = lx.clone();
                    let next = lx2.next_token()?;
                    if next.is(Punct::Colon)
                        && !t.is_keyword("for")
                        && !t.is_keyword("while")
                        && !t.is_keyword("do")
                    {
                        t = lx2.next_token()?;
                        lx = lx2;
                        continue;
                    }
                }
                break;
            }
            t.is_keyword("for") || t.is_keyword("while") || t.is_keyword("do")
        };
        self.labels.push(Label { name, is_loop });
        let body = if self.is_kw("function") {
            // Annex B: labelled function declarations in sloppy code.
            if self.ctx.strict || in_substatement {
                return self.error("labelled function not allowed here", self.start());
            }
            let f = self.parse_function_declaration(false, false)?;
            if let Stmt::Function(func) = &f
                && (func.is_async || func.is_generator)
            {
                return self.error("labelled generator or async function", start);
            }
            Ok(f)
        } else {
            self.in_substatement = in_substatement;
            self.label_chain = Some((self.start(), is_loop));
            self.parse_statement()
        };
        self.labels.pop();
        let body = body?;
        Ok(Stmt::Labeled {
            label: name,
            body: self.alloc(body),
            span: self.span_from(start),
        })
    }

    fn parse_break_continue(&mut self, is_continue: bool) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let label = if let TokenKind::Identifier { name, .. } = &self.tok.kind
            && !self.tok.newline_before
            && (!self.is_reserved_word(name) || &**name == "yield" || &**name == "await")
        {
            let name: Name<'a> = *name;
            self.check_label(&name, self.start())?;
            let Some(l) = self.labels.iter().find(|l| l.name == name) else {
                return self.error(format!("undefined label `{name}`"), self.start());
            };
            if is_continue && !l.is_loop {
                return self.error(
                    format!("`continue` to non-loop label `{name}`"),
                    self.start(),
                );
            }
            self.advance()?;
            Some(name)
        } else {
            None
        };
        if label.is_none() {
            if is_continue && self.iteration == 0 {
                return self.error("`continue` outside of a loop", start);
            }
            if !is_continue && self.breakable == 0 {
                return self.error("`break` outside of a loop or switch", start);
            }
        }
        self.semicolon()?;
        let span = self.span_from(start);
        Ok(if is_continue {
            Stmt::Continue(label, span)
        } else {
            Stmt::Break(label, span)
        })
    }

    /// The body of an `if`/`while`/label etc.: a statement, with Annex B function declarations
    /// allowed for `if` in sloppy mode (handled by the caller).
    fn parse_substatement(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        self.in_substatement = true;
        self.parse_statement()
    }

    fn parse_loop_body(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        // Labels directly preceding this loop become loop labels (`continue L` is valid).
        let saved: Vec<bool> = self.labels.iter().map(|l| l.is_loop).collect();
        self.breakable += 1;
        self.iteration += 1;
        self.in_substatement = true;
        let result = self.parse_statement();
        self.breakable -= 1;
        self.iteration -= 1;
        for (l, s) in self.labels.iter_mut().zip(saved) {
            l.is_loop = s;
        }
        result
    }

    fn parse_if(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        self.expect(Punct::LParen)?;
        let test = self.parse_expression()?;
        self.expect(Punct::RParen)?;
        let cons = self.parse_if_body()?;
        let alt = if self.eat_kw("else")? {
            Some({
                let v = self.parse_if_body()?;
                self.alloc(v)
            })
        } else {
            None
        };
        Ok(Stmt::If {
            test: self.alloc(test),
            cons: self.alloc(cons),
            alt,
            span: self.span_from(start),
        })
    }

    fn parse_if_body(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        if self.is_kw("function") && !self.ctx.strict {
            // Annex B: `if (x) function f() {}` behaves as if wrapped in a block.
            let start = self.start();
            self.push_scope(ScopeKind::Block);
            let f = self.parse_function_declaration(false, false);
            self.pop_scope();
            let f = f?;
            if let Stmt::Function(func) = &f
                && (func.is_async || func.is_generator)
            {
                return self.error("generator declaration not allowed here", start);
            }
            return Ok(Stmt::Block(Block {
                body: self.slice(vec![f]),
                span: self.span_from(start),
            }));
        }
        self.parse_substatement()
    }

    /// Parses `{ ... }`. `new_scope` is false for function bodies whose scope already exists.
    pub fn parse_block(&mut self, new_scope: bool) -> Result<Block<'a>, SyntaxError> {
        let start = self.start();
        self.expect(Punct::LBrace)?;
        if new_scope {
            self.push_scope(ScopeKind::Block);
        }
        let mut body = self.take_vec();
        let result = (|| {
            while !self.is(Punct::RBrace) {
                body.push(self.parse_statement_list_item()?);
            }
            self.advance()?;
            Ok(())
        })();
        if new_scope {
            self.pop_scope();
        }
        result?;
        Ok(Block {
            body: self.slice(body),
            span: self.span_from(start),
        })
    }

    fn parse_switch(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        self.expect(Punct::LParen)?;
        let disc = self.parse_expression()?;
        self.expect(Punct::RParen)?;
        self.expect(Punct::LBrace)?;
        self.push_scope(ScopeKind::Switch);
        self.breakable += 1;
        let result = (|| {
            let mut cases = self.take_vec();
            let mut seen_default = false;
            while !self.eat(Punct::RBrace)? {
                let from = self.start();
                let test = if self.eat_kw("default")? {
                    if seen_default {
                        return self.error("multiple default clauses", self.prev_end);
                    }
                    seen_default = true;
                    None
                } else {
                    self.expect_kw("case")?;
                    Some(self.parse_expression()?)
                };
                self.expect(Punct::Colon)?;
                let mut body = self.take_vec();
                while !self.is(Punct::RBrace) && !self.is_kw("case") && !self.is_kw("default") {
                    body.push(self.parse_statement_list_item()?);
                }
                cases.push(SwitchCase {
                    test,
                    body: self.slice(body),
                    span: self.span_from(from),
                });
            }
            Ok(cases)
        })();
        self.breakable -= 1;
        self.pop_scope();
        Ok(Stmt::Switch {
            disc: self.alloc(disc),
            cases: self.slice(result?),
            span: self.span_from(start),
        })
    }

    fn parse_try(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let block = self.parse_block(true)?;
        let mut param = None;
        let mut handler = None;
        let mut finalizer = None;
        if self.eat_kw("catch")? {
            self.push_scope(ScopeKind::Catch);
            let result = (|| {
                if self.eat(Punct::LParen)? {
                    let p = self.parse_binding_target()?;
                    let mut names = Vec::new();
                    p.bound_names(&mut names);
                    let repeat = crate::ast::first_repeat(&names);
                    for (i, (n, s)) in names.iter().enumerate() {
                        if repeat == Some(i) {
                            return self.error(format!("duplicate catch binding `{n}`"), s.start);
                        }
                        self.declare_lexical(n, s.start)?;
                    }
                    if let Some(scope) = self.scopes.last_mut() {
                        scope.simple_catch = p.is_ident();
                    }
                    self.expect(Punct::RParen)?;
                    param = Some(p);
                }
                // The catch block shares the parameter's scope for redeclaration checks: a
                // lexical declaration with the parameter's name is an error.
                let bstart = self.start();
                self.expect(Punct::LBrace)?;
                let mut body = self.take_vec();
                while !self.is(Punct::RBrace) {
                    body.push(self.parse_statement_list_item()?);
                }
                self.advance()?;
                handler = Some(Block {
                    body: self.slice(body),
                    span: self.span_from(bstart),
                });
                Ok(())
            })();
            self.pop_scope();
            result?;
        }
        if self.eat_kw("finally")? {
            finalizer = Some(self.parse_block(true)?);
        }
        if handler.is_none() && finalizer.is_none() {
            return self.unexpected();
        }
        Ok(Stmt::Try {
            block,
            param,
            handler,
            finalizer,
            span: self.span_from(start),
        })
    }

    fn parse_for(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let mut is_await = false;
        if self.is_kw("await") {
            if !self.ctx.await_kw {
                return self.unexpected();
            }
            if !self.ctx.in_function {
                self.has_top_level_await = true;
            }
            is_await = true;
            self.advance()?;
        }
        self.expect(Punct::LParen)?;
        self.push_scope(ScopeKind::Block);
        let result = self.parse_for_rest(start, is_await);
        self.pop_scope();
        result
    }

    #[allow(clippy::too_many_lines)] // One arm per grammar production reads best as a single dispatch.
    fn parse_for_rest(&mut self, start: u32, is_await: bool) -> Result<Stmt<'a>, SyntaxError> {
        // Declarations.
        let decl_kind = if self.is_kw("var") {
            Some(VarKind::Var)
        } else if self.is_kw("const") {
            Some(VarKind::Const)
        } else if self.is_kw("let") {
            let next = self.peek()?;
            match &next.kind {
                TokenKind::Identifier { name, .. } if &**name == "in" => None,
                TokenKind::Identifier { name, .. } if &**name == "of" => {
                    // `for (let of x)` is an error; `for (let of = 1; ...)` declares `of`.
                    let mut lx = self.lx.clone();
                    lx.next_token()?;
                    let after = lx.next_token()?;
                    if !after.is(Punct::Eq)
                        && !after.is(Punct::Semicolon)
                        && !after.is(Punct::Comma)
                    {
                        return self.error("`for (let of` is not allowed", self.start());
                    }
                    Some(VarKind::Let)
                }
                TokenKind::Identifier { .. }
                | TokenKind::Punct(Punct::LBracket | Punct::LBrace) => Some(VarKind::Let),
                _ => None,
            }
        } else {
            match self.using_declaration_ahead()? {
                // `for (using of xs)` assigns to a variable of that name, whatever follows;
                // `for (using of = r; ...)` declares `of`.
                Some(VarKind::Using) if self.peek()?.is_keyword("of") => {
                    let mut lx = self.lx.clone();
                    lx.next_token()?;
                    lx.next_token()?.is(Punct::Eq).then_some(VarKind::Using)
                }
                other => other,
            }
        };
        if let Some(kind) = decl_kind {
            let decl_start = self.start();
            if kind == VarKind::AwaitUsing {
                self.start_await_using()?;
            }
            self.advance()?;
            let target_start = self.start();
            let target = self.parse_declared(kind)?;
            if self.is_kw("of") || self.is_kw("in") {
                let is_of = self.is_kw("of");
                if !is_of && (is_await || kind.disposes()) {
                    return self.unexpected();
                }
                self.declare_pattern(&target, kind)?;
                if kind != VarKind::Var {
                    let mut names = Vec::new();
                    target.bound_names(&mut names);
                    if names.iter().any(|(n, _)| &**n == "let") {
                        return self.error("`let` as lexical binding", target_start);
                    }
                }
                self.advance()?;
                let right = if is_of {
                    self.parse_assignment()?
                } else {
                    self.parse_expression()?
                };
                self.expect(Punct::RParen)?;
                let body = self.parse_for_body(kind)?;
                let left = ForHead::Var(kind, target, None);
                return Ok(if is_of {
                    Stmt::ForOf {
                        left,
                        right: self.alloc(right),
                        body: self.alloc(body),
                        is_await,
                        span: self.span_from(start),
                    }
                } else {
                    Stmt::ForIn {
                        left,
                        right: self.alloc(right),
                        body: self.alloc(body),
                        span: self.span_from(start),
                    }
                });
            }
            // A regular `for (;;)` declaration list (or Annex B `for (var x = 1 in o)`).
            self.declare_pattern(&target, kind)?;
            let mut decls = self.take_vec();
            let init = if self.eat(Punct::Eq)? {
                let saved = self.ctx.no_in;
                self.ctx.no_in = true;
                let e = self.parse_assignment();
                self.ctx.no_in = saved;
                Some(e?)
            } else {
                None
            };
            if self.is_kw("in") && init.is_some() {
                // Annex B: `for (var x = init in obj)` in sloppy mode with a simple binding.
                if kind != VarKind::Var || self.ctx.strict || !target.is_ident() || is_await {
                    return self.error("for-in initializer not allowed", decl_start);
                }
                self.advance()?;
                let right = self.parse_expression()?;
                self.expect(Punct::RParen)?;
                let body = self.parse_for_body(kind)?;
                return Ok(Stmt::ForIn {
                    left: ForHead::Var(kind, target, init.map(|e| self.alloc(e))),
                    right: self.alloc(right),
                    body: self.alloc(body),
                    span: self.span_from(start),
                });
            }
            if init.is_none() && (kind.is_constant() || !target.is_ident()) {
                return self.error("missing initializer in declaration", target_start);
            }
            decls.push(VarDecl {
                target,
                init,
                span: self.span_from(target_start),
            });
            while self.eat(Punct::Comma)? {
                let s = self.start();
                let target = self.parse_declared(kind)?;
                self.declare_pattern(&target, kind)?;
                let init = if self.eat(Punct::Eq)? {
                    let saved = self.ctx.no_in;
                    self.ctx.no_in = true;
                    let e = self.parse_assignment();
                    self.ctx.no_in = saved;
                    Some(e?)
                } else {
                    if kind.is_constant() || !target.is_ident() {
                        return self.error("missing initializer in declaration", s);
                    }
                    None
                };
                decls.push(VarDecl {
                    target,
                    init,
                    span: self.span_from(s),
                });
            }
            if is_await {
                return self.unexpected();
            }
            return self.parse_for_classic(
                start,
                Some(ForInit::Var(kind, self.slice(decls))),
                kind,
            );
        }
        // Expression or assignment target.
        if self.is(Punct::Semicolon) {
            if is_await {
                return self.unexpected();
            }
            return self.parse_for_classic(start, None, VarKind::Var);
        }
        let init_start = self.start();
        let starts_with_let = self.is_name("let")
            && !matches!(&self.tok.kind, TokenKind::Identifier { escaped: true, .. });
        let starts_with_async = self.is_kw("async");
        let saved = self.ctx.no_in;
        self.ctx.no_in = true;
        let saved_cover = self.cover_init_error.take();
        let expr = self.parse_lhs_or_expression();
        self.ctx.no_in = saved;
        let expr = expr?;
        if self.is_kw("of") || self.is_kw("in") {
            let is_of = self.is_kw("of");
            if is_await && !is_of {
                return self.unexpected();
            }
            if is_of && starts_with_let {
                return self.error("`for (let of` is not allowed", init_start);
            }
            if is_of
                && !is_await
                && starts_with_async
                && matches!(&expr, Expr::Ident(n, _) if &**n == "async")
            {
                return self.error("`for (async of` is not allowed", init_start);
            }
            let target = self.expr_to_assignment_target(expr, true)?;
            self.cover_init_error = saved_cover;
            self.advance()?;
            let right = if is_of {
                self.parse_assignment()?
            } else {
                self.parse_expression()?
            };
            self.expect(Punct::RParen)?;
            let body = self.parse_for_body(VarKind::Var)?;
            let left = ForHead::Target(target);
            return Ok(if is_of {
                Stmt::ForOf {
                    left,
                    right: self.alloc(right),
                    body: self.alloc(body),
                    is_await,
                    span: self.span_from(start),
                }
            } else {
                Stmt::ForIn {
                    left,
                    right: self.alloc(right),
                    body: self.alloc(body),
                    span: self.span_from(start),
                }
            });
        }
        if let Some(at) = self.cover_init_error {
            return self.error("invalid shorthand property initializer", at);
        }
        self.cover_init_error = saved_cover;
        if is_await {
            return self.unexpected();
        }
        // Continue a full expression (`a, b` or `a = b`) after the left-hand side.
        let expr = self.continue_expression(expr, init_start)?;
        self.parse_for_classic(start, Some(ForInit::Expr(self.alloc(expr))), VarKind::Var)
    }

    fn parse_for_classic(
        &mut self,
        start: u32,
        init: Option<ForInit<'a>>,
        kind: VarKind,
    ) -> Result<Stmt<'a>, SyntaxError> {
        self.expect(Punct::Semicolon)?;
        let test = if self.is(Punct::Semicolon) {
            None
        } else {
            Some({
                let v = self.parse_expression()?;
                self.alloc(v)
            })
        };
        self.expect(Punct::Semicolon)?;
        let update = if self.is(Punct::RParen) {
            None
        } else {
            Some({
                let v = self.parse_expression()?;
                self.alloc(v)
            })
        };
        self.expect(Punct::RParen)?;
        let body = self.parse_for_body(kind)?;
        Ok(Stmt::For {
            init,
            test,
            update,
            body: self.alloc(body),
            span: self.span_from(start),
        })
    }

    /// The body of a `for` statement: its declarations must not redeclare the head's lexical
    /// bindings with `var`.
    fn parse_for_body(&mut self, _kind: VarKind) -> Result<Stmt<'a>, SyntaxError> {
        self.parse_loop_body()
    }

    // ----- modules -----

    pub fn parse_module_item(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        if self.is_kw("import") {
            let next = self.peek()?;
            if !next.is(Punct::LParen) && !next.is(Punct::Dot) {
                return self.parse_import();
            }
        }
        if self.is_kw("export") {
            return self.parse_export();
        }
        self.parse_statement_list_item()
    }

    fn module_string(&mut self) -> Result<Name<'a>, SyntaxError> {
        let TokenKind::String { value, .. } = &self.tok.kind else {
            return self.unexpected();
        };
        let s: Name<'a> = self.name_str(&String::from_utf16_lossy(value));
        self.advance()?;
        Ok(s)
    }

    /// `FromClause` and `WithClause`.
    fn module_source(&mut self) -> Result<ModuleSource<'a>, SyntaxError> {
        let name = self.module_string()?;
        let attributes = self.import_attributes()?;
        Ok(ModuleSource { name, attributes })
    }

    fn import_attributes(&mut self) -> Result<&'a [(Name<'a>, Name<'a>)], SyntaxError> {
        if !self.eat_kw("with")? {
            return Ok(&[]);
        }
        let mut all: Vec<(Name<'a>, Name<'a>)> = Vec::new();
        self.expect(Punct::LBrace)?;
        while !self.eat(Punct::RBrace)? {
            let at = self.start();
            let (key, _) = self.module_export_name()?;
            self.expect(Punct::Colon)?;
            let value = self.module_string()?;
            if all.iter().any(|(other, _)| *other == key) {
                return self.error(format!("duplicate import attribute `{key}`"), at);
            }
            all.push((key, value));
            if !self.eat(Punct::Comma)? {
                self.expect(Punct::RBrace)?;
                break;
            }
        }
        Ok(self.arena.alloc_slice(&all))
    }

    /// `ModuleExportName`: an identifier name or a string literal (well-formed Unicode).
    fn module_export_name(&mut self) -> Result<(Name<'a>, bool), SyntaxError> {
        match &self.tok.kind {
            TokenKind::Identifier { name, .. } => {
                let n: Name<'a> = *name;
                self.advance()?;
                Ok((n, false))
            }
            TokenKind::String { value, .. } => {
                let at = self.start();
                let Ok(s) = String::from_utf16(value) else {
                    return self.error("export name is not well-formed Unicode", at);
                };
                self.advance()?;
                Ok((self.name_str(&s), true))
            }
            _ => self.unexpected(),
        }
    }

    fn import_binding(&mut self) -> Result<Name<'a>, SyntaxError> {
        let (name, span) = self.binding_identifier()?;
        self.declare_lexical(&name, span.start)?;
        Ok(name)
    }

    fn parse_import(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let mut specifiers = self.take_vec();
        if matches!(self.tok.kind, TokenKind::String { .. }) {
            let source = self.module_source()?;
            self.semicolon()?;
            return Ok(Stmt::Import(self.alloc(ImportDecl {
                specifiers: self.slice(specifiers),
                source,
                span: self.span_from(start),
            })));
        }
        if matches!(self.tok.kind, TokenKind::Identifier { .. }) {
            let local = self.import_binding()?;
            specifiers.push(ImportSpec::Default(local));
            if !self.eat(Punct::Comma)? {
                return self.finish_import(start, specifiers);
            }
        }
        if self.eat(Punct::Star)? {
            if !self.is_name("as") {
                return self.unexpected();
            }
            self.expect_kw("as")?;
            let local = self.import_binding()?;
            specifiers.push(ImportSpec::Namespace(local));
        } else if self.eat(Punct::LBrace)? {
            while !self.eat(Punct::RBrace)? {
                let at = self.start();
                let (imported, is_string) = self.module_export_name()?;
                let local = if self.eat_kw("as")? {
                    self.import_binding()?
                } else {
                    if is_string {
                        return self.unexpected();
                    }
                    self.check_identifier(imported.0, at, true)?;
                    self.declare_lexical(&imported, at)?;
                    imported
                };
                specifiers.push(ImportSpec::Named { imported, local });
                if !self.eat(Punct::Comma)? {
                    self.expect(Punct::RBrace)?;
                    break;
                }
            }
        } else {
            return self.unexpected();
        }
        self.finish_import(start, specifiers)
    }

    fn finish_import(
        &mut self,
        start: u32,
        specifiers: Vec<ImportSpec<'a>>,
    ) -> Result<Stmt<'a>, SyntaxError> {
        if !self.is_kw("from") {
            return self.unexpected();
        }
        self.advance()?;
        let source = self.module_source()?;
        self.semicolon()?;
        Ok(Stmt::Import(self.alloc(ImportDecl {
            specifiers: self.slice(specifiers),
            source,
            span: self.span_from(start),
        })))
    }

    fn add_export(&mut self, name: &Name<'a>, at: u32) -> Result<(), SyntaxError> {
        if !self.exported.insert(*name) {
            return self.error(format!("duplicate export `{name}`"), at);
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // One arm per grammar production reads best as a single dispatch.
    fn parse_export(&mut self) -> Result<Stmt<'a>, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let decl = if self.eat(Punct::Star)? {
            let decl = if self.eat_kw("as")? {
                let at = self.start();
                let (name, _) = self.module_export_name()?;
                self.add_export(&name, at)?;
                self.expect_kw("from")?;
                ExportDecl::AllAs(name, self.module_source()?)
            } else {
                self.expect_kw("from")?;
                ExportDecl::All(self.module_source()?)
            };
            self.semicolon()?;
            decl
        } else if self.eat(Punct::LBrace)? {
            let mut specs = Vec::new();
            let mut string_locals = Vec::new();
            while !self.eat(Punct::RBrace)? {
                let at = self.start();
                let (local, local_is_string) = self.module_export_name()?;
                let exported = if self.eat_kw("as")? {
                    let at2 = self.start();
                    let (e, _) = self.module_export_name()?;
                    self.add_export(&e, at2)?;
                    e
                } else {
                    self.add_export(&local, at)?;
                    local
                };
                if local_is_string {
                    string_locals.push(at);
                }
                specs.push((ExportSpec { local, exported }, at));
                if !self.eat(Punct::Comma)? {
                    self.expect(Punct::RBrace)?;
                    break;
                }
            }
            if self.is_kw("from") {
                self.advance()?;
                let source = self.module_source()?;
                self.semicolon()?;
                ExportDecl::NamedFrom(
                    self.slice(specs.into_iter().map(|(s, _)| s).collect()),
                    source,
                )
            } else {
                if let Some(&at) = string_locals.first() {
                    return self.error("string export name requires `from`", at);
                }
                for (spec, at) in &specs {
                    if (self.is_reserved_word(&spec.local)
                        || matches!(&*spec.local, "eval" | "arguments" | "await"))
                        && (self.is_reserved_word(&spec.local) || &*spec.local == "await")
                    {
                        return self
                            .error(format!("cannot export reserved word `{}`", spec.local), *at);
                    }
                    self.export_locals.push((spec.local, *at));
                }
                self.semicolon()?;
                ExportDecl::Named(self.slice(specs.into_iter().map(|(s, _)| s).collect()))
            }
        } else if self.is_kw("default") {
            let at = self.start();
            self.advance()?;
            self.add_export(&Name("default"), at)?;
            if self.is_kw("function") || (self.is_kw("async") && self.async_function_ahead()?) {
                let f = self.parse_function_declaration(true, true)?;
                ExportDecl::DefaultDecl(f)
            } else if self.is_kw("class") {
                let c = self.parse_class_declaration(true)?;
                ExportDecl::DefaultDecl(c)
            } else {
                let e = self.parse_assignment()?;
                self.semicolon()?;
                ExportDecl::DefaultExpr(e)
            }
        } else {
            let at = self.start();
            let stmt = if self.is_kw("var") {
                self.parse_statement()?
            } else if self.is_kw("let")
                || self.is_kw("const")
                || self.is_kw("function")
                || self.is_kw("class")
                || (self.is_kw("async") && self.async_function_ahead()?)
            {
                self.parse_statement_list_item()?
            } else {
                return self.unexpected();
            };
            let mut names = Vec::new();
            match &stmt {
                Stmt::Var { decls, .. } => {
                    for d in *decls {
                        d.target.each_bound_name(&mut |n, _| names.push(n));
                    }
                }
                Stmt::Function(f) => names.extend(f.name),
                Stmt::Class(c) => names.extend(c.name),
                _ => {}
            }
            for n in &names {
                self.add_export(n, at)?;
            }
            ExportDecl::Decl(stmt)
        };
        let _ = start;
        Ok(Stmt::Export(self.alloc(decl)))
    }
}
