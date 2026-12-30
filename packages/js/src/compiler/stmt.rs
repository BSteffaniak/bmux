//! Statement compilation and declaration scanning.

use super::pattern::BindMode;
use super::{BindKind, CResult, Compiler, Jump, Route, ScopeKind, places};
use crate::ast::{
    Block, ExportDecl, Expr, ForHead, ForInit, Function, Name, Pattern, Stmt, SwitchCase, VarKind,
};
use crate::bytecode::{Const, Handler, Instr, Reg};

/// `VarDeclaredNames` (recursing through blocks, not functions). With `annex_b`, sloppy
/// block-level function names are included.
pub fn var_declared_names<'s>(body: &'s [Stmt<'s>], annex_b: bool) -> Vec<Name<'s>> {
    let mut out = Vec::new();
    var_declared_names_into(body, annex_b, &mut out);
    out
}

/// [`var_declared_names`] into `out` (emptied first).
pub fn var_declared_names_into<'s>(body: &'s [Stmt<'s>], annex_b: bool, out: &mut Vec<Name<'s>>) {
    out.clear();
    each_var_declared(body, annex_b, &mut |n| out.push(n));
    dedup_names(out);
}

/// Calls `f` with each `VarDeclaredNames` entry of `body` (repeats included).
pub fn each_var_declared<'s>(body: &'s [Stmt<'s>], annex_b: bool, f: &mut dyn FnMut(Name<'s>)) {
    for s in body {
        collect_vars(s, f, annex_b, true);
    }
}

/// Drops repeated names, keeping each first occurrence in order.
fn dedup_names(out: &mut Vec<Name<'_>>) {
    if out.len() <= 32 {
        let mut i = 0;
        while i < out.len() {
            if out[..i].contains(&out[i]) {
                out.remove(i);
            } else {
                i += 1;
            }
        }
    } else {
        let mut seen = std::collections::BTreeSet::new();
        out.retain(|n| seen.insert(*n));
    }
}

fn collect_vars<'s>(s: &'s Stmt<'s>, out: &mut dyn FnMut(Name<'s>), annex_b: bool, top: bool) {
    if crate::stack::low() {
        return;
    }
    match s {
        Stmt::Var {
            kind: VarKind::Var,
            decls,
            ..
        } => {
            for d in *decls {
                d.target.each_bound_name(&mut |n, _| out(n));
            }
        }
        Stmt::If { cons, alt, .. } => {
            collect_vars(cons, out, annex_b, false);
            if let Some(a) = alt {
                collect_vars(a, out, annex_b, false);
            }
        }
        Stmt::Block(b) => {
            for s in b.body {
                collect_vars(s, out, annex_b, false);
            }
        }
        Stmt::For { init, body, .. } => {
            if let Some(ForInit::Var(VarKind::Var, decls)) = init {
                for d in *decls {
                    d.target.each_bound_name(&mut |n, _| out(n));
                }
            }
            collect_vars(body, out, annex_b, false);
        }
        Stmt::ForIn { left, body, .. } | Stmt::ForOf { left, body, .. } => {
            if let ForHead::Var(VarKind::Var, p, _) = left {
                p.each_bound_name(&mut |n, _| out(n));
            }
            collect_vars(body, out, annex_b, false);
        }
        Stmt::While { body, .. } | Stmt::DoWhile { body, .. } | Stmt::With { body, .. } => {
            collect_vars(body, out, annex_b, false);
        }
        Stmt::Labeled { body, .. } => collect_vars(body, out, annex_b, top),
        Stmt::Try {
            block,
            handler,
            finalizer,
            ..
        } => {
            for s in block.body {
                collect_vars(s, out, annex_b, false);
            }
            if let Some(h) = handler {
                for s in h.body {
                    collect_vars(s, out, annex_b, false);
                }
            }
            if let Some(f) = finalizer {
                for s in f.body {
                    collect_vars(s, out, annex_b, false);
                }
            }
        }
        Stmt::Switch { cases, .. } => {
            for c in *cases {
                for s in c.body {
                    collect_vars(s, out, annex_b, false);
                }
            }
        }
        Stmt::Function(f) if !top && annex_b && !f.strict && !f.is_async && !f.is_generator => {
            if let Some(n) = &f.name {
                out(*n);
            }
        }
        Stmt::Export(ExportDecl::Decl(s)) => collect_vars(s, out, annex_b, top),
        _ => {}
    }
}

/// Top-level function declarations (hoisted, var-scoped).
pub fn top_function_decls<'s>(body: &'s [Stmt<'s>]) -> Vec<&'s Function<'s>> {
    let mut out = Vec::new();
    top_function_decls_into(body, &mut out);
    out
}

/// [`top_function_decls`] into `out` (emptied first).
pub fn top_function_decls_into<'s>(body: &'s [Stmt<'s>], out: &mut Vec<&'s Function<'s>>) {
    out.clear();
    each_top_function(body, &mut |f| out.push(f));
    if out.len() <= 32 {
        // Drop each declaration a later one of the same name replaces.
        let mut i = 0;
        while i < out.len() {
            let replaced = out[i]
                .name
                .is_some_and(|n| out[i + 1..].iter().any(|g| g.name == Some(n)));
            if replaced {
                out.remove(i);
            } else {
                i += 1;
            }
        }
        return;
    }
    let all = std::mem::take(out);
    // A later declaration with the same name replaces an earlier one: keep each name's last
    // declaration, in the order of those last declarations.
    let mut seen: std::collections::HashSet<&str, crate::atoms::UnitsHashBuilder> =
        std::collections::HashSet::default();
    for f in all.into_iter().rev() {
        if f.name.as_deref().is_none_or(|n| seen.insert(n)) {
            out.push(f);
        }
    }
    out.reverse();
}

