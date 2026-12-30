//! Functions, arrow functions, methods and classes.

use super::{
    Ctx, FnFlags, Logged, Parser, PrivateKind, PrivateScope, ScopeKind, is_strict_reserved, skip,
};
use crate::ast::{
    Class, ClassMember, ClassMemberKind, Expr, Function, FunctionKind, Name, Param, Pattern,
    PropKey, Stmt,
};
use crate::lexer::{Punct, Span, SyntaxError, TokenKind};

/// A lazy function whose skip record is written, waiting for its arena record (see
/// [`Parser::make_lazy`]).
struct PendingLazy {
    offset: u32,
    ctx: Ctx,
    outer_static_block: bool,
    length: u32,
    nested: (u32, u32),
}

struct Saved<'a> {
    ctx: Ctx,
    labels: Vec<super::Label<'a>>,
    breakable: u32,
    iteration: u32,
    cover: Option<u32>,
    yield_pos: Option<u32>,
    await_ident: Option<u32>,
    children: usize,
}

impl<'a> Parser<'a> {
    fn enter_function(&mut self, ctx: Ctx) -> Saved<'a> {
        let saved = Saved {
            ctx: self.ctx,
            labels: std::mem::take(&mut self.labels),
            breakable: self.breakable,
            iteration: self.iteration,
            cover: self.cover_init_error.take(),
            yield_pos: self.yield_await_pos.take(),
            await_ident: self.await_ident_pos.take(),
            children: self.arena.skip().len(),
        };
        self.ctx = ctx;
        self.breakable = 0;
        self.iteration = 0;
        let mark = self.ref_log.len();
        self.fn_flags.push(FnFlags {
            body_mark: mark,
            refs_start: mark,
            inner_start: self.inner_log.len(),
            ..FnFlags::default()
        });
        self.push_scope(ScopeKind::Function);
        saved
    }

    /// Closes a function; `start` is an arrow function's start (its parameters were parsed
    /// before it was known to be one).
    fn leave_function(&mut self, saved: Saved<'a>, is_arrow: bool, start: u32) -> FnFlags {
        let mut flags = self.fn_flags.last().copied().unwrap_or_default();
        flags.refs_start = self.close_refs(&flags, is_arrow, start);
        self.close_inner(&flags, is_arrow, start);
        self.pop_scope();
        self.fn_flags.pop();
        if let Some(parent) = self.fn_flags.last_mut() {
            parent.dynamic |= flags.dynamic || flags.has_direct_eval;
            if is_arrow {
                parent.has_direct_eval |= flags.has_direct_eval;
                parent.uses_arguments |= flags.uses_arguments;
            }
        }
        self.ctx = saved.ctx;
        self.labels = saved.labels;
        self.breakable = saved.breakable;
        self.iteration = saved.iteration;
        self.cover_init_error = saved.cover;
        self.yield_await_pos = saved.yield_pos;
        self.await_ident_pos = saved.await_ident;
        self.children_mark = saved.children;
        flags
    }

    /// `function` / `async function` / generator declarations.
    pub fn parse_function_declaration(
        &mut self,
        default_export: bool,
        _list_item: bool,
    ) -> Result<Stmt<'a>, SyntaxError> {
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

    pub fn parse_function_expression(&mut self, is_async: bool) -> Result<Expr<'a>, SyntaxError> {
        let start = self.start();
        if is_async {
            self.advance()?;
        }
        self.expect_kw("function")?;
        let is_generator = self.eat(Punct::Star)?;
        let name = if let TokenKind::Identifier { name, .. } = &self.tok.kind {
            let name: Name<'a> = *name;
            let span = self.tok.span;
            // The name is checked in the function's own yield/await context.
            let saved = self.ctx;
            self.ctx.yield_kw = is_generator;
            self.ctx.await_kw = is_async || self.ctx.module;
            self.ctx.static_block = false;
            let r = self.check_identifier(name.0, span.start, true);
            self.ctx = saved;
            r?;
            self.advance()?;
            Some((name, span))
        } else {
            None
        };
        self.fn_expr = Some(start);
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
        name: Option<(Name<'a>, Span)>,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
    ) -> Result<&'a Function<'a>, SyntaxError> {
        self.parse_function_rest_lazy(start, name, kind, is_async, is_generator, true)
    }

    fn parse_function_rest_lazy(
        &mut self,
        start: u32,
        name: Option<(Name<'a>, Span)>,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
        lazy_ok: bool,
    ) -> Result<&'a Function<'a>, SyntaxError> {
        // A function expression called at once (or a factory passed to one) is compiled with
        // its caller instead of lazily, so it is not parsed twice.
        let expr_start = self.fn_expr.take();
        let eager_arg = expr_start.is_some() && self.eager_fn == expr_start;
        let offset = self.tok.span.start;
        if let Some(f) = self.skip_lazy(offset)? {
            return Ok(f);
        }
        let outer = self.ctx;
        let ctx = self.function_ctx(kind, is_async, is_generator);
        let mark = self.arena.mark();
        let private_refs = self.private_scopes.last().map_or(0, |p| p.referenced.len());
        let saved = self.enter_function(ctx);
        let result = self.parse_params_and_body(start, name, kind, is_async, is_generator);
        let flags = self.leave_function(saved, false, 0);
        let mut f = result?;
        f.has_direct_eval = flags.has_direct_eval;
        f.uses_arguments = flags.uses_arguments;
        let eager = expr_start.is_some_and(|s| eager_arg || self.invoked(s));
        if lazy_ok
            && !eager
            && let Some(pending) = self.make_lazy(&mut f, offset, outer, false, &flags)
        {
            // Its record and references are outside the arena, so the body can go first.
            self.release_body(mark, private_refs, flags.refs_start)?;
            self.finish_lazy(&mut f, &pending);
        }
        self.attach_parsed(&mut f, &flags);
        Ok(self.register_lazy(f))
    }

    /// Whether the function expression that starts at `start` and just closed is called at
    /// once: `function () {...}(...)`, or parenthesized and followed by `(`, `.call(` or
    /// `.apply(`. A heuristic (as in other engines): a wrong guess only costs compiling a
    /// function before it is called, or parsing it twice.
    fn invoked(&self, start: u32) -> bool {
        if self.is(Punct::LParen) {
            return true;
        }
        if !self.is(Punct::RParen) {
            return false;
        }
        let src = self.lx.source().as_bytes();
        let before = src[..start as usize]
            .iter()
            .rev()
            .find(|b| !b.is_ascii_whitespace());
        if before != Some(&b'(') {
            return false;
        }
        let after = src.get(self.tok.span.end as usize..).unwrap_or_default();
        let skip = after.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let after = &after[skip..];
        after.starts_with(b"(") || after.starts_with(b".call(") || after.starts_with(b".apply(")
    }

    /// Drops the tree of a lazy function's body (everything the arena got since `mark`): the
    /// function keeps only its header, its lazy data lives outside the arena, and the token
    /// after it is scanned again. Kept when a private name referenced inside is not a slice of
    /// the source (an escaped name, decoded into the arena).
    fn release_body(
        &mut self,
        mark: crate::arena::Mark,
        private_refs: usize,
        refs_start: usize,
    ) -> Result<(), SyntaxError> {
        let src = self.lx.source();
        let (base, end) = (src.as_ptr() as usize, src.as_ptr() as usize + src.len());
        let in_source = |n: &Name<'a>| {
            let p = n.as_ptr() as usize;
            p >= base && p + n.len() <= end
        };
        // Its outward references stay logged for the enclosing function: each must be a slice
        // of the source or a static name, not text in the arena being released.
        let is_static = |n: &str| {
            crate::bytecode::STATIC_NAMES
                .iter()
                .any(|s| s.as_ptr() == n.as_ptr())
        };
        if self.ref_log[refs_start.min(self.ref_log.len())..]
            .iter()
            .any(|e| !in_source(&Name(e.name())) && !is_static(e.name()))
        {
            return Ok(());
        }
        if let Some(p) = self.private_scopes.last()
            && p.referenced[private_refs.min(p.referenced.len())..]
                .iter()
                .any(|(n, _)| !in_source(n))
        {
            return Ok(());
        }
        // SAFETY: nothing allocated since `mark` is referenced any more: the body's nodes were
        // dropped from `f`, its lazy data (`Rc`s) and names that stay (private references and
        // logged references, checked above) are outside the arena, the parser's scopes for the body were popped,
        // and the lookahead token (which may hold decoded text) is scanned again below.
        unsafe { self.arena.release(mark) };
        self.lx.seek(self.prev_end as usize);
        self.tok = self.lx.next_token()?;
        Ok(())
    }

    /// Replaces the closing function's entries in the reference log with its outward
    /// references (what the capture analysis's `Refs` hold): its names, minus those it
    /// declares (parameter expressions see only the parameters), minus a non-arrow function's
    /// hidden names. A function with `eval` or `with` keeps every entry. Returns where its
    /// entries start.
    fn close_refs(&mut self, flags: &FnFlags, is_arrow: bool, start: u32) -> usize {
        let len = self.ref_log.len();
        let begin = if is_arrow {
            // The parameters were logged in the enclosing function, from `start` on.
            let mut i = flags.body_mark.min(len);
            while i > 0 && self.ref_log[i - 1].at >= start {
                i -= 1;
            }
            i
        } else {
            flags.refs_start.min(len)
        };
        if flags.dynamic || flags.has_direct_eval {
            return begin;
        }
        let body = flags.body_mark.clamp(begin, len);
        let Some(scope) = self.scopes.last() else {
            return begin;
        };
        let at = self.ref_log.get(begin).map_or(start, |e| e.at);
        let declared = |n: &'a str, in_body: bool| {
            let name = Name(n);
            scope.params.contains(&name)
                || (in_body && (scope.vars.contains(&name) || scope.lexical.contains(&name)))
                || (!is_arrow && crate::bytecode::STATIC_NAMES.contains(&n))
        };
        // Each distinct name once (a probe table of kept entries, keyed by a hash of the
        // text), with where it occurs: bit 0 in the parameters, bit 1 in the body.
        let mut size = 16;
        while size < 2 * (len - begin) {
            size *= 2;
        }
        let mut table = std::mem::take(&mut self.ref_dedupe);
        table.clear();
        table.resize(size, u32::MAX);
        let mut seen = std::mem::take(&mut self.ref_seen);
        seen.clear();
        let mut w = begin;
        for r in begin..len {
            let n = self.ref_log[r].name();
            let bit = if r >= body { 2 } else { 1 };
            let mut h = n.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            });
            loop {
                #[allow(clippy::cast_possible_truncation)] // Masked to the table size.
                let slot = (h as usize) & (size - 1);
                match table[slot] {
                    u32::MAX => {
                        table[slot] = u32::try_from(w - begin).unwrap_or(u32::MAX - 1);
                        self.ref_log[w] = Logged::new(at, n);
                        seen.push(bit);
                        w += 1;
                        break;
                    }
                    k if self.ref_log[begin + k as usize].name() == n => {
                        seen[k as usize] |= bit;
                        break;
                    }
                    _ => h = h.wrapping_add(1),
                }
            }
        }
        let mut kept = begin;
        for r in begin..w {
            let (n, bits) = (self.ref_log[r].name(), seen[r - begin]);
            let outward =
                (bits & 1 != 0 && !declared(n, false)) || (bits & 2 != 0 && !declared(n, true));
            if outward {
                self.ref_log[kept] = self.ref_log[r];
                kept += 1;
            }
        }
        self.ref_log.truncate(kept);
        self.ref_dedupe = table;
        self.ref_seen = seen;
        begin
    }

    /// Collects the closing function's captures (its nested functions' outward references,
    /// distinct) in [`Parser::names_scratch`], and passes its own outward references on to
    /// the enclosing function's.
    pub(super) fn close_inner(&mut self, flags: &FnFlags, is_arrow: bool, start: u32) {
        let len = self.inner_log.len();
        let mut begin = flags.inner_start.min(len);
        if is_arrow {
            while begin > 0 && self.inner_log[begin - 1].at >= start {
                begin -= 1;
            }
        }
        self.names_scratch.clear();
        let mut size = 16;
        while size < 2 * (len - begin) {
            size *= 2;
        }
        let table = &mut self.ref_dedupe;
        table.clear();
        table.resize(size, u32::MAX);
        for r in begin..len {
            let n = self.inner_log[r].name();
            let mut h = n.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            });
            loop {
                #[allow(clippy::cast_possible_truncation)] // Masked to the table size.
                let slot = (h as usize) & (size - 1);
                match table[slot] {
                    u32::MAX => {
                        table[slot] =
                            u32::try_from(self.names_scratch.len()).unwrap_or(u32::MAX - 1);
                        self.names_scratch.push(n);
                        break;
                    }
                    k if self.names_scratch[k as usize] == n => break,
                    _ => h = h.wrapping_add(1),
                }
            }
        }
        self.inner_log.truncate(begin);
        if !(flags.dynamic || flags.has_direct_eval) {
            let outward = &self.ref_log[flags.refs_start.min(self.ref_log.len())..];
            self.inner_log.extend_from_slice(outward);
        }
    }

    /// Keeps the references collected for a function compiled from this tree (one that is
    /// not lazy and has no `eval` or `with`); call right after closing it.
    fn attach_parsed(&mut self, f: &mut Function<'a>, flags: &FnFlags) {
        if f.lazy.is_some() || f.has_direct_eval || flags.dynamic || flags.has_direct_eval {
            return;
        }
        let outward = &self.ref_log[flags.refs_start.min(self.ref_log.len())..];
        let mut names = std::mem::take(&mut self.names_out);
        names.clear();
        names.extend(outward.iter().map(|e| e.name()));
        let outward = self.arena.alloc_slice(&names);
        let inner = self.arena.alloc_slice(&self.names_scratch);
        self.names_out = names;
        f.parsed = Some(self.alloc(crate::ast::ParsedRefs { outward, inner }));
    }

    /// Drops a checked function's parameters and body when lazy compilation applies, and
    /// writes its skip record (its nested functions' records are already in the arena's skip
    /// buffer, from `children_mark` on). Its references are left in `source_names` and
    /// `extra_names` for [`Self::finish_lazy`], which makes its record in the arena once the
    /// body may have been released.
    fn make_lazy(
        &mut self,
        f: &mut Function<'a>,
        offset: u32,
        ctx: Ctx,
        outer_static_block: bool,
        flags: &FnFlags,
    ) -> Option<PendingLazy> {
        if !self.options.lazy
            || f.has_direct_eval
            || flags.dynamic
            || self.reparse_offset == Some(offset)
        {
            return None;
        }
        let src = self.lx.source();
        let (base, end) = (src.as_ptr() as usize, src.as_ptr() as usize + src.len());
        let in_source = |n: &str| {
            let p = n.as_ptr() as usize;
            (p >= base && p + n.len() <= end).then(|| crate::bytecode::SourceName {
                start: u32::try_from(p - base).unwrap_or(u32::MAX - 2),
                len: u32::try_from(n.len()).unwrap_or(0),
            })
        };
        self.source_names.clear();
        self.extra_names.clear();
        for n in self.ref_log[flags.refs_start.min(self.ref_log.len())..]
            .iter()
            .map(|e| e.name())
        {
            let sn = in_source(n).unwrap_or_else(|| {
                if let Some(i) = crate::bytecode::STATIC_NAMES.iter().position(|s| *s == n) {
                    crate::bytecode::SourceName {
                        start: u32::MAX,
                        len: u32::try_from(i).unwrap_or(0),
                    }
                } else {
                    self.extra_names.push(n);
                    crate::bytecode::SourceName {
                        start: u32::MAX - 1,
                        len: u32::try_from(self.extra_names.len() - 1).unwrap_or(0),
                    }
                }
            });
            self.source_names.push(sn);
        }
        #[cfg(debug_assertions)]
        self.check_refs(f);
        let length = u32::try_from(
            f.params
                .iter()
                .take_while(|p| !p.rest && !matches!(p.pattern, crate::ast::Pattern::Assign(..)))
                .count(),
        )
        .unwrap_or(0);
        let header = skip::Header {
            offset,
            span: f.span,
            ctx,
            is_async: f.is_async,
            is_generator: f.is_generator,
            strict: f.strict,
            uses_arguments: f.uses_arguments,
            outer_static_block,
            simple_params: f.simple_params,
            kind: f.kind,
            length,
            name: f.name.map(|n| {
                in_source(n.0).map_or(skip::Name::Text(n.0), |s| {
                    skip::Name::Source(s.start, s.len)
                })
            }),
        };
        let mut buf = self.arena.skip();
        let nested = self.children_mark.min(buf.len());
        let range = (
            u32::try_from(nested).unwrap_or(u32::MAX),
            u32::try_from(buf.len()).unwrap_or(u32::MAX),
        );
        skip::write(
            &mut buf,
            nested,
            &header,
            &self.source_names,
            &self.extra_names,
        );
        f.params = &[];
        f.body = &[];
        Some(PendingLazy {
            offset,
            ctx,
            outer_static_block,
            length,
            nested: range,
        })
    }

    /// Makes the arena record of a function [`Self::make_lazy`] made lazy.
    fn finish_lazy(&self, f: &mut Function<'a>, p: &PendingLazy) {
        let lazy = crate::ast::LazyFunction {
            name: f.name,
            kind: f.kind,
            is_async: f.is_async,
            is_generator: f.is_generator,
            strict: f.strict,
            uses_arguments: f.uses_arguments,
            span: f.span,
            offset: p.offset,
            ctx: p.ctx,
            outer_static_block: p.outer_static_block,
            simple_params: f.simple_params,
            length: p.length,
            refs: self.arena.alloc_slice(&self.source_names),
            refs_extra: self.arena.alloc_slice(&self.extra_names),
            skip: p.nested,
        };
        f.lazy = Some(self.alloc(lazy));
    }

    /// Debug builds: the references collected while parsing (in `source_names` and
    /// `extra_names`) include every name the capture analysis finds by walking the function.
    #[cfg(debug_assertions)]
    fn check_refs(&mut self, f: &Function<'a>) {
        let tree = self.alloc(*f);
        let (src, arena) = (self.lx.source(), self.arena);
        let collected: std::collections::BTreeSet<&str> = self
            .source_names
            .iter()
            .map(|n| match n.start {
                u32::MAX => crate::bytecode::STATIC_NAMES[n.len as usize],
                s if s == u32::MAX - 1 => self.extra_names[n.len as usize],
                s => &src[s as usize..(s + n.len) as usize],
            })
            .collect();
        let spare = &mut self.spare_analysis;
        let analysis = self.analysis.get_or_insert_with(|| {
            crate::compiler::analysis::Analysis::with_parts(src, arena, spare.take())
        });
        analysis.forget();
        let walked = analysis.refs(tree);
        assert!(!walked.has_eval(), "a lazy function without eval or with");
        for n in walked.names(src) {
            assert!(
                collected.contains(n),
                "reference `{n}` of the function at {} not collected while parsing (collected: {collected:?})",
                f.span.start
            );
        }
    }

    /// Moves a parsed function into the arena.
    fn register_lazy(&self, f: Function<'a>) -> &'a Function<'a> {
        self.alloc(f)
    }

    /// When parsing a function again, a nested lazy function starting at `offset` is taken
    /// from its skip record without parsing it again. Damaged skip data parses it instead.
    fn skip_lazy(&mut self, offset: u32) -> Result<Option<&'a Function<'a>>, SyntaxError> {
        let Ok(i) = self.skip.binary_search_by_key(&offset, |e| e.offset) else {
            return Ok(None);
        };
        let e = self.skip[i];
        let (src, arena) = (self.lx.source(), self.arena);
        let mut extra = std::mem::take(&mut self.extra_names);
        extra.clear();
        let lazy = {
            let buf = arena.skip();
            skip::read(&buf, e, src, &mut self.source_names, |t| {
                extra.push(arena.alloc_str(t));
                u32::try_from(extra.len() - 1).unwrap_or(0)
            })
            .filter(|h| {
                let end = h.span.end as usize;
                h.offset == offset
                    && h.span.end > offset
                    && end <= src.len()
                    && src.is_char_boundary(end)
            })
            .map(|h| crate::ast::LazyFunction {
                name: h.name.map(|n| match n {
                    skip::Name::Source(s, len) => Name(&src[s as usize..(s + len) as usize]),
                    skip::Name::Text(t) => Name(arena.alloc_str(t)),
                }),
                kind: h.kind,
                is_async: h.is_async,
                is_generator: h.is_generator,
                strict: h.strict,
                uses_arguments: h.uses_arguments,
                span: h.span,
                offset,
                ctx: h.ctx,
                outer_static_block: h.outer_static_block,
                simple_params: h.simple_params,
                length: h.length,
                refs: &[],
                refs_extra: &[],
                skip: e.nested,
            })
        };
        let Some(mut lazy) = lazy else {
            self.extra_names = extra;
            return Ok(None);
        };
        lazy.refs = arena.alloc_slice(&self.source_names);
        lazy.refs_extra = arena.alloc_slice(&extra);
        self.extra_names = extra;
        let lazy = self.alloc(lazy);
        // What the parse logged from its start on (an arrow function's parameters) is in its
        // record; its references count as the enclosing function's, as if it had been parsed.
        while self.ref_log.last().is_some_and(|e| e.at >= offset) {
            self.ref_log.pop();
        }
        while self.inner_log.last().is_some_and(|e| e.at >= offset) {
            self.inner_log.pop();
        }
        for (_, n) in lazy.ref_entries(src) {
            self.ref_log.push(Logged::new(offset, n));
            self.inner_log.push(Logged::new(offset, n));
        }
        let end = lazy.span.end;
        self.lx.seek(end as usize);
        self.tok = self.lx.next_token()?;
        self.prev_end = end;
        Ok(Some(self.lazy_header(lazy)))
    }

    /// The tree node of a lazy function from an earlier parse.
    fn lazy_header(&self, lazy: &'a crate::ast::LazyFunction<'a>) -> &'a Function<'a> {
        let f = Function {
            name: lazy.name,
            params: &[],
            body: &[],
            kind: lazy.kind,
            is_async: lazy.is_async,
            is_generator: lazy.is_generator,
            strict: lazy.strict,
            simple_params: lazy.simple_params,
            expression_body: false,
            has_direct_eval: false,
            uses_arguments: lazy.uses_arguments,
            span: lazy.span,
            lazy: Some(lazy),
            parsed: None,
        };
        self.alloc(f)
    }

    pub(super) fn parse_params(&mut self) -> Result<Vec<Param<'a>>, SyntaxError> {
        self.expect(Punct::LParen)?;
        self.ctx.in_params = true;
        let result = (|| {
            let mut params = self.take_vec();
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
        params: &[Param<'a>],
        allow_duplicates: bool,
        recheck_names: bool,
    ) -> Result<(), SyntaxError> {
        let mut names = std::mem::take(&mut self.name_scratch);
        names.clear();
        for p in params {
            p.pattern.bound_names(&mut names);
        }
        let r = self.check_param_names(&names, allow_duplicates, recheck_names);
        self.name_scratch = names;
        r
    }

    fn check_param_names(
        &mut self,
        names: &[(Name<'a>, Span)],
        allow_duplicates: bool,
        recheck_names: bool,
    ) -> Result<(), SyntaxError> {
        let repeat = if allow_duplicates && !self.ctx.strict {
            None
        } else {
            crate::ast::first_repeat(names)
        };
        for (i, (n, s)) in names.iter().enumerate() {
            if recheck_names {
                self.check_identifier(n.0, s.start, true)?;
            }
            if repeat == Some(i) {
                return self.error(format!("duplicate parameter `{n}`"), s.start);
            }
            if let Some(scope) = self.scopes.last_mut() {
                scope.params.insert(*n);
            }
        }
        Ok(())
    }

    fn parse_params_and_body(
        &mut self,
        start: u32,
        name: Option<(Name<'a>, Span)>,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
    ) -> Result<Function<'a>, SyntaxError> {
        let params = if kind == FunctionKind::ClassInitializer {
            Vec::new()
        } else {
            self.parse_params()?
        };
        let body_mark = self.ref_log.len();
        if let Some(f) = self.fn_flags.last_mut() {
            f.body_mark = body_mark;
        }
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
        let mut body = self.take_vec();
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
            self.grown(&body);
            body.push(self.parse_statement_list_item()?);
        }
        self.advance()?;
        Ok(Function {
            name: name.map(|(n, _)| n),
            params: self.slice(params),
            body: self.slice(body),
            kind,
            is_async,
            is_generator,
            strict: self.ctx.strict,
            simple_params: simple,
            expression_body: false,
            has_direct_eval: false,
            uses_arguments: false,
            span: self.span_from(start),
            lazy: None,
            parsed: None,
        })
    }

    /// Parses the whole source as the body of a function with these parameters.
    pub fn parse_whole_function_body(
        &mut self,
        parameters: &[&str],
    ) -> Result<Function<'a>, SyntaxError> {
        let ctx = self.function_ctx(FunctionKind::Normal, false, false);
        let saved = self.enter_function(ctx);
        let params: Vec<_> = parameters
            .iter()
            .map(|name| Param {
                pattern: Pattern::Ident(self.name_str(name), Span::new(0, 0)),
                rest: false,
            })
            .collect();
        self.check_params(&params, false, false)?;
        let mut body = self.take_vec();
        self.parse_directives(&mut body)?;
        while !matches!(self.tok.kind, TokenKind::Eof) {
            self.grown(&body);
            body.push(self.parse_statement_list_item()?);
        }
        let strict = self.ctx.strict;
        let flags = self.leave_function(saved, false, 0);
        let mut f = Function {
            name: None,
            params: self.slice(params),
            body: self.slice(body),
            kind: FunctionKind::Normal,
            is_async: false,
            is_generator: false,
            strict,
            simple_params: true,
            expression_body: false,
            has_direct_eval: flags.has_direct_eval,
            uses_arguments: flags.uses_arguments,
            span: Span::new(0, u32::try_from(self.source().len()).unwrap_or(u32::MAX)),
            lazy: None,
            parsed: None,
        };
        self.attach_parsed(&mut f, &flags);
        Ok(f)
    }

    /// Parses an arrow function body after `=>` (the current token).
    pub fn parse_arrow_function(
        &mut self,
        start: u32,
        params: Vec<Param<'a>>,
        is_async: bool,
        _single: bool,
    ) -> Result<Expr<'a>, SyntaxError> {
        if self.tok.newline_before {
            return self.error("line break before `=>`", self.start());
        }
        // A direct eval in the parameters belongs to the arrow (they were parsed as the
        // enclosing function's expression).
        let arrow_at = self.start();
        let params_eval = self
            .direct_evals
            .iter()
            .rev()
            .take_while(|&&p| p >= start)
            .any(|&p| p < arrow_at);
        self.expect(Punct::Arrow)?;
        if let Some(f) = self.skip_lazy(start)? {
            if let Some(parent) = self.fn_flags.last_mut() {
                parent.uses_arguments |= f.uses_arguments;
            }
            return Ok(Expr::Arrow(f));
        }
        let outer = self.ctx;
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
            let mut body = self.take_vec();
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
                    self.grown(&body);
                    body.push(self.parse_statement_list_item()?);
                }
                self.advance()?;
            } else {
                expression_body = true;
                let e = self.parse_assignment()?;
                let span = e.span();
                body.push(Stmt::Return(Some(self.alloc(e)), span));
            }
            Ok(Function {
                name: None,
                params: self.slice(params),
                body: self.slice(body),
                kind: FunctionKind::Arrow,
                is_async,
                is_generator: false,
                strict: self.ctx.strict,
                simple_params: simple,
                expression_body,
                has_direct_eval: false,
                uses_arguments: false,
                span: self.span_from(start),
                lazy: None,
                parsed: None,
            })
        })();
        let flags = self.leave_function(saved, true, start);
        let mut f = result?;
        f.has_direct_eval = flags.has_direct_eval || params_eval;
        f.uses_arguments = flags.uses_arguments;
        if let Some(pending) = self.make_lazy(&mut f, start, outer, outer_static_block, &flags) {
            self.finish_lazy(&mut f, &pending);
        }
        self.attach_parsed(&mut f, &flags);
        Ok(Expr::Arrow(self.register_lazy(f)))
    }

    /// Parses a method's parameters and body (the key was already parsed).
    pub fn parse_method(
        &mut self,
        start: u32,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
        in_class: bool,
    ) -> Result<&'a Function<'a>, SyntaxError> {
        self.parse_function_rest_lazy(start, None, kind, is_async, is_generator, !in_class)
    }

    pub fn parse_class_declaration(
        &mut self,
        default_export: bool,
    ) -> Result<Stmt<'a>, SyntaxError> {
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

    pub fn parse_class_expression(&mut self) -> Result<Expr<'a>, SyntaxError> {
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
        name: Option<Name<'a>>,
    ) -> Result<&'a Class<'a>, SyntaxError> {
        let saved_strict = self.ctx.strict;
        self.ctx.strict = true;
        let result = self.parse_class_inner(start, name);
        self.ctx.strict = saved_strict;
        result
    }

    fn parse_class_inner(
        &mut self,
        start: u32,
        name: Option<Name<'a>>,
    ) -> Result<&'a Class<'a>, SyntaxError> {
        crate::stack::check(start)?;
        let super_class = if self.eat_kw("extends")? {
            Some({
                let v = self.parse_lhs_for_heritage()?;
                self.alloc(v)
            })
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
        Ok(self.alloc(Class {
            name,
            super_class,
            constructor,
            members: self.slice(members),
            span: self.span_from(start),
        }))
    }

    fn parse_lhs_for_heritage(&mut self) -> Result<Expr<'a>, SyntaxError> {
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

    fn parse_assignment_no_arrow_lhs(&mut self) -> Result<Expr<'a>, SyntaxError> {
        self.parse_lhs()
    }

    #[allow(clippy::too_many_lines)]
    fn parse_class_body(
        &mut self,
        derived: bool,
    ) -> Result<(Option<&'a Function<'a>>, Vec<ClassMember<'a>>), SyntaxError> {
        let mut constructor = None;
        let mut members = self.take_vec();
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
            let first = start;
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
                    key: PropKey::Name(&[]),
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
            // Whether the key is the literal name `text` (compared as UTF-16, no copy).
            let key_is = |text: &str| match &key {
                PropKey::Name(n) => n.iter().copied().eq(text.encode_utf16()),
                _ => false,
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
                let is_ctor = !is_static && key_is("constructor");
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
                if is_static && key_is("prototype") {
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
            if key_is("constructor") || (is_static && key_is("prototype")) {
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
                span: self.span_from(first),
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
        name: &Name<'a>,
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
                    scope.declared.insert(*name, c);
                    return Ok(());
                }
                None => return self.error(format!("duplicate private name #{name}"), at),
            }
        }
        scope.declared.insert(*name, kind);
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

    fn parse_field_initializer(&mut self, start: u32) -> Result<&'a Function<'a>, SyntaxError> {
        let ctx = self.initializer_ctx();
        let outer_await = self.ctx.await_kw || self.ctx.static_block;
        let saved = self.enter_function(ctx);
        // `await` stays reserved inside an initializer nested in an async context.
        self.ctx.static_block = outer_await;
        let result = self.parse_assignment();
        let flags = self.leave_function(saved, false, 0);
        let e = result?;
        let span = e.span();
        let mut f = Function {
            name: None,
            params: self.slice(Vec::new()),
            body: {
                let v = vec![Stmt::Return(Some(self.alloc(e)), span)];
                self.slice(v)
            },
            kind: FunctionKind::ClassInitializer,
            is_async: false,
            is_generator: false,
            strict: true,
            simple_params: true,
            expression_body: true,
            has_direct_eval: flags.has_direct_eval,
            uses_arguments: flags.uses_arguments,
            span: self.span_from(start),
            lazy: None,
            parsed: None,
        };
        self.attach_parsed(&mut f, &flags);
        Ok(self.alloc(f))
    }

    fn parse_static_block(&mut self, start: u32) -> Result<&'a Function<'a>, SyntaxError> {
        let mut ctx = self.initializer_ctx();
        ctx.static_block = true;
        let saved = self.enter_function(ctx);
        let result = (|| {
            self.expect(Punct::LBrace)?;
            let mut body = self.take_vec();
            while !self.is(Punct::RBrace) {
                self.grown(&body);
                body.push(self.parse_statement_list_item()?);
            }
            self.advance()?;
            Ok(body)
        })();
        let flags = self.leave_function(saved, false, 0);
        let body = result?;
        let mut f = Function {
            name: None,
            params: self.slice(Vec::new()),
            body: self.slice(body),
            kind: FunctionKind::ClassInitializer,
            is_async: false,
            is_generator: false,
            strict: true,
            simple_params: true,
            expression_body: false,
            has_direct_eval: flags.has_direct_eval,
            uses_arguments: flags.uses_arguments,
            span: self.span_from(start),
            lazy: None,
            parsed: None,
        };
        self.attach_parsed(&mut f, &flags);
        Ok(self.alloc(f))
    }
}
