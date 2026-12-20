//! Functions, arrow functions, methods and classes.

use std::rc::Rc;

use super::{Ctx, FnFlags, Parser, PrivateKind, PrivateScope, ScopeKind, is_strict_reserved};
use crate::ast::{
    Class, ClassMember, ClassMemberKind, Expr, Function, FunctionKind, Name, Param, PropKey, Stmt,
};
use crate::lexer::{Punct, Span, SyntaxError, TokenKind};

struct Saved {
    ctx: Ctx,
    labels: Vec<super::Label>,
    breakable: u32,
    iteration: u32,
    cover: Option<u32>,
    yield_pos: Option<u32>,
    await_ident: Option<u32>,
}

impl Parser<'_> {
    fn enter_function(&mut self, ctx: Ctx) -> Saved {
        let saved = Saved {
            ctx: self.ctx,
            labels: std::mem::take(&mut self.labels),
            breakable: self.breakable,
            iteration: self.iteration,
            cover: self.cover_init_error.take(),
            yield_pos: self.yield_await_pos.take(),
            await_ident: self.await_ident_pos.take(),
        };
        self.ctx = ctx;
        self.breakable = 0;
        self.iteration = 0;
        self.fn_flags.push(FnFlags::default());
        self.push_scope(ScopeKind::Function);
        saved
    }

    fn leave_function(&mut self, saved: Saved, is_arrow: bool) -> FnFlags {
        self.pop_scope();
        let flags = self.fn_flags.pop().unwrap_or_default();
        if is_arrow && let Some(parent) = self.fn_flags.last_mut() {
            parent.has_direct_eval |= flags.has_direct_eval;
            parent.uses_arguments |= flags.uses_arguments;
        }
        self.ctx = saved.ctx;
        self.labels = saved.labels;
        self.breakable = saved.breakable;
        self.iteration = saved.iteration;
        self.cover_init_error = saved.cover;
        self.yield_await_pos = saved.yield_pos;
        self.await_ident_pos = saved.await_ident;
        flags
    }

    /// `function` / `async function` / generator declarations.
    pub fn parse_function_declaration(
        &mut self,
        default_export: bool,
        _list_item: bool,
    ) -> Result<Stmt, SyntaxError> {
        let start = self.start();
        let is_async = self.eat_kw("async")?;
        self.expect_kw("function")?;
        let is_generator = self.eat(Punct::Star)?;
        let name = if default_export && self.is(Punct::LParen) {
            None
        } else {
            let (name, span) = self.binding_identifier()?;
            // Declarations are bound in the enclosing scope.
            match self.scopes.last().and_then(|s| s.kind) {
                Some(ScopeKind::Function | ScopeKind::Script) => {
                    self.declare_top_function(&name, span.start)?;
                }
                Some(ScopeKind::Module) => self.declare_lexical(&name, span.start)?,
                _ => self.declare_block_function(&name, span.start, !is_async && !is_generator)?,
            }
            Some((name, span))
        };
        let f =
            self.parse_function_rest(start, name, FunctionKind::Normal, is_async, is_generator)?;
        Ok(Stmt::Function(f))
    }

    pub fn parse_function_expression(&mut self, is_async: bool) -> Result<Expr, SyntaxError> {
        let start = self.start();
        if is_async {
            self.advance()?;
        }
        self.expect_kw("function")?;
        let is_generator = self.eat(Punct::Star)?;
        let name = if let TokenKind::Identifier { name, .. } = &self.tok.kind {
            let name: Name = Rc::from(name.as_str());
            let span = self.tok.span;
            // The name is checked in the function's own yield/await context.
            let saved = self.ctx;
            self.ctx.yield_kw = is_generator;
            self.ctx.await_kw = is_async || self.ctx.module;
            self.ctx.static_block = false;
            let r = self.check_identifier(&name, span.start, true);
            self.ctx = saved;
            r?;
            self.advance()?;
            Some((name, span))
        } else {
            None
        };
        let f =
            self.parse_function_rest(start, name, FunctionKind::Normal, is_async, is_generator)?;
        Ok(Expr::Function(f))
    }

    fn function_ctx(&self, kind: FunctionKind, is_async: bool, is_generator: bool) -> Ctx {
        let method_like = matches!(
            kind,
            FunctionKind::Method
                | FunctionKind::Getter
                | FunctionKind::Setter
                | FunctionKind::ClassConstructor
                | FunctionKind::DerivedConstructor
                | FunctionKind::ClassInitializer
        );
        Ctx {
            strict: self.ctx.strict,
            in_function: true,
            yield_kw: is_generator,
            await_kw: is_async,
            module: self.ctx.module,
            return_ok: kind != FunctionKind::ClassInitializer,
            super_prop: method_like,
            super_call: kind == FunctionKind::DerivedConstructor,
            new_target: true,
            class_field: false,
            static_block: false,
            no_in: false,
            in_params: false,
        }
    }

    /// Parses parameters and body after the name.
    pub fn parse_function_rest(
        &mut self,
        start: u32,
        name: Option<(Name, Span)>,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
    ) -> Result<Rc<Function>, SyntaxError> {
        let ctx = self.function_ctx(kind, is_async, is_generator);
        let saved = self.enter_function(ctx);
        let result = self.parse_params_and_body(start, name, kind, is_async, is_generator);
        let flags = self.leave_function(saved, false);
        let mut f = result?;
        f.has_direct_eval = flags.has_direct_eval;
        f.uses_arguments = flags.uses_arguments;
        Ok(Rc::new(f))
    }

    fn parse_params(&mut self) -> Result<Vec<Param>, SyntaxError> {
        self.expect(Punct::LParen)?;
        self.ctx.in_params = true;
        let result = (|| {
            let mut params = Vec::new();
            while !self.eat(Punct::RParen)? {
                if self.eat(Punct::Ellipsis)? {
                    let pattern = self.parse_binding_target()?;
                    params.push(Param {
                        pattern,
                        rest: true,
                    });
                    self.expect(Punct::RParen)?;
                    break;
                }
                let pattern = self.parse_binding_element()?;
                params.push(Param {
                    pattern,
                    rest: false,
                });
                if !self.eat(Punct::Comma)? {
                    self.expect(Punct::RParen)?;
                    break;
                }
            }
            Ok(params)
        })();
        self.ctx.in_params = false;
        result
    }

    /// Declares parameters and checks duplicates / strict-mode names.
    fn check_params(
        &mut self,
        params: &[Param],
        allow_duplicates: bool,
        recheck_names: bool,
    ) -> Result<(), SyntaxError> {
        let mut names = Vec::new();
        for p in params {
            p.pattern.bound_names(&mut names);
        }
        for (i, (n, s)) in names.iter().enumerate() {
            if recheck_names {
                self.check_identifier(n, s.start, true)?;
            }
            if names[..i].iter().any(|(m, _)| m == n) && (!allow_duplicates || self.ctx.strict) {
                return self.error(format!("duplicate parameter `{n}`"), s.start);
            }
            if let Some(scope) = self.scopes.last_mut() {
                scope.params.insert(n.clone());
            }
        }
        Ok(())
    }

    fn parse_params_and_body(
        &mut self,
        start: u32,
        name: Option<(Name, Span)>,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
    ) -> Result<Function, SyntaxError> {
        let params = if kind == FunctionKind::ClassInitializer {
            Vec::new()
        } else {
            self.parse_params()?
        };
        let simple = params.iter().all(|p| !p.rest && p.pattern.is_ident());
        match kind {
            FunctionKind::Getter if !params.is_empty() => {
                return self.error("getter must have no parameters", start);
            }
            FunctionKind::Setter if params.len() != 1 || params[0].rest => {
                return self.error("setter must have exactly one parameter", start);
            }
            _ => {}
        }
        let was_strict = self.ctx.strict;
        let allow_dup = simple && kind == FunctionKind::Normal;
        self.check_params(&params, allow_dup, false)?;
        self.expect(Punct::LBrace)?;
        let mut body = Vec::new();
        let use_strict = self.parse_directives(&mut body)?;
        if use_strict && !simple {
            return self.error(
                "\"use strict\" in function with non-simple parameters",
                start,
            );
        }
        if self.ctx.strict && !was_strict {
            // Retroactively apply strict-mode rules to the name and parameters.
            if let Some((n, s)) = &name
                && (&**n == "eval" || &**n == "arguments" || is_strict_reserved(n))
            {
                return self.error(
                    format!("invalid function name `{n}` in strict mode"),
                    s.start,
                );
            }
            if let Some(scope) = self.scopes.last_mut() {
                scope.params.clear();
            }
            self.check_params(&params, false, true)?;
        }
        while !self.is(Punct::RBrace) {
            body.push(self.parse_statement_list_item()?);
        }
        self.advance()?;
        Ok(Function {
            name: name.map(|(n, _)| n),
            params,
            body,
            kind,
            is_async,
            is_generator,
            strict: self.ctx.strict,
            simple_params: simple,
            expression_body: false,
            has_direct_eval: false,
            uses_arguments: false,
            span: self.span_from(start),
        })
    }

    /// Parses an arrow function body after `=>` (the current token).
    pub fn parse_arrow_function(
        &mut self,
        start: u32,
        params: Vec<Param>,
        is_async: bool,
        _single: bool,
    ) -> Result<Expr, SyntaxError> {
        if self.tok.newline_before {
            return self.error("line break before `=>`", self.start());
        }
        self.expect(Punct::Arrow)?;
        let ctx = Ctx {
            strict: self.ctx.strict,
            in_function: true,
            yield_kw: false,
            await_kw: is_async,
            module: self.ctx.module,
            return_ok: true,
            super_prop: self.ctx.super_prop,
            super_call: self.ctx.super_call,
            new_target: self.ctx.new_target,
            class_field: self.ctx.class_field,
            static_block: false,
            no_in: self.ctx.no_in,
            in_params: false,
        };
        let outer_static_block = self.ctx.static_block;
        let saved = self.enter_function(ctx);
        let result = (|| {
            let simple = params.iter().all(|p| !p.rest && p.pattern.is_ident());
            // Parameter names are validated as bindings in the arrow's context.
            self.ctx.static_block = outer_static_block;
            self.check_params(&params, false, true)?;
            self.ctx.static_block = false;
            let mut body = Vec::new();
            let expression_body;
            if self.is(Punct::LBrace) {
                expression_body = false;
                self.advance()?;
                let was_strict = self.ctx.strict;
                let use_strict = self.parse_directives(&mut body)?;
                if use_strict && !simple {
                    return self.error(
                        "\"use strict\" in function with non-simple parameters",
                        start,
                    );
                }
                if self.ctx.strict && !was_strict {
                    if let Some(scope) = self.scopes.last_mut() {
                        scope.params.clear();
                    }
                    self.check_params(&params, false, true)?;
                }
                while !self.is(Punct::RBrace) {
                    body.push(self.parse_statement_list_item()?);
                }
                self.advance()?;
            } else {
                expression_body = true;
                let e = self.parse_assignment()?;
                let span = e.span();
                body.push(Stmt::Return(Some(Box::new(e)), span));
            }
            Ok(Function {
                name: None,
                params,
                body,
                kind: FunctionKind::Arrow,
                is_async,
                is_generator: false,
                strict: self.ctx.strict,
                simple_params: simple,
                expression_body,
                has_direct_eval: false,
                uses_arguments: false,
                span: self.span_from(start),
            })
        })();
        let flags = self.leave_function(saved, true);
        let mut f = result?;
        f.has_direct_eval = flags.has_direct_eval;
        f.uses_arguments = flags.uses_arguments;
        Ok(Expr::Arrow(Rc::new(f)))
    }

    /// Parses a method's parameters and body (the key was already parsed).
    pub fn parse_method(
        &mut self,
        start: u32,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
        _in_class: bool,
    ) -> Result<Rc<Function>, SyntaxError> {
        self.parse_function_rest(start, None, kind, is_async, is_generator)
    }

    pub fn parse_class_declaration(&mut self, default_export: bool) -> Result<Stmt, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let name = if default_export && (self.is_kw("extends") || self.is(Punct::LBrace)) {
            None
        } else {
            let saved = self.ctx.strict;
            self.ctx.strict = true;
            let r = self.binding_identifier();
            self.ctx.strict = saved;
            let (name, span) = r?;
            self.declare_lexical(&name, span.start)?;
            Some(name)
        };
        let c = self.parse_class_rest(start, name)?;
        Ok(Stmt::Class(c))
    }

    pub fn parse_class_expression(&mut self) -> Result<Expr, SyntaxError> {
        let start = self.start();
        self.advance()?;
        let name =
            if matches!(self.tok.kind, TokenKind::Identifier { .. }) && !self.is_kw("extends") {
                let saved = self.ctx.strict;
                self.ctx.strict = true;
                let r = self.binding_identifier();
                self.ctx.strict = saved;
                Some(r?.0)
            } else {
                None
            };
        Ok(Expr::Class(self.parse_class_rest(start, name)?))
    }

    fn parse_class_rest(
        &mut self,
        start: u32,
        name: Option<Name>,
    ) -> Result<Rc<Class>, SyntaxError> {
        let saved_strict = self.ctx.strict;
        self.ctx.strict = true;
        let result = self.parse_class_inner(start, name);
        self.ctx.strict = saved_strict;
        result
    }

    fn parse_class_inner(
        &mut self,
        start: u32,
        name: Option<Name>,
    ) -> Result<Rc<Class>, SyntaxError> {
        let super_class = if self.eat_kw("extends")? {
            Some(Box::new(self.parse_lhs_for_heritage()?))
        } else {
            None
        };
        let derived = super_class.is_some();
        self.expect(Punct::LBrace)?;
        self.private_scopes.push(PrivateScope::default());
        let result = self.parse_class_body(derived);
        let scope = self.private_scopes.pop().unwrap_or_default();
        let (constructor, members) = result?;
        // Unresolved private references go to the enclosing class, or are errors.
        for (n, at) in scope.referenced {
            if scope.declared.contains_key(&n) {
                continue;
            }
            match self.private_scopes.last_mut() {
                Some(outer) => outer.referenced.push((n, at)),
                None => return self.error(format!("undeclared private name #{n}"), at),
            }
        }
        Ok(Rc::new(Class {
            name,
            super_class,
            constructor,
            members,
            span: self.span_from(start),
        }))
    }

    fn parse_lhs_for_heritage(&mut self) -> Result<Expr, SyntaxError> {
        // `ClassHeritage: extends LeftHandSideExpression`: parse a unary-level expression and
        // reject anything that is not a left-hand-side expression.
        let at = self.start();
        let e = self.parse_assignment_no_arrow_lhs()?;
        match e {
            Expr::Unary(..) | Expr::Update { .. } | Expr::Binary(..) | Expr::Arrow(..) => {
                self.error("invalid class heritage", at)
            }
            e => Ok(e),
        }
    }

    fn parse_assignment_no_arrow_lhs(&mut self) -> Result<Expr, SyntaxError> {
        self.parse_lhs()
    }

    #[allow(clippy::too_many_lines)]
    fn parse_class_body(
        &mut self,
        derived: bool,
    ) -> Result<(Option<Rc<Function>>, Vec<ClassMember>), SyntaxError> {
        let mut constructor = None;
        let mut members = Vec::new();
        while !self.eat(Punct::RBrace)? {
            if self.eat(Punct::Semicolon)? {
                continue;
            }
            let start = self.start();
            let mut is_static = false;
            if self.is_kw("static") {
                let next = self.peek()?;
                if !next.is(Punct::LParen)
                    && !next.is(Punct::Eq)
                    && !next.is(Punct::Semicolon)
                    && !next.is(Punct::RBrace)
                {
                    self.advance()?;
                    is_static = true;
                }
            }
            // `MethodDefinition` source text starts after `static`.
            let start = if is_static && !self.is(Punct::LBrace) {
                self.start()
            } else {
                start
            };
            if is_static && self.is(Punct::LBrace) {
                let block = self.parse_static_block(start)?;
                members.push(ClassMember {
                    kind: ClassMemberKind::StaticBlock,
                    is_static: true,
                    key: PropKey::Name(Rc::from(Vec::new())),
                    value: Some(block),
                    span: self.span_from(start),
                });
                continue;
            }
            let mut is_async = false;
            let mut is_generator = false;
            let mut accessor: Option<bool> = None;
            if self.is_kw("async") {
                let next = self.peek()?;
                if !next.newline_before
                    && !next.is(Punct::LParen)
                    && !next.is(Punct::Eq)
                    && !next.is(Punct::Semicolon)
                    && !next.is(Punct::RBrace)
                {
                    self.advance()?;
                    is_async = true;
                }
            }
            if self.eat(Punct::Star)? {
                is_generator = true;
            }
            if !is_async && !is_generator && (self.is_kw("get") || self.is_kw("set")) {
                let next = self.peek()?;
                let ends_field = next.is(Punct::LParen)
                    || next.is(Punct::Eq)
                    || next.is(Punct::Semicolon)
                    || next.is(Punct::RBrace)
                    || (next.is(Punct::Star) && next.newline_before);
                if !ends_field {
                    accessor = Some(self.is_kw("get"));
                    self.advance()?;
                }
            }
            let key_start = self.start();
            let (key, _ident) = self.parse_property_key()?;
            let key_name = match &key {
                PropKey::Name(n) => Some(String::from_utf16_lossy(n)),
                _ => None,
            };
            if let PropKey::Private(n) = &key
                && &**n == "constructor"
            {
                return self.error("`#constructor` is not allowed", key_start);
            }
            let is_method =
                self.is(Punct::LParen) || is_async || is_generator || accessor.is_some();
            if is_method {
                let kind = match accessor {
                    Some(true) => FunctionKind::Getter,
                    Some(false) => FunctionKind::Setter,
                    None => FunctionKind::Method,
                };
                let is_ctor = !is_static && key_name.as_deref() == Some("constructor");
                if is_ctor {
                    if kind != FunctionKind::Method || is_async || is_generator {
                        return self
                            .error("class constructor may not be a special method", key_start);
                    }
                    if constructor.is_some() {
                        return self.error("duplicate class constructor", key_start);
                    }
                    let ck = if derived {
                        FunctionKind::DerivedConstructor
                    } else {
                        FunctionKind::ClassConstructor
                    };
                    constructor = Some(self.parse_method(start, ck, false, false, true)?);
                    continue;
                }
                if is_static && key_name.as_deref() == Some("prototype") {
                    return self.error("static `prototype` method", key_start);
                }
                if let PropKey::Private(n) = &key {
                    let pk = match (kind, is_static) {
                        (FunctionKind::Getter, false) => PrivateKind::Getter,
                        (FunctionKind::Setter, false) => PrivateKind::Setter,
                        (FunctionKind::Getter, true) => PrivateKind::StaticGetter,
                        (FunctionKind::Setter, true) => PrivateKind::StaticSetter,
                        _ => PrivateKind::Method,
                    };
                    self.declare_private(n, pk, key_start)?;
                }
                let f = self.parse_method(start, kind, is_async, is_generator, true)?;
                members.push(ClassMember {
                    kind: match kind {
                        FunctionKind::Getter => ClassMemberKind::Getter,
                        FunctionKind::Setter => ClassMemberKind::Setter,
                        _ => ClassMemberKind::Method,
                    },
                    is_static,
                    key,
                    value: Some(f),
                    span: self.span_from(start),
                });
                continue;
            }
            // Field.
            if key_name.as_deref() == Some("constructor")
                || (is_static && key_name.as_deref() == Some("prototype"))
            {
                return self.error("invalid field name", key_start);
            }
            if let PropKey::Private(n) = &key {
                self.declare_private(n, PrivateKind::Field, key_start)?;
            }
            let value = if self.is(Punct::Eq) {
                let init_start = self.start();
                self.advance()?;
                Some(self.parse_field_initializer(init_start)?)
            } else {
                None
            };
            self.semicolon_class_field()?;
            members.push(ClassMember {
                kind: ClassMemberKind::Field,
                is_static,
                key,
                value,
                span: self.span_from(start),
            });
        }
        Ok((constructor, members))
    }

    fn semicolon_class_field(&mut self) -> Result<(), SyntaxError> {
        if self.eat(Punct::Semicolon)? || self.is(Punct::RBrace) || self.tok.newline_before {
            return Ok(());
        }
        self.unexpected()
    }

    fn declare_private(
        &mut self,
        name: &Name,
        kind: PrivateKind,
        at: u32,
    ) -> Result<(), SyntaxError> {
        let Some(scope) = self.private_scopes.last_mut() else {
            return Ok(());
        };
        if let Some(prev) = scope.declared.get(name).copied() {
            let combined = match (prev, kind) {
                (PrivateKind::Getter, PrivateKind::Setter)
                | (PrivateKind::Setter, PrivateKind::Getter) => Some(PrivateKind::Accessor),
                (PrivateKind::StaticGetter, PrivateKind::StaticSetter)
                | (PrivateKind::StaticSetter, PrivateKind::StaticGetter) => {
                    Some(PrivateKind::Accessor)
                }
                _ => None,
            };
            match combined {
                Some(c) => {
                    scope.declared.insert(name.clone(), c);
                    return Ok(());
                }
                None => return self.error(format!("duplicate private name #{name}"), at),
            }
        }
        scope.declared.insert(name.clone(), kind);
        Ok(())
    }

    const fn initializer_ctx(&self) -> Ctx {
        Ctx {
            strict: true,
            in_function: true,
            yield_kw: false,
            await_kw: false,
            module: self.ctx.module,
            return_ok: false,
            super_prop: true,
            super_call: false,
            new_target: true,
            class_field: true,
            static_block: false,
            no_in: false,
            in_params: false,
        }
    }

    fn parse_field_initializer(&mut self, start: u32) -> Result<Rc<Function>, SyntaxError> {
        let ctx = self.initializer_ctx();
        let outer_await = self.ctx.await_kw || self.ctx.static_block;
        let saved = self.enter_function(ctx);
        // `await` stays reserved inside an initializer nested in an async context.
        self.ctx.static_block = outer_await;
        let result = self.parse_assignment();
        let flags = self.leave_function(saved, false);
        let e = result?;
        let span = e.span();
        Ok(Rc::new(Function {
            name: None,
            params: Vec::new(),
            body: vec![Stmt::Return(Some(Box::new(e)), span)],
            kind: FunctionKind::ClassInitializer,
            is_async: false,
            is_generator: false,
            strict: true,
            simple_params: true,
            expression_body: true,
            has_direct_eval: flags.has_direct_eval,
            uses_arguments: flags.uses_arguments,
            span: self.span_from(start),
        }))
    }

    fn parse_static_block(&mut self, start: u32) -> Result<Rc<Function>, SyntaxError> {
        let mut ctx = self.initializer_ctx();
        ctx.static_block = true;
        let saved = self.enter_function(ctx);
        let result = (|| {
            self.expect(Punct::LBrace)?;
            let mut body = Vec::new();
            while !self.is(Punct::RBrace) {
                body.push(self.parse_statement_list_item()?);
            }
            self.advance()?;
            Ok(body)
        })();
        let flags = self.leave_function(saved, false);
        let body = result?;
        Ok(Rc::new(Function {
            name: None,
            params: Vec::new(),
            body,
            kind: FunctionKind::ClassInitializer,
            is_async: false,
            is_generator: false,
            strict: true,
            simple_params: true,
            expression_body: false,
            has_direct_eval: flags.has_direct_eval,
            uses_arguments: flags.uses_arguments,
            span: self.span_from(start),
        }))
    }
}