/// Calls `f` with each top-level function declaration of `body` (repeats included).
pub fn each_top_function<'s>(body: &'s [Stmt<'s>], out: &mut dyn FnMut(&'s Function<'s>)) {
    for s in body {
        let f = match s {
            Stmt::Function(f)
            | Stmt::Export(
                ExportDecl::Decl(Stmt::Function(f)) | ExportDecl::DefaultDecl(Stmt::Function(f)),
            ) => Some(f),
            Stmt::Labeled { body, .. } => {
                let mut b = &**body;
                while let Stmt::Labeled { body, .. } = b {
                    b = body;
                }
                if let Stmt::Function(f) = b {
                    Some(f)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(f) = f {
            out(f);
        }
    }
}

/// Lexically declared names directly in a statement list: (name, `is_const`).
pub fn lexically_declared_names<'s>(body: &'s [Stmt<'s>]) -> Vec<(Name<'s>, bool)> {
    lexical_bindings(body)
        .into_iter()
        .map(|(n, k)| (n, k == BindKind::Const))
        .collect()
}

/// Lexical bindings (let / const / class) directly in a statement list.
pub fn lexical_bindings<'s>(body: &'s [Stmt<'s>]) -> Vec<(Name<'s>, BindKind)> {
    let mut out = Vec::new();
    lexical_bindings_into(body, &mut out);
    out
}

/// [`lexical_bindings`] into `out` (emptied first).
pub fn lexical_bindings_into<'s>(body: &'s [Stmt<'s>], out: &mut Vec<(Name<'s>, BindKind)>) {
    out.clear();
    each_lexical(body, &mut |n, k| out.push((n, k)));
}

/// Calls `f` with each lexical binding directly in `body`.
pub fn each_lexical<'s>(body: &'s [Stmt<'s>], f: &mut dyn FnMut(Name<'s>, BindKind)) {
    for s in body {
        lexical_of(s, f);
    }
}

fn lexical_of<'s>(s: &'s Stmt<'s>, out: &mut dyn FnMut(Name<'s>, BindKind)) {
    match s {
        Stmt::Var { kind, decls, .. } if *kind != VarKind::Var => {
            let k = if kind.is_constant() {
                BindKind::Const
            } else {
                BindKind::Let
            };
            for d in *decls {
                d.target.each_bound_name(&mut |n, _| out(n, k));
            }
        }
        Stmt::Class(c) => {
            if let Some(n) = &c.name {
                out(*n, BindKind::Class);
            }
        }
        Stmt::Export(ExportDecl::Decl(s) | ExportDecl::DefaultDecl(s)) => lexical_of(s, out),
        _ => {}
    }
}

/// Block-level function declarations (lexical in blocks).
fn block_functions<'s>(body: &'s [Stmt<'s>]) -> impl Iterator<Item = &'s Function<'s>> {
    body.iter().filter_map(|s| {
        let mut s = s;
        while let Stmt::Labeled { body, .. } = s {
            s = body;
        }
        match s {
            Stmt::Function(f) => Some(&**f),
            _ => None,
        }
    })
}

impl<'s> Compiler<'_, 's> {
    /// Opens a block scope with its lexical declarations and hoisted functions.
    fn open_block(&mut self, body: &'s [Stmt<'s>], switch: bool) -> CResult<()> {
        let mut names = self.spare_binds.pop().unwrap_or_default();
        names.clear();
        each_lexical(body, &mut |n, k| names.push((n, k)));
        for f in block_functions(body) {
            if let Some(n) = &f.name {
                names.push((*n, BindKind::Let));
            }
        }
        self.open_scope(ScopeKind::Block, &names, false);
        self.spare_binds.push(names);
        if switch && let Some(s) = self.f().scopes.last_mut() {
            s.no_tdz_elision = true;
        }
        for f in block_functions(body) {
            let r = self.reg();
            let code = self.compile_function(f, None)?;
            let idx = self.konst(Const::Function(code));
            self.emit(Instr::NewClosure { dst: r, idx });
            if let Some(n) = &f.name {
                self.init_name(n, r);
            }
            self.free_to(r);
        }
        Ok(())
    }

    fn set_completion_undefined(&mut self) {
        if let Some(r) = self.completion_reg {
            self.emit(Instr::LoadUndef { dst: r });
        }
    }

    /// Long straight-line code gets a checkpoint every so often, so the step budget and the
    /// periodic checks (the heap bound among them) see it: loops, calls and returns are
    /// checkpoints already.
    pub(super) fn checkpoint_if_due(&mut self) {
        if self.here().saturating_sub(self.fr().checkpoint_at) >= CHECKPOINT_EVERY {
            self.emit(Instr::Checkpoint);
            let at = self.here();
            self.f().checkpoint_at = at;
        }
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    #[allow(clippy::too_many_lines)] // One arm per statement form.
    pub(super) fn stmt(&mut self, s: &'s Stmt<'s>) -> CResult<()> {
        crate::stack::check(0)?;
        self.checkpoint_if_due();
        let m = self.mark();
        match s {
            Stmt::Expr(e, span) => {
                self.mark_position(span.start);
                match self.completion_reg {
                    Some(dst) => self.expr(e, dst)?,
                    None => self.effect_expr(e)?,
                }
            }
            Stmt::Var { kind, decls, .. } => {
                for d in *decls {
                    if let Some(init) = &d.init {
                        self.note_names(&d.target, init);
                    }
                    self.mark_position(d.span.start);
                    let mode = if *kind == VarKind::Var {
                        BindMode::Assign
                    } else {
                        BindMode::Init
                    };
                    // A `let` or `const` initializer can build its value in the binding's
                    // register: if it throws part-way, the binding's scope is left with it
                    // (and it cannot assign the binding, which is in its TDZ meanwhile). A
                    // `var` stays visible to a `catch` in the function, so its register is
                    // written only by the initializer's last instruction.
                    let direct = match (&d.init, &d.target) {
                        (Some(init), Pattern::Ident(n, _)) => {
                            if *kind == VarKind::Var {
                                self.plain_local(n).filter(|_| {
                                    super::expr::writes_dst_last(init)
                                        && !super::expr::assigns(init, n)
                                })
                            } else {
                                self.init_local(n)
                            }
                        }
                        _ => None,
                    };
                    // A local's value binds from its own register (patterns only read it).
                    let in_place = match &d.init {
                        Some(init) if direct.is_none() => self
                            .stable_local(init, &|_| false)
                            .filter(|_| match &d.target {
                                Pattern::Ident(n, _) => {
                                    !matches!(self.resolve(n), super::Resolved::Dynamic(_))
                                }
                                Pattern::Object { .. } => true,
                                _ => false,
                            }),
                        _ => None,
                    };
                    let using = kind.disposes().then_some((*kind, d.span.start));
                    match &d.init {
                        Some(init) if let Some(reg) = direct => {
                            if let Pattern::Ident(n, _) = &d.target {
                                self.expr_named(init, reg, Some(n))?;
                                self.add_resource(using, reg);
                                self.init_name(n, reg);
                            }
                        }
                        Some(init) if let Some(v) = in_place => {
                            self.add_resource(using, v);
                            self.array_value(&d.target, init, true);
                            self.bind_pattern(&d.target, v, mode)?;
                        }
                        Some(init) => {
                            let r = self.reg();
                            if let Pattern::Ident(n, _) = &d.target {
                                // A `var` initializer inside `with` (or after sloppy eval) puts to the
                                // binding resolved before the initializer ran.
                                if *kind == VarKind::Var
                                    && let super::Resolved::Dynamic(name) = self.resolve_name(n)
                                {
                                    let base = self.reg();
                                    self.emit(Instr::ResolveRef { dst: base, name });
                                    self.expr_named(init, r, Some(n))?;
                                    self.emit(Instr::SetRef { base, name, src: r });
                                    self.free_to(m);
                                    continue;
                                }
                                self.expr_named(init, r, Some(n))?;
                            } else {
                                self.expr(init, r)?;
                            }
                            self.add_resource(using, r);
                            self.array_value(&d.target, init, true);
                            self.bind_pattern(&d.target, r, mode)?;
                        }
                        None => {
                            if *kind != VarKind::Var
                                && let Pattern::Ident(n, _) = &d.target
                            {
                                let r = self.reg();
                                self.emit(Instr::LoadUndef { dst: r });
                                self.init_name(n, r);
                            }
                        }
                    }
                    self.free_to(m);
                }
            }
            Stmt::Function(f) => {
                // Hoisted at scope entry; Annex B copies block functions to the var scope.
                let in_block = self
                    .fr()
                    .scopes
                    .last()
                    .is_some_and(|s| s.kind == ScopeKind::Block && self.fr().scopes.len() > 1)
                    && self.fr().scopes.len() != self.fr().eval_top_depth;
                if in_block
                    && !self.fr().strict
                    && !f.is_async
                    && !f.is_generator
                    && let Some(n) = &f.name
                    && self.block_function_annex_b(n)
                {
                    let r = self.reg();
                    self.load_name(n, r);
                    self.store_var_scope(n, r);
                }
            }
            Stmt::Class(c) => {
                let r = self.reg();
                self.class(c, r, None)?;
                if let Some(n) = &c.name {
                    self.init_name(n, r);
                }
            }
            Stmt::Return(e, span) => {
                self.leaves_at = span.end;
                self.mark_position(span.start);
                let hint = self.field_name.take();
                // A local returns from its own register (the routes out of `finally` blocks
                // copy it first); a derived constructor and an async generator rewrite it.
                if let Some(e) = e
                    && !self.fr().is_derived
                    && !(self.fr().is_async && self.fr().is_generator)
                    && let Some(r) = self.stable_local(e, &|_| false)
                {
                    self.compile_jump(Route::Return, Some(r));
                    self.free_to(m);
                    return Ok(());
                }
                let r = self.reg();
                match e {
                    Some(e) => {
                        self.expr_named(e, r, hint.as_ref())?;
                        if self.fr().is_async && self.fr().is_generator {
                            self.emit(Instr::Await { dst: r, src: r });
                        }
                    }
                    None => {
                        self.emit(Instr::LoadUndef { dst: r });
                    }
                }
                self.compile_jump(Route::Return, Some(r));
            }
            Stmt::If {
                test, cons, alt, ..
            } => {
                self.set_completion_undefined();
                self.mark_position(test.span().start);
                let jf = self.cond_jump(test, false)?;
                self.free_to(m);
                self.count_branch(cons);
                self.stmt(cons)?;
                if let Some(a) = alt {
                    let je = self.jmp();
                    self.patch_here(jf);
                    if self.coverage.is_some() {
                        let [cons, alt] = [&**cons, &**a].map(crate::coverage::span_of);
                        if matches!(**a, Stmt::Empty(_)) {
                            // As in V8, which leaves it out.
                            let _ = self.slot(cons.end, alt.end);
                        } else {
                            self.count(cons.end, alt.end);
                        }
                    }
                    self.stmt(a)?;
                    self.patch_here(je);
                } else {
                    self.patch_here(jf);
                }
            }
            Stmt::Block(b) => self.block(b)?,
            Stmt::For { .. }
            | Stmt::While { .. }
            | Stmt::DoWhile { .. }
            | Stmt::ForIn { .. }
            | Stmt::ForOf { .. } => {
                self.set_completion_undefined();
                self.loop_stmt(s, Vec::new())?;
            }
            Stmt::Break(label, _) => self.compile_jump(Route::Break(*label), None),
            Stmt::Continue(label, _) => self.compile_jump(Route::Continue(*label), None),
            Stmt::Throw(e, span) => {
                self.leaves_at = span.end;
                self.mark_position(span.start);
                let r = self.reg();
                self.expr(e, r)?;
                self.emit(Instr::Throw { src: r });
            }
            Stmt::Try {
                block,
                param,
                handler,
                finalizer,
                ..
            } => {
                self.set_completion_undefined();
                self.try_stmt(block, param.as_ref(), handler.as_ref(), finalizer.as_ref())?;
            }
            Stmt::Switch { disc, cases, .. } => {
                self.set_completion_undefined();
                self.mark_position(disc.span().start);
                self.switch(disc, cases, Vec::new())?;
            }
            Stmt::Labeled { label, body, .. } => {
                let mut labels = vec![*label];
                let mut b = &**body;
                while let Stmt::Labeled { label, body, .. } = b {
                    labels.push(*label);
                    b = body;
                }
                match b {
                    Stmt::For { .. }
                    | Stmt::While { .. }
                    | Stmt::DoWhile { .. }
                    | Stmt::ForIn { .. }
                    | Stmt::ForOf { .. } => {
                        self.set_completion_undefined();
                        self.loop_stmt(b, labels)?;
                    }
                    _ => {
                        let env_depth = self.fr().env_depth;
                        self.f().jumps.push(Jump::Target {
                            labels,
                            is_loop: false,
                            is_switch_or_loop: false,
                            breaks: Vec::new(),
                            continues: Vec::new(),
                            env_depth,
                        });
                        self.stmt(b)?;
                        if let Some(Jump::Target { breaks, .. }) = self.f().jumps.pop() {
                            for j in breaks {
                                self.patch_here(j);
                            }
                        }
                    }
                }
            }
            Stmt::Empty(_) | Stmt::Debugger(_) | Stmt::Import(_) => {}
            Stmt::With { object, body, .. } => {
                self.set_completion_undefined();
                let r = self.reg();
                self.expr(object, r)?;
                self.emit(Instr::PushWith { obj: r });
                self.f().env_depth += 1;
                let mut scope = self.new_scope(ScopeKind::With);
                scope.has_env = true;
                self.f().scopes.push(scope);
                self.free_to(m);
                self.stmt(body)?;
                self.close_scope();
            }
            Stmt::Export(e) => self.export(e)?,
        }
        self.free_to(m);
        Ok(())
    }

    /// Whether an Annex B var binding exists for a block function (not shadowed lexically).
    fn block_function_annex_b(&self, name: &str) -> bool {
        let f = self.fr();
        // Lexical bindings in enclosing blocks (other than the function's own block) block it.
        let n = f.scopes.len();
        for scope in f.scopes[..n.saturating_sub(1)].iter().rev() {
            if scope.kind == ScopeKind::Function || scope.kind == ScopeKind::Script {
                return scope.kind == ScopeKind::Script || scope.bindings.contains_key(name);
            }
            if let Some(b) = scope.bindings.get(name)
                && b.kind != BindKind::Var
            {
                return false;
            }
        }
        true
    }

    fn block(&mut self, b: &'s Block<'s>) -> CResult<()> {
        self.open_block(b.body, false)?;
        self.statements(b.body)?;
        self.close_scope();
        Ok(())
    }

    /// The statements of a block, function body or module, in their open scope: with `using`
    /// declarations among them, however they end, what those declared is disposed of.
    pub(super) fn statements(&mut self, body: &'s [Stmt<'s>]) -> CResult<()> {
        let using = body.iter().fold(None, |found, s| match s {
            Stmt::Var { kind, .. } if kind.disposes() => Some(strongest(found, *kind)),
            _ => found,
        });
        let region = using.map(|kind| self.open_resources(kind));
        for (at, s) in body.iter().enumerate() {
            self.stmt(s)?;
            self.count_rest(body, at);
        }
        if let Some(region) = region {
            self.close_resources(&region);
        }
        Ok(())
    }

    /// Starts a region whose end disposes of the resources declared directly in it: every way
    /// out of it leads through [`Self::close_resources`], as through a `finally` block.
    fn open_resources(&mut self, kind: VarKind) -> Resources {
        // The completion (kind and value, as for `finally`), the resources and, between the
        // steps of an asynchronous disposal, what to wait for.
        let base = self.regs(4);
        let list = base + 2;
        self.emit(Instr::LoadUndef { dst: list });
        let env_depth = self.fr().env_depth;
        self.f().jumps.push(Jump::Finally {
            entries: Vec::new(),
            kind_reg: base,
            value_reg: base + 1,
            routes: Vec::new(),
            env_depth,
        });
        Resources {
            base,
            is_async: kind == VarKind::AwaitUsing,
            start: self.here(),
            outer: self.f().resources.replace(list),
        }
    }

    /// Adds the value a `using` declaration at `using.1` was given to the region's resources.
    fn add_resource(&mut self, using: Option<(VarKind, u32)>, src: Reg) {
        if let (Some((kind, at)), Some(list)) = (using, self.fr().resources) {
            self.mark_position(at);
            self.emit(Instr::AddResource {
                list,
                src,
                is_async: kind == VarKind::AwaitUsing,
            });
        }
    }

    /// Ends the region: disposes of its resources, last one first, and goes on as it was left
    /// (or throws what disposing threw).
    fn close_resources(&mut self, region: &Resources) {
        let Resources {
            base,
            is_async,
            start,
            outer,
        } = *region;
        self.f().resources = outer;
        let routes = self.enter_finally(start, base, base + 1);
        let top = self.here();
        let step = self.emit(Instr::DisposeNext {
            base,
            done: u32::MAX,
        });
        if is_async {
            let env_depth = self.fr().env_depth;
            let waits = base + 3;
            let start = self.here();
            self.emit(Instr::Await {
                dst: waits,
                src: waits,
            });
            let end = self.here();
            self.emit(Instr::Jmp { target: top });
            let target = self.here();
            self.f().handlers.push(Handler {
                start,
                end,
                target,
                env_depth,
            });
            self.emit(Instr::Catch { dst: waits });
            self.emit(Instr::DisposeFailed {
                list: base + 2,
                error: waits,
            });
            self.emit(Instr::Jmp { target: top });
        }
        self.patch_here(step);
        self.leave_finally(routes, base, base + 1);
    }

    fn export(&mut self, e: &'s ExportDecl<'s>) -> CResult<()> {
        match e {
            ExportDecl::Decl(s) => self.stmt(s),
            ExportDecl::DefaultDecl(s) => match s {
                Stmt::Function(f) if f.name.is_none() => Ok(()),
                Stmt::Class(c) if c.name.is_none() => {
                    let r = self.reg();
                    self.class(c, r, Some(&Name("default")))?;
                    self.init_name("*default*", r);
                    Ok(())
                }
                s => self.stmt(s),
            },
            ExportDecl::DefaultExpr(expr) => {
                let r = self.reg();
                self.expr_named(expr, r, Some(&Name("default")))?;
                self.init_name("*default*", r);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// What `compile_jump` needs of jump entry `i` for `route` (its lists are not copied).
    fn jump_step(&self, i: usize, route: &Route<'s>) -> JumpStep {
        match &self.fr().jumps[i] {
            Jump::Target {
                labels,
                is_loop,
                is_switch_or_loop,
                env_depth,
                ..
            } => {
                let matches = match route {
                    Route::Break(None) => *is_switch_or_loop,
                    Route::Break(Some(l)) => labels.contains(l),
                    Route::Continue(None) => *is_loop,
                    Route::Continue(Some(l)) => *is_loop && labels.contains(l),
                    Route::Return => false,
                };
                JumpStep::Target {
                    matches,
                    env_depth: *env_depth,
                }
            }
            Jump::Finally {
                kind_reg,
                value_reg,
                env_depth,
                ..
            } => JumpStep::Finally {
                kind_reg: *kind_reg,
                value_reg: *value_reg,
                env_depth: *env_depth,
            },
            Jump::IterClose {
                iter,
                is_async,
                done,
            } => JumpStep::IterClose {
                iter: *iter,
                is_async: *is_async,
                done: *done,
            },
            Jump::Completion { to, from } => JumpStep::Completion {
                to: *to,
                from: *from,
            },
        }
    }

    /// Emits a break / continue / return, routing through finally blocks and closing
    /// iterators of `for-of` loops that are exited.
    pub(super) fn compile_jump(&mut self, route: Route<'s>, value: Option<Reg>) {
        let depth_now = self.fr().env_depth;
        let n = self.fr().jumps.len();
        for i in (0..n).rev() {
            let entry = self.jump_step(i, &route);
            match entry {
                JumpStep::Target { matches, env_depth } => {
                    if matches {
                        for _ in env_depth..depth_now {
                            self.emit(Instr::PopEnv);
                        }
                        let j = self.jmp();
                        if let Jump::Target {
                            breaks, continues, ..
                        } = &mut self.f().jumps[i]
                        {
                            if matches!(route, Route::Continue(_)) {
                                continues.push(j);
                            } else {
                                breaks.push(j);
                            }
                        }
                        return;
                    }
                }
                JumpStep::Finally {
                    kind_reg,
                    value_reg,
                    env_depth,
                } => {
                    let id = if let Jump::Finally { routes, .. } = &mut self.f().jumps[i] {
                        routes.push(route);
                        i32::try_from(routes.len() + 1).unwrap_or(i32::MAX)
                    } else {
                        0
                    };
                    if let Some(v) = value {
                        self.emit(Instr::Mov {
                            dst: value_reg,
                            src: v,
                        });
                    }
                    self.emit(Instr::LoadInt {
                        dst: kind_reg,
                        value: id,
                    });
                    for _ in env_depth..depth_now {
                        self.emit(Instr::PopEnv);
                    }
                    let j = self.jmp();
                    if let Jump::Finally { entries, .. } = &mut self.f().jumps[i] {
                        entries.push(j);
                    }
                    return;
                }
                JumpStep::IterClose {
                    iter,
                    is_async,
                    done,
                } => self.close_on_jump(iter, is_async, done),
                JumpStep::Completion { to, from } => {
                    if !matches!(route, Route::Return) {
                        self.emit(Instr::Mov { dst: to, src: from });
                    }
                }
            }
        }
        if let Some(v) = value {
            // A derived constructor returning undefined returns its `this`, read once the
            // body has been left (a `finally` block or iterator close may still call `super()`).
            if matches!(route, Route::Return) && self.fr().is_derived {
                let j = self.emit(Instr::JmpNotUndefined {
                    src: v,
                    target: u32::MAX,
                });
                self.load_this_unchecked(v);
                self.patch_here(j);
            }
            self.emit(Instr::Return { src: v });
        }
    }

    /// Closes an iterator a jump leaves (a loop's, or a destructuring pattern's on a generator
    /// `return`; the pattern's only while its `done` flag is false).
    fn close_on_jump(&mut self, iter: Reg, is_async: bool, done: Option<Reg>) {
        let skip = done.map(|cond| {
            let j = self.emit(Instr::JmpTrue {
                cond,
                target: u32::MAX,
            });
            // Marked done first: if `return` throws, the pattern's own handler must not close
            // the iterator again.
            self.emit(Instr::LoadBool {
                dst: cond,
                value: true,
            });
            j
        });
        if is_async {
            self.async_iter_close(iter);
        } else {
            self.emit(Instr::IterClose { iter });
        }
        if let Some(j) = skip {
            self.patch_here(j);
        }
    }

    fn async_iter_close(&mut self, iter: Reg) {
        // `return` on an async iterator: call it and await the result.
        let r = self.reg();
        let u = self.reg();
        self.emit(Instr::LoadUndef { dst: u });
        let missing = self.emit(Instr::IterCall {
            dst: r,
            iter,
            mode: 2,
            value: u,
            missing: u32::MAX,
        });
        self.emit(Instr::Await { dst: r, src: r });
        self.emit(Instr::IterResult {
            done: u,
            value: u,
            result: r,
        });
        self.patch_here(missing);
        self.free_to(r);
    }

    fn push_loop_target(&mut self, labels: Vec<Name<'s>>) {
        let env_depth = self.fr().env_depth;
        self.f().jumps.push(Jump::Target {
            labels,
            is_loop: true,
            is_switch_or_loop: true,
            breaks: Vec::new(),
            continues: Vec::new(),
            env_depth,
        });
    }

    fn pop_loop_target(&mut self) -> (Vec<u32>, Vec<u32>) {
        match self.f().jumps.pop() {
            Some(Jump::Target {
                breaks, continues, ..
            }) => (breaks, continues),
            _ => (Vec::new(), Vec::new()),
        }
    }

    #[allow(clippy::too_many_lines)] // Loop forms share bookkeeping.
    fn loop_stmt(&mut self, s: &'s Stmt<'s>, labels: Vec<Name<'s>>) -> CResult<()> {
        match s {
            Stmt::While { test, body, .. } => {
                // Test at the bottom: one conditional jump per iteration.
                let to_test = self.jmp();
                let top = self.here();
                self.push_loop_target(labels);
                self.count_branch(body);
                self.stmt(body)?;
                let (breaks, continues) = self.pop_loop_target();
                let test_at = self.here();
                for j in continues {
                    self.patch(j, test_at);
                }
                self.patch(to_test, test_at);
                let jt = self.cond_jump(test, true)?;
                self.patch(jt, top);
                for j in breaks {
                    self.patch_here(j);
                }
            }
            Stmt::DoWhile { body, test, .. } => {
                let top = self.here();
                self.push_loop_target(labels);
                self.count_branch(body);
                self.stmt(body)?;
                let (breaks, continues) = self.pop_loop_target();
                for j in continues {
                    self.patch_here(j);
                }
                let jt = self.cond_jump(test, true)?;
                self.patch(jt, top);
                for j in breaks {
                    self.patch_here(j);
                }
            }
            Stmt::For {
                init,
                test,
                update,
                body,
                ..
            } => {
                let mut lex: Vec<(Name<'s>, BindKind)> = Vec::new();
                if let Some(ForInit::Var(kind, decls)) = init
                    && *kind != VarKind::Var
                {
                    let k = if kind.is_constant() {
                        BindKind::Const
                    } else {
                        BindKind::Let
                    };
                    for d in *decls {
                        d.target.each_bound_name(&mut |n, _| lex.push((n, k)));
                    }
                }
                self.open_scope(ScopeKind::Block, &lex, false);
                let region = match init {
                    Some(ForInit::Var(kind, _)) if kind.disposes() => {
                        Some(self.open_resources(*kind))
                    }
                    _ => None,
                };
                let per_iteration =
                    self.f().scopes.last().is_some_and(|s| s.has_env) && !lex.is_empty();
                match init {
                    Some(ForInit::Var(kind, decls)) => {
                        let var = self.arena.alloc(Stmt::Var {
                            kind: *kind,
                            decls,
                            span: crate::lexer::Span::default(),
                        });
                        self.stmt(var)?;
                    }
                    Some(ForInit::Expr(e)) => self.effect_expr(e)?,
                    None => {}
                }
                if per_iteration {
                    self.emit(Instr::CopyEnv);
                }
                // Test at the bottom, as for `while`: the update and the test end in one
                // conditional backward jump per iteration instead of a test at the top and a
                // jump back to it.
                let to_test = test.map(|_| self.jmp());
                let top = self.here();
                self.push_loop_target(labels);
                self.count_branch(body);
                self.stmt(body)?;
                let (breaks, continues) = self.pop_loop_target();
                for j in continues {
                    self.patch_here(j);
                }
                if per_iteration {
                    self.emit(Instr::CopyEnv);
                }
                if let Some(u) = update {
                    self.effect_expr(u)?;
                }
                match (test, to_test) {
                    (Some(t), Some(j)) => {
                        self.patch_here(j);
                        let jt = self.cond_jump(t, true)?;
                        self.patch(jt, top);
                    }
                    _ => {
                        self.emit(Instr::Jmp { target: top });
                    }
                }
                for j in breaks {
                    self.patch_here(j);
                }
                if let Some(region) = region {
                    self.close_resources(&region);
                }
                self.close_scope();
            }
            Stmt::ForIn {
                left, right, body, ..
            } => {
                let obj = self.reg();
                self.for_head_tdz_expr(left, right, obj)?;
                let iter = self.reg();
                self.emit(Instr::ForInStart { dst: iter, obj });
                let top = self.here();
                // A `var` or plain target that is a register local takes each key directly.
                let direct = match left {
                    ForHead::Var(VarKind::Var, Pattern::Ident(n, _), _)
                    | ForHead::Target(Pattern::Ident(n, _)) => self.plain_local(n),
                    _ => None,
                };
                let val = direct.unwrap_or_else(|| self.reg());
                let jd = self.emit(Instr::ForInNext {
                    dst: val,
                    iter,
                    done: u32::MAX,
                });
                self.push_loop_target(labels);
                self.for_body(left, val, body)?;
                let (breaks, continues) = self.pop_loop_target();
                for j in continues {
                    self.patch(j, top);
                }
                self.emit(Instr::Jmp { target: top });
                self.patch_here(jd);
                for j in breaks {
                    self.patch_here(j);
                }
            }
            Stmt::ForOf {
                left,
                right,
                body,
                is_await,
                ..
            } => {
                let obj = self.reg();
                self.for_head_tdz_expr(left, right, obj)?;
                let iter = self.regs(2);
                self.mark_position(places::value(&self.source, right));
                self.emit(Instr::GetIterator {
                    dst: iter,
                    obj,
                    is_async: *is_await,
                });
                let top = self.here();
                let val = self.reg();
                let jd = if *is_await {
                    let res = self.reg();
                    let done = self.reg();
                    self.emit(Instr::IterNextRaw { dst: res, iter });
                    self.emit(Instr::Await { dst: res, src: res });
                    self.emit(Instr::IterResult {
                        done,
                        value: val,
                        result: res,
                    });
                    self.emit(Instr::JmpTrue {
                        cond: done,
                        target: u32::MAX,
                    })
                } else {
                    self.emit(Instr::IterNext {
                        dst: val,
                        iter,
                        done: u32::MAX,
                    })
                };
                // Abrupt completions in the body close the iterator.
                self.f().jumps.push(Jump::IterClose {
                    iter,
                    is_async: *is_await,
                    done: None,
                });
                self.push_loop_target(labels);
                let env_depth = self.fr().env_depth;
                let start = self.here();
                self.for_body(left, val, body)?;
                let end = self.here();
                let (breaks, continues) = self.pop_loop_target();
                self.f().jumps.pop();
                for j in continues {
                    self.patch(j, top);
                }
                self.emit(Instr::Jmp { target: top });
                // Throw inside the body: close quietly and rethrow.
                let handler = self.here();
                self.f().handlers.push(Handler {
                    start,
                    end,
                    target: handler,
                    env_depth,
                });
                let exc = self.reg();
                self.emit(Instr::Catch { dst: exc });
                if *is_await {
                    let after = self.here();
                    let _ = after;
                    let r = self.reg();
                    let u = self.reg();
                    self.emit(Instr::LoadUndef { dst: u });
                    // Errors from `return` are suppressed in favor of the original exception.
                    let hs = self.here();
                    let missing = self.emit(Instr::IterCall {
                        dst: r,
                        iter,
                        mode: 2,
                        value: u,
                        missing: u32::MAX,
                    });
                    self.emit(Instr::Await { dst: r, src: r });
                    let he = self.here();
                    let skip = self.jmp();
                    let h2 = self.here();
                    self.f().handlers.push(Handler {
                        start: hs,
                        end: he,
                        target: h2,
                        env_depth,
                    });
                    self.emit(Instr::Catch { dst: u });
                    self.patch_here(skip);
                    self.patch_here(missing);
                } else {
                    self.emit(Instr::IterCloseQuiet { iter });
                }
                self.emit(Instr::Throw { src: exc });
                // `break` out of this loop closes the iterator (normal completion: errors from
                // `return` propagate).
                if !breaks.is_empty() {
                    for j in breaks {
                        self.patch_here(j);
                    }
                    if *is_await {
                        self.async_iter_close(iter);
                    } else {
                        self.emit(Instr::IterClose { iter });
                    }
                }
                self.patch_here(jd);
            }
            _ => {}
        }
        Ok(())
    }

    /// Evaluates the `for-in/of` right-hand side with the head's lexical names in the TDZ.
    fn for_head_tdz_expr(
        &mut self,
        left: &'s ForHead<'s>,
        right: &'s Expr<'s>,
        dst: Reg,
    ) -> CResult<()> {
        if let ForHead::Var(kind, p, init) = left {
            if *kind != VarKind::Var {
                let mut v = Vec::new();
                p.bound_names(&mut v);
                let names: Vec<(Name<'s>, BindKind)> =
                    v.into_iter().map(|(n, _)| (n, BindKind::Let)).collect();
                self.open_scope(ScopeKind::Block, &names, false);
                self.expr(right, dst)?;
                self.close_scope();
                return Ok(());
            }
            if let (Some(init), Pattern::Ident(n, _)) = (init, p) {
                // Annex B `for (var x = init in obj)`.
                let r = self.reg();
                self.expr_named(init, r, Some(n))?;
                self.store_name(n, r);
                self.free_to(r);
            }
        }
        self.expr(right, dst)
    }

    fn for_body(&mut self, left: &'s ForHead<'s>, val: Reg, body: &'s Stmt<'s>) -> CResult<()> {
        match left {
            ForHead::Var(kind, p, _) => {
                if *kind == VarKind::Var {
                    self.bind_pattern(p, val, BindMode::Assign)?;
                    self.count_branch(body);
                    self.stmt(body)?;
                } else {
                    let k = if kind.is_constant() {
                        BindKind::Const
                    } else {
                        BindKind::Let
                    };
                    let mut v = Vec::new();
                    p.bound_names(&mut v);
                    let names: Vec<(Name<'s>, BindKind)> =
                        v.into_iter().map(|(n, _)| (n, k)).collect();
                    self.open_scope(ScopeKind::Block, &names, false);
                    let region = kind.disposes().then(|| self.open_resources(*kind));
                    if let Pattern::Ident(_, span) = p
                        && region.is_some()
                    {
                        self.add_resource(Some((*kind, span.start)), val);
                    }
                    self.bind_pattern(p, val, BindMode::Init)?;
                    self.count_branch(body);
                    self.stmt(body)?;
                    if let Some(region) = region {
                        self.close_resources(&region);
                    }
                    self.close_scope();
                }
            }
            ForHead::Target(p) => {
                self.bind_pattern(p, val, BindMode::Assign)?;
                self.count_branch(body);
                self.stmt(body)?;
            }
        }
        Ok(())
    }

    fn switch(
        &mut self,
        disc: &'s Expr<'s>,
        cases: &'s [SwitchCase<'s>],
        labels: Vec<Name<'s>>,
    ) -> CResult<()> {
        let d = self.reg();
        self.expr(disc, d)?;
        let all: Vec<Stmt<'s>> = cases.iter().flat_map(|c| c.body.iter().copied()).collect();
        let all = self.arena.alloc_slice(&all);
        self.open_block(all, true)?;
        let mut case_jumps = Vec::new();
        for c in cases {
            if let Some(t) = &c.test {
                let r = self.reg();
                self.expr(t, r)?;
                case_jumps.push(Some(self.emit(Instr::JmpStrictEq {
                    a: d,
                    b: r,
                    target: u32::MAX,
                })));
                self.free_to(r);
            } else {
                case_jumps.push(None);
            }
        }
        let to_default = self.jmp();
        let env_depth = self.fr().env_depth;
        self.f().jumps.push(Jump::Target {
            labels,
            is_loop: false,
            is_switch_or_loop: true,
            breaks: Vec::new(),
            continues: Vec::new(),
            env_depth,
        });
        let mut default_pc = None;
        for (c, j) in cases.iter().zip(case_jumps) {
            match j {
                Some(j) => self.patch_here(j),
                None => default_pc = Some(self.here()),
            }
            self.count(c.span.start, c.span.end);
            for (at, s) in c.body.iter().enumerate() {
                self.stmt(s)?;
                self.count_rest(c.body, at);
            }
        }
        let breaks = match self.f().jumps.pop() {
            Some(Jump::Target { breaks, .. }) => breaks,
            _ => Vec::new(),
        };
        match default_pc {
            Some(pc) => self.patch(to_default, pc),
            None => self.patch_here(to_default),
        }
        for j in breaks {
            self.patch_here(j);
        }
        self.close_scope();
        Ok(())
    }

    fn try_stmt(
        &mut self,
        block: &'s Block<'s>,
        param: Option<&'s Pattern<'s>>,
        handler: Option<&'s Block<'s>>,
        finalizer: Option<&'s Block<'s>>,
    ) -> CResult<()> {
        let Some(fin) = finalizer else {
            return self.try_catch(block, param, handler);
        };
        let kind_reg = self.reg();
        let value_reg = self.reg();
        let env_depth = self.fr().env_depth;
        self.f().jumps.push(Jump::Finally {
            entries: Vec::new(),
            kind_reg,
            value_reg,
            routes: Vec::new(),
            env_depth,
        });
        let start = self.here();
        let before = handler.map_or(block.span.end, |handler| handler.span.end);
        if handler.is_some() {
            self.try_catch(block, param, handler)?;
            self.count(before, u32::MAX);
        } else {
            self.block(block)?;
        }
        let routes = self.enter_finally(start, kind_reg, value_reg);
        // The finally block must not clobber the pending completion value.
        let saved_completion = self.completion_reg;
        let fin_completion = self.reg();
        if let Some(to) = saved_completion {
            self.completion_reg = Some(fin_completion);
            self.emit(Instr::LoadUndef {
                dst: fin_completion,
            });
            self.f().jumps.push(Jump::Completion {
                to,
                from: fin_completion,
            });
        }
        if self.coverage.is_some() {
            let start = places::skip_space(&self.source, before);
            self.count(start, fin.span.end);
        }
        self.block(fin)?;
        if saved_completion.is_some() {
            self.f().jumps.pop();
        }
        self.completion_reg = saved_completion;
        self.leave_finally(routes, kind_reg, value_reg);
        Ok(())
    }

    /// Ends the protected code of a `finally` that began at `start` (its [`Jump::Finally`] is
    /// the innermost jump entry): every way out of it leads here, with the completion's kind
    /// (0 normal, 1 a throw, from 2 on the routes returned) and value in the registers.
    fn enter_finally(&mut self, start: u32, kind_reg: Reg, value_reg: Reg) -> Vec<Route<'s>> {
        let end = self.here();
        let env_depth = self.fr().env_depth;
        let (entries, routes) = match self.f().jumps.pop() {
            Some(Jump::Finally {
                entries, routes, ..
            }) => (entries, routes),
            _ => (Vec::new(), Vec::new()),
        };
        self.emit(Instr::LoadInt {
            dst: kind_reg,
            value: 0,
        });
        let normal = self.jmp();
        let h = self.here();
        self.f().handlers.push(Handler {
            start,
            end,
            target: h,
            env_depth,
        });
        self.emit(Instr::Catch { dst: value_reg });
        self.emit(Instr::LoadInt {
            dst: kind_reg,
            value: 1,
        });
        self.patch_here(normal);
        for e in entries {
            self.patch_here(e);
        }
        routes
    }

    /// Goes on after a `finally` as its protected code ended (see [`Self::enter_finally`]).
    fn leave_finally(&mut self, routes: Vec<Route<'s>>, kind_reg: Reg, value_reg: Reg) {
        let k = self.reg();
        self.emit(Instr::LoadInt { dst: k, value: 1 });
        let skip_throw = self.emit(Instr::JmpStrictEq {
            a: kind_reg,
            b: k,
            target: u32::MAX,
        });
        let mut route_jumps = Vec::new();
        for (i, _) in routes.iter().enumerate() {
            self.emit(Instr::LoadInt {
                dst: k,
                value: i32::try_from(i + 2).unwrap_or(i32::MAX),
            });
            route_jumps.push(self.emit(Instr::JmpStrictEq {
                a: kind_reg,
                b: k,
                target: u32::MAX,
            }));
        }
        let done = self.jmp();
        self.patch_here(skip_throw);
        self.emit(Instr::Throw { src: value_reg });
        for (route, j) in routes.into_iter().zip(route_jumps) {
            self.patch_here(j);
            match route {
                Route::Return => self.compile_jump(Route::Return, Some(value_reg)),
                r => self.compile_jump(r, None),
            }
        }
        self.patch_here(done);
    }

    fn try_catch(
        &mut self,
        block: &'s Block<'s>,
        param: Option<&'s Pattern<'s>>,
        handler: Option<&'s Block<'s>>,
    ) -> CResult<()> {
        let env_depth = self.fr().env_depth;
        let start = self.here();
        self.block(block)?;
        let end = self.here();
        let after = self.jmp();
        let h = self.here();
        self.f().handlers.push(Handler {
            start,
            end,
            target: h,
            env_depth,
        });
        let exc = self.reg();
        self.emit(Instr::Catch { dst: exc });
        if let Some(hb) = handler {
            if self.coverage.is_some() {
                let start = places::skip_space(&self.source, block.span.end);
                self.count(start, hb.span.end);
            }
            let mut names = Vec::new();
            if let Some(p) = param {
                p.each_bound_name(&mut |n, _| names.push((n, BindKind::Let)));
            }
            self.open_scope(ScopeKind::Block, &names, false);
            if let Some(p) = param {
                self.bind_pattern(p, exc, BindMode::Init)?;
            }
            self.block(hb)?;
            self.close_scope();
        }
        self.patch_here(after);
        Ok(())
    }
}

/// A region that disposes of the resources `using` declares in it (see
/// `Compiler::open_resources`).
struct Resources {
    /// Four registers: the completion's kind and value, the resources, and what to wait for.
    base: Reg,
    /// An `await using` is among the declarations.
    is_async: bool,
    /// Its first instruction.
    start: u32,
    /// The resources of the region around it.
    outer: Option<Reg>,
}

/// The kind of a region with declarations of both kinds.
const fn strongest(found: Option<VarKind>, kind: VarKind) -> VarKind {
    match found {
        Some(VarKind::AwaitUsing) => VarKind::AwaitUsing,
        _ => kind,
    }
}

/// What `compile_jump` needs of one enclosing jump entry.
enum JumpStep {
    Target {
        matches: bool,
        env_depth: u16,
    },
    Finally {
        kind_reg: Reg,
        value_reg: Reg,
        env_depth: u16,
    },
    IterClose {
        iter: Reg,
        is_async: bool,
        done: Option<Reg>,
    },
    Completion {
        to: Reg,
        from: Reg,
    },
}

/// Instructions of straight-line code between two `Checkpoint`s (at the boundaries of
/// statements and of the parts of array and object literals).
const CHECKPOINT_EVERY: u32 = 256;
