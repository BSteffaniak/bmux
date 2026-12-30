//! AST to bytecode compilation with scope resolution.
//!
//! Bindings captured by nested closures (or by `eval` / `with`) live in heap environments; all
//! others live in registers. Each scope that holds captured bindings pushes one runtime
//! environment, so a captured binding is addressed by (hops, slot).

pub mod analysis;
mod class;
mod expr;
mod module;
mod pattern;
pub(crate) mod places;
mod stmt;

use std::collections::BTreeSet;
use std::sync::Arc;

use analysis::{Analysis, CALLEE, Captures, HOME, NEW_TARGET, THIS};

use crate::ast::{Function, FunctionKind, Name, Program, Stmt};
use crate::atoms::Atoms;
use crate::bytecode::{
    Code, Const, ErrorKind, Handler, Instr, LazyCode, OuterNames, OuterRef, Reg, ThisMode,
};
use crate::lexer::SyntaxError;
use crate::string::ConstStr;
use crate::value::Atom;

/// What a binding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindKind {
    /// `var` or a top-level function.
    Var,
    /// `let`
    Let,
    /// `const`
    Const,
    /// A class declaration binding (mutable, TDZ).
    Class,
    /// A named function expression's own name (assignment ignored / throws in strict).
    FnName,
    /// A hidden binding (`%this` and friends).
    Hidden,
    /// An `import` binding (constant index of the import record).
    Import(u32),
}

impl BindKind {
    const fn lexical(self) -> bool {
        matches!(self, Self::Let | Self::Const | Self::Class)
    }
}

/// Where a binding lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loc {
    /// A register of the owning function.
    Reg(Reg),
    /// A slot of the scope's environment.
    Env(u16),
}

#[derive(Debug, Clone)]
struct Binding {
    loc: Loc,
    kind: BindKind,
    /// Known initialized at the current compile point (TDZ check elision).
    initialized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Function,
    Block,
    With,
    /// Script top level: unresolved names go to the global object / global lexicals.
    Script,
    /// Runtime environments around direct eval code (always resolved dynamically).
    EvalOuter,
}

/// A scope's bindings: a list searched linearly while small (most scopes hold a few names),
/// with a hash index once it grows (an ordered map would allocate a node per few bindings, and
/// these are made and dropped for every block and function compiled). Both keep their capacity
/// when a scope is reused.
#[derive(Debug, Clone, Default)]
struct Bindings<'s> {
    items: Vec<(Name<'s>, Binding)>,
    index: std::collections::HashMap<&'s str, usize, crate::atoms::UnitsHashBuilder>,
}

/// Bindings searched linearly up to this many.
const INDEX_AFTER: usize = 12;

/// Strings up to this many code units are compiled as the runtime's atom strings (see
/// [`Compiler::cstr_units`]).
const SHORT_STR: usize = 32;

impl<'s> Bindings<'s> {
    fn find(&self, n: &str) -> Option<usize> {
        if self.items.len() > INDEX_AFTER {
            self.index.get(n).copied()
        } else {
            self.items.iter().position(|(k, _)| k.0 == n)
        }
    }

    fn contains_key(&self, n: &str) -> bool {
        self.find(n).is_some()
    }

    fn get(&self, n: &str) -> Option<&Binding> {
        self.find(n).map(|i| &self.items[i].1)
    }

    fn get_mut(&mut self, n: &str) -> Option<&mut Binding> {
        self.find(n).map(|i| &mut self.items[i].1)
    }

    /// Adds or replaces a binding.
    fn insert(&mut self, n: Name<'s>, b: Binding) {
        if let Some(i) = self.find(&n) {
            self.items[i].1 = b;
            return;
        }
        self.items.push((n, b));
        let len = self.items.len();
        if len == INDEX_AFTER + 1 {
            for (i, (k, _)) in self.items.iter().enumerate() {
                self.index.insert(k.0, i);
            }
        } else if len > INDEX_AFTER + 1 {
            self.index.insert(n.0, len - 1);
        }
    }

    fn values(&self) -> impl Iterator<Item = &Binding> {
        self.items.iter().map(|(_, b)| b)
    }

    fn keys(&self) -> impl Iterator<Item = &Name<'s>> {
        self.items.iter().map(|(k, _)| k)
    }

    fn clear(&mut self) {
        self.items.clear();
        self.index.clear();
    }
}

#[derive(Debug, Clone)]
struct Scope<'s> {
    kind: ScopeKind,
    bindings: Bindings<'s>,
    env_names: Vec<(Name<'s>, u8)>,
    has_env: bool,
    /// TDZ checks cannot be elided (switch case blocks).
    no_tdz_elision: bool,
}

impl Scope<'_> {
    fn new(kind: ScopeKind) -> Self {
        Self {
            kind,
            bindings: Bindings {
                items: Vec::new(),
                index: std::collections::HashMap::with_hasher(
                    crate::atoms::UnitsHashBuilder::default(),
                ),
            },
            env_names: Vec::new(),
            has_env: false,
            no_tdz_elision: false,
        }
    }
}

/// A resolved identifier reference.
#[derive(Debug, Clone, Copy)]
enum Resolved {
    Local {
        reg: Reg,
        kind: BindKind,
        check: bool,
    },
    Env {
        depth: u16,
        slot: u16,
        kind: BindKind,
        check: bool,
    },
    Global(u32),
    Dynamic(u32),
    Import(u32),
}

/// A jump-target entry for break / continue / finally handling.
#[derive(Debug, Clone)]
enum Jump<'s> {
    /// A loop or switch or labelled statement.
    Target {
        labels: Vec<Name<'s>>,
        is_loop: bool,
        is_switch_or_loop: bool,
        breaks: Vec<u32>,
        continues: Vec<u32>,
        env_depth: u16,
    },
    /// A try-finally: pending jumps route through it.
    Finally {
        /// Jumps that should go to the finally block: (patch site).
        entries: Vec<u32>,
        kind_reg: Reg,
        value_reg: Reg,
        /// Routed jumps: (id, original jump description).
        routes: Vec<Route<'s>>,
        env_depth: u16,
    },
    /// A `for-of` loop iterator that must be closed on abrupt exits.
    IterClose {
        iter: Reg,
        is_async: bool,
        /// A destructuring pattern's "iterator done" flag: closed only while it is false.
        done: Option<Reg>,
    },
    /// A `finally` block of a script or eval: a `break` / `continue` leaving it carries the
    /// block's completion value so far (`UpdateEmpty(F, undefined)`).
    Completion {
        /// The enclosing completion register.
        to: Reg,
        /// The finally block's completion register.
        from: Reg,
    },
}

#[derive(Debug, Clone)]
enum Route<'s> {
    Break(Option<Name<'s>>),
    Continue(Option<Name<'s>>),
    Return,
}

/// Per-function compile state.
#[allow(clippy::struct_excessive_bools)] // Independent flags.
struct FnCtx<'s> {
    /// Compiling the parameter list (defaults and destructuring).
    in_params: bool,
    /// The scope depth of eval code's top level (its function declarations are not block
    /// functions).
    eval_top_depth: usize,
    scopes: Vec<Scope<'s>>,
    instrs: Vec<Instr>,
    consts: Vec<Const>,
    handlers: Vec<Handler>,
    next_reg: u16,
    max_reg: u16,
    ics: u32,
    /// The instruction index of the last `Checkpoint` (or the start).
    checkpoint_at: u32,
    env_depth: u16,
    jumps: Vec<Jump<'s>>,
    /// The resources of the innermost scope with `using` declarations.
    resources: Option<Reg>,
    captures: Captures<'s>,
    /// Every binding is captured (direct eval or `with` inside).
    all_captured: bool,
    kind: FunctionKind,
    is_async: bool,
    is_generator: bool,
    strict: bool,
    is_derived: bool,
    /// The function has a direct sloppy eval (names may be added at runtime).
    sloppy_eval: bool,
    /// This is eval code (unresolved names are dynamic).
    is_eval: bool,
    is_module: bool,
    /// What counts how often parts of it run, if anything does.
    counted: Option<crate::coverage::Counted>,
    /// Register holding the value of a `return` routed through finally blocks.
    positions: Vec<(u32, u32)>,
    /// String constants' indexes in `consts`, by text.
    str_consts: std::collections::HashMap<ConstStr, u32, crate::atoms::UnitsHashBuilder>,
}

/// Compiles a parsed program.
pub struct Compiler<'a, 's> {
    atoms: &'a mut Atoms,
    /// The parse's arena (synthesized nodes and names go there too).
    arena: &'s crate::arena::Arena,
    analysis: Analysis<'s>,
    fns: Vec<FnCtx<'s>>,
    source: std::sync::Arc<str>,
    /// Where the value of the array pattern bound next is in the source.
    array_value: Option<u32>,
    /// The source and name every function compiled here shares.
    script: Arc<crate::bytecode::Script>,
    /// Register receiving statement completion values (scripts and eval code).
    completion_reg: Option<Reg>,
    /// The left operand of the `+` being compiled, whose chain does not start with a string:
    /// looking again from there would make a chain's compile time quadratic.
    plain_sum: Option<&'s crate::ast::Expr<'s>>,
    /// Pending optional-chain short-circuit jumps.
    chain_exits: Vec<Vec<u32>>,
    /// The counters of the runtime, if this script is counted.
    coverage: Option<&'a mut crate::coverage::Coverage>,
    /// The next function is all of a script that is counted.
    is_whole: bool,
    /// The start of the class of which a field or a static part is compiled, whether it is
    /// static, and where that is.
    class_part: Option<(u32, bool, crate::lexer::Span)>,
    /// Where the last `return` or `throw` ends: nothing comes after it that an `await` or `yield`
    /// at its end could go on with.
    leaves_at: u32,
    /// Names for reports of functions that have none, by their start.
    given_names: std::collections::BTreeMap<u32, String>,
    /// The name of the named function expression being compiled (its own binding).
    self_name: Option<Name<'s>>,
    /// Name for anonymous functions returned by a class field initializer.
    field_name: Option<Name<'s>>,
    /// When compiling a lazily compiled function: how names outside it resolve.
    outer: Option<OuterNames>,
    /// String constants made so far, by text (literals and names repeat across functions).
    unit_strs: std::collections::HashMap<&'s [u16], ConstStr, crate::atoms::UnitsHashBuilder>,
    text_strs: std::collections::HashMap<&'s str, ConstStr, crate::atoms::UnitsHashBuilder>,
    /// Closed scopes kept for reuse (their binding lists keep their capacity).
    spare_scopes: Vec<Scope<'s>>,
    /// Finished functions' growable buffers kept for reuse.
    spare_buffers: Vec<FnBuffers<'s>>,
    /// Binding lists kept for reuse.
    spare_binds: Vec<Vec<(Name<'s>, BindKind)>>,
    /// Scratch for placeholders' outward name tables.
    outer_scratch: Vec<(crate::bytecode::SourceName, OuterRef)>,
    /// Name lists kept for reuse.
    spare_name_spans: Vec<Vec<(Name<'s>, crate::lexer::Span)>>,
    spare_names: Vec<Vec<Name<'s>>>,
    spare_fn_refs: Vec<Vec<&'s Function<'s>>>,
}

/// A function context's growable buffers, reused from one function to the next: compiled code
/// gets exact-size copies.
#[derive(Default)]
struct FnBuffers<'s> {
    scopes: Vec<Scope<'s>>,
    instrs: Vec<Instr>,
    consts: Vec<Const>,
    handlers: Vec<Handler>,
    jumps: Vec<Jump<'s>>,
    positions: Vec<(u32, u32)>,
    str_consts: std::collections::HashMap<ConstStr, u32, crate::atoms::UnitsHashBuilder>,
}

/// An exact-size copy of `v`'s contents, leaving `v` empty with its capacity.
impl Scope<'_> {
    /// The same buffers, emptied, for a compilation with another lifetime.
    fn relife<'b>(self) -> Scope<'b> {
        Scope {
            kind: self.kind,
            bindings: Bindings {
                items: crate::arena::recycle(self.bindings.items),
                index: std::collections::HashMap::default(),
            },
            env_names: crate::arena::recycle(self.env_names),
            has_env: false,
            no_tdz_elision: false,
        }
    }
}

impl FnBuffers<'_> {
    /// The same buffers, emptied, for a compilation with another lifetime.
    fn relife<'b>(mut self) -> FnBuffers<'b> {
        self.instrs.clear();
        self.consts.clear();
        self.handlers.clear();
        self.positions.clear();
        self.str_consts.clear();
        FnBuffers {
            scopes: crate::arena::recycle(self.scopes),
            instrs: self.instrs,
            consts: self.consts,
            handlers: self.handlers,
            jumps: crate::arena::recycle(self.jumps),
            positions: self.positions,
            str_consts: self.str_consts,
        }
    }
}

/// The compiler's buffers kept between compilations (see [`crate::arena::Spare`]).
#[derive(Default)]
pub(crate) struct Parts<'s> {
    fns: Vec<FnCtx<'s>>,
    chain_exits: Vec<Vec<u32>>,
    spare_scopes: Vec<Scope<'s>>,
    spare_buffers: Vec<FnBuffers<'s>>,
    spare_binds: Vec<Vec<(Name<'s>, BindKind)>>,
    outer_scratch: Vec<(crate::bytecode::SourceName, OuterRef)>,
    spare_name_spans: Vec<Vec<(Name<'s>, crate::lexer::Span)>>,
    spare_names: Vec<Vec<Name<'s>>>,
    spare_fn_refs: Vec<Vec<&'s Function<'s>>>,
    analysis: Option<analysis::Parts>,
}

impl Parts<'_> {
    /// The same buffers, emptied, for a compilation with another lifetime.
    fn relife<'b>(self) -> Parts<'b> {
        let mut chain_exits = self.chain_exits;
        chain_exits.clear();
        let mut outer_scratch = self.outer_scratch;
        outer_scratch.clear();
        Parts {
            fns: crate::arena::recycle(self.fns),
            chain_exits,
            spare_scopes: self.spare_scopes.into_iter().map(Scope::relife).collect(),
            spare_buffers: self
                .spare_buffers
                .into_iter()
                .map(FnBuffers::relife)
                .collect(),
            spare_binds: self
                .spare_binds
                .into_iter()
                .map(crate::arena::recycle)
                .collect(),
            outer_scratch,
            spare_name_spans: self
                .spare_name_spans
                .into_iter()
                .map(crate::arena::recycle)
                .collect(),
            spare_names: self
                .spare_names
                .into_iter()
                .map(crate::arena::recycle)
                .collect(),
            spare_fn_refs: self
                .spare_fn_refs
                .into_iter()
                .map(crate::arena::recycle)
                .collect(),
            analysis: self.analysis,
        }
    }
}

impl Drop for Compiler<'_, '_> {
    /// Gives the compiler's buffers back to the arena for the next compilation.
    fn drop(&mut self) {
        let parts = Parts {
            fns: std::mem::take(&mut self.fns),
            chain_exits: std::mem::take(&mut self.chain_exits),
            spare_scopes: std::mem::take(&mut self.spare_scopes),
            spare_buffers: std::mem::take(&mut self.spare_buffers),
            spare_binds: std::mem::take(&mut self.spare_binds),
            outer_scratch: std::mem::take(&mut self.outer_scratch),
            spare_name_spans: std::mem::take(&mut self.spare_name_spans),
            spare_names: std::mem::take(&mut self.spare_names),
            spare_fn_refs: std::mem::take(&mut self.spare_fn_refs),
            analysis: Some(
                std::mem::replace(&mut self.analysis, Analysis::new("", self.arena)).into_parts(),
            ),
        };
        self.arena.spare().compiler = Some(parts.relife());
    }
}

/// Marks a pending jump's target as the index of the next jump in its list (see
/// `Compiler::chain_jumps`); real targets are instruction indices below it.
const CHAINED: u32 = 1 << 31;

fn exact<T>(v: &mut Vec<T>) -> Vec<T> {
    let mut out = Vec::with_capacity(v.len());
    out.append(v);
    out
}

/// A compile-time description of one runtime environment around direct eval code.
#[derive(Debug, Clone)]
pub struct EvalEnv {
    /// Slot names.
    pub names: Arc<[Atom]>,
    /// Whether this is a `with` environment.
    pub is_with: bool,
}

type CResult<T> = Result<T, SyntaxError>;

/// The names a script or eval body declares with `var` or top-level function declarations.
#[must_use]
pub fn var_declared_names<'s>(body: &'s [Stmt<'s>]) -> Vec<Name<'s>> {
    let mut names = stmt::var_declared_names(body, true);
    names.extend(stmt::top_function_decls(body).iter().filter_map(|f| f.name));
    names
}

impl<'a, 's> Compiler<'a, 's> {
    /// Creates a compiler for `source`.
    pub fn new(
        atoms: &'a mut Atoms,
        arena: &'s crate::arena::Arena,
        src: &'s str,
        source: std::sync::Arc<str>,
        script_name: Arc<str>,
    ) -> Self {
        Self::placed(atoms, arena, src, source, script_name, None)
    }

    /// Creates a compiler for `source`, which is from `placement`.
    pub fn placed(
        atoms: &'a mut Atoms,
        arena: &'s crate::arena::Arena,
        src: &'s str,
        source: std::sync::Arc<str>,
        script_name: Arc<str>,
        placement: Option<Arc<crate::bytecode::Placement>>,
    ) -> Self {
        let script = crate::bytecode::Script::of(source.clone(), script_name, placement);
        Self::in_script(atoms, arena, src, source, Arc::new(script))
    }

    /// Creates a compiler for `source` whose code belongs to `script` (the script of the
    /// placeholder a lazily compiled function replaces: the same source, name and origin, so
    /// code from a cache keeps its mark).
    pub fn in_script(
        atoms: &'a mut Atoms,
        arena: &'s crate::arena::Arena,
        src: &'s str,
        source: std::sync::Arc<str>,
        script: Arc<crate::bytecode::Script>,
    ) -> Self {
        let parts = arena.spare().compiler.take().unwrap_or_default().relife();
        Self {
            atoms,
            arena,
            analysis: Analysis::with_parts(src, arena, parts.analysis),
            fns: parts.fns,
            script,
            source,
            completion_reg: None,
            array_value: None,
            plain_sum: None,
            chain_exits: parts.chain_exits,
            coverage: None,
            is_whole: false,
            class_part: None,
            leaves_at: u32::MAX,
            given_names: std::collections::BTreeMap::new(),
            self_name: None,
            field_name: None,
            outer: None,
            unit_strs: std::collections::HashMap::default(),
            text_strs: std::collections::HashMap::default(),
            spare_scopes: parts.spare_scopes,
            spare_buffers: parts.spare_buffers,
            spare_binds: parts.spare_binds,
            outer_scratch: parts.outer_scratch,
            spare_name_spans: parts.spare_name_spans,
            spare_names: parts.spare_names,
            spare_fn_refs: parts.spare_fn_refs,
        }
    }

    /// Counts how often the code runs, if the script is new and one that `coverage` wants.
    pub(crate) fn counted_new(
        mut self,
        coverage: Option<&'a mut crate::coverage::Coverage>,
    ) -> Self {
        let Some(coverage) = coverage else {
            return self;
        };
        if let Some(script) = Arc::get_mut(&mut self.script) {
            script.counted = coverage.script(&script.name, &self.source);
        }
        let mut own = self.counted(Some(coverage));
        own.is_whole = own.coverage.is_some();
        own
    }

    /// Counts how often the code runs, if its script is counted.
    pub(crate) fn counted(mut self, coverage: Option<&'a mut crate::coverage::Coverage>) -> Self {
        self.coverage = coverage.filter(|_| self.script.counted.is_some());
        self
    }

    /// Notes the script or module that is compiled now.
    fn count_whole(&mut self) {
        use crate::coverage::Kind;
        self.is_whole = false;
        let end = u32::try_from(self.source.len()).unwrap_or(u32::MAX);
        let span = crate::lexer::Span::new(0, end);
        if let (Some(coverage), Some(script)) = (&mut self.coverage, self.script.counted) {
            let counted = coverage.function(script, span, Kind::Whole, &ConstStr::empty());
            self.f().counted = counted;
            self.count(0, end);
        }
    }

    /// Notes a function. Its counters are those of the function that is compiled now if
    /// `is_compiled`.
    fn count_function(
        &mut self,
        span: crate::lexer::Span,
        kind: FunctionKind,
        name: Option<&ConstStr>,
        is_compiled: bool,
    ) {
        use crate::coverage::Kind;
        let (Some(coverage), Some(script)) = (&mut self.coverage, self.script.counted) else {
            return;
        };
        let kind = match (kind, self.class_part) {
            (FunctionKind::Getter, _) => Kind::Getter,
            (FunctionKind::Setter, _) => Kind::Setter,
            (FunctionKind::ClassInitializer, Some((class, false, _))) => Kind::Field(class),
            (FunctionKind::ClassInitializer, Some((class, true, _))) => Kind::Static(class),
            _ => Kind::Plain,
        };
        let span = match (kind, self.class_part) {
            (Kind::Field(_) | Kind::Static(_), Some((_, _, part))) => part,
            _ => span,
        };
        let given = self.given_names.get(&span.start);
        let (name, kind) = match (name.filter(|name| !name.is_empty()), given) {
            (Some(name), _) => (name.clone(), kind),
            // (That of a getter is told as it is.)
            (None, Some(given)) => (ConstStr::from_text(given), Kind::Plain),
            (None, None) => (ConstStr::empty(), kind),
        };
        let counted = coverage.function(script, span, kind, &name);
        if is_compiled {
            self.f().counted = counted;
            self.count(span.start, span.end);
        }
    }

    /// The code from here on is counted, as that of a range in the source.
    #[inline]
    fn count(&mut self, start: u32, end: u32) {
        if self.coverage.is_some() {
            self.count_range(start, end);
        }
    }

    fn count_range(&mut self, start: u32, end: u32) {
        if let Some(slot) = self.slot(start, end) {
            self.emit(Instr::Count { slot });
        }
    }

    /// A counter for a range. Without an instruction it stays at zero.
    fn slot(&mut self, start: u32, end: u32) -> Option<u32> {
        let (Some(coverage), Some(function)) = (&mut self.coverage, self.fns.last_mut()) else {
            return None;
        };
        function
            .counted
            .as_mut()
            .and_then(|counted| coverage.slot(counted, start, end))
    }

    /// What follows an `await` or `yield` that ends at `end` is counted.
    #[inline]
    fn count_resumed(&mut self, end: u32) {
        if self.coverage.is_some() {
            let next = places::skip_space(&self.source, end);
            let ends = self.source.as_bytes().get(next as usize) == Some(&b';');
            let start = if ends { next + 1 } else { end };
            if start != self.leaves_at {
                self.count_range(start, u32::MAX);
            }
        }
    }

    /// Notes names for functions in `value`, which is assigned to `target`.
    #[inline]
    fn note_names(&mut self, target: &crate::ast::Pattern<'s>, value: &crate::ast::Expr<'s>) {
        if self.coverage.is_none() {
            return;
        }
        let name = match target {
            crate::ast::Pattern::Ident(name, _) => Some(name.to_string()),
            target => crate::coverage::target_name(target),
        };
        if let Some(name) = name {
            crate::coverage::name_values(&name, value, 0, &mut |start, name| {
                self.given_names.entry(start).or_insert(name);
            });
        }
    }

    /// The branch `statement` is counted.
    #[inline]
    fn count_branch(&mut self, statement: &'s Stmt<'s>) {
        if self.coverage.is_some() {
            let span = crate::coverage::span_of(statement);
            self.count_range(span.start, span.end);
        }
    }

    /// What follows the statement `at` of `body` is counted, if that may be left early.
    #[inline]
    fn count_rest(&mut self, body: &'s [Stmt<'s>], at: usize) {
        if self.coverage.is_some()
            && let Some(start) = crate::coverage::rest_after(&body[at], &body[at + 1..])
        {
            self.count_range(start, u32::MAX);
        }
    }

    /// The operand `e` after an operator is counted, with the operator, which comes after `before`.
    #[inline]
    fn count_operand(&mut self, before: &'s crate::ast::Expr<'s>, e: &'s crate::ast::Expr<'s>) {
        if self.coverage.is_some() {
            let start = places::after(&self.source, before);
            self.count_range(start, e.span().end);
        }
    }

    /// A name for text that is not in the tree.
    fn name(&self, text: &str) -> Name<'s> {
        Name(self.arena.alloc_str(text))
    }

    /// A name for a static property key (UTF-16 text from the tree), decoded into the arena.
    fn key_name(&self, key: &crate::ast::PropKey<'s>) -> Option<Name<'s>> {
        let crate::ast::PropKey::Name(units) = key else {
            return None;
        };
        let mut buf = [0_u8; 64];
        if units.len() <= buf.len() && units.iter().all(|&u| u < 0x80) {
            for (b, &u) in buf.iter_mut().zip(units.iter()) {
                *b = u8::try_from(u).unwrap_or(b'?');
            }
            let text = std::str::from_utf8(&buf[..units.len()]).unwrap_or_default();
            return Some(self.name(text));
        }
        Some(self.name(&String::from_utf16_lossy(units)))
    }

    // ----- function contexts -----

    fn push_fn(&mut self, kind: FunctionKind, captures: Captures<'s>, strict: bool) {
        let all = captures.dynamic;
        let b = self.spare_buffers.pop().unwrap_or_default();
        self.fns.push(FnCtx {
            scopes: b.scopes,
            instrs: b.instrs,
            consts: b.consts,
            handlers: b.handlers,
            next_reg: 0,
            max_reg: 0,
            ics: 0,
            checkpoint_at: 0,
            env_depth: 0,
            jumps: b.jumps,
            resources: None,
            captures,
            all_captured: all,
            kind,
            is_async: false,
            is_generator: false,
            strict,
            is_derived: false,
            sloppy_eval: false,
            is_eval: false,
            is_module: false,
            counted: None,
            positions: b.positions,
            str_consts: b.str_consts,
            in_params: false,
            eval_top_depth: 0,
        });
    }

    /// The string constant for UTF-16 text from the tree. Short text (names, keys and most
    /// literals) is the runtime's atom string, so every compilation shares one copy and the
    /// runtime finds the atom without copying again; longer text is shared per compilation.
    fn cstr_units(&mut self, u: &'s [u16]) -> ConstStr {
        if u.len() <= SHORT_STR {
            return self.atom_str(u);
        }
        self.unit_strs
            .entry(u)
            .or_insert_with(|| ConstStr::from_slice(u))
            .clone()
    }

    /// The string constant for a name from the tree (see [`Self::cstr_units`]).
    fn cstr(&mut self, t: &'s str) -> ConstStr {
        if t.len() <= SHORT_STR {
            let mut buf = [0_u16; SHORT_STR];
            let mut n = 0;
            for u in t.encode_utf16() {
                buf[n] = u;
                n += 1;
            }
            return self.atom_str(&buf[..n]);
        }
        self.text_strs
            .entry(t)
            .or_insert_with(|| ConstStr::from(t))
            .clone()
    }

    /// The constant index of the string constant for `t` (see [`Self::cstr`]).
    fn str_const_of(&mut self, t: &'s str) -> u32 {
        let s = self.cstr(t);
        self.str_const(s)
    }

    /// The constant index of the string constant for `u` (see [`Self::cstr_units`]).
    fn str_const_of_units(&mut self, u: &'s [u16]) -> u32 {
        let s = self.cstr_units(u);
        self.str_const(s)
    }

    /// The atom string for `u`, interning it.
    fn atom_str(&mut self, u: &[u16]) -> ConstStr {
        let a = self.atoms.intern(u);
        self.atoms
            .string(a)
            .cloned()
            .unwrap_or_else(|| ConstStr::from_slice(u))
    }

    /// A scope, reusing a closed one when there is one.
    fn new_scope(&mut self, kind: ScopeKind) -> Scope<'s> {
        let Some(mut s) = self.spare_scopes.pop() else {
            return Scope::new(kind);
        };
        s.kind = kind;
        s.bindings.clear();
        s.env_names.clear();
        s.has_env = false;
        s.no_tdz_elision = false;
        s
    }

    /// Keeps a closed scope for reuse.
    fn recycle_scope(&mut self, s: Scope<'s>) {
        if self.spare_scopes.len() < 64 {
            self.spare_scopes.push(s);
        }
    }

    /// Keeps a finished function context's buffers for reuse.
    fn recycle_buffers(&mut self, mut ctx: FnCtx<'s>) {
        while let Some(s) = ctx.scopes.pop() {
            self.recycle_scope(s);
        }
        ctx.instrs.clear();
        ctx.consts.clear();
        ctx.handlers.clear();
        ctx.jumps.clear();
        ctx.positions.clear();
        ctx.str_consts.clear();
        if self.spare_buffers.len() < 16 {
            self.spare_buffers.push(FnBuffers {
                scopes: ctx.scopes,
                instrs: ctx.instrs,
                consts: ctx.consts,
                handlers: ctx.handlers,
                jumps: ctx.jumps,
                positions: ctx.positions,
                str_consts: ctx.str_consts,
            });
        }
    }

    fn f(&mut self) -> &mut FnCtx<'s> {
        self.fns.last_mut().expect("function context")
    }

    fn fr(&self) -> &FnCtx<'s> {
        self.fns.last().expect("function context")
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_fn(
        &mut self,
        name: ConstStr,
        length: u32,
        param_regs: u16,
        span: (u32, u32),
        needs_args: bool,
        is_class_constructor: bool,
    ) -> CResult<Arc<Code>> {
        crate::stack::finish()?;
        let mut ctx = self.fns.pop().expect("function context");
        // Compiled code lives as long as its closures: it gets exact-size copies (the encoder
        // reads the instructions, handlers and positions in place), and the buffers go back
        // for the next function.
        let consts = exact(&mut ctx.consts);
        let this_mode = if ctx.kind == FunctionKind::Arrow {
            ThisMode::Lexical
        } else if ctx.strict {
            ThisMode::Strict
        } else {
            ThisMode::Sloppy
        };
        let num_regs = place_undefined_register(&mut ctx.instrs, ctx.max_reg.max(param_regs));
        let enc = crate::bytecode::encode::encode(&mut ctx.instrs, &ctx.handlers, &ctx.positions);
        let code = Arc::new(Code {
            name,
            body: Some(Box::new(crate::bytecode::Body {
                code: enc.code,
                names: enc.names,
                extra: crate::bytecode::Extra::new(enc.handlers, Box::default()),
                positions: enc.positions,
            })),
            consts: consts.into_boxed_slice(),
            length,
            num_regs,
            param_regs,
            needs_args,
            kind: ctx.kind,
            is_async: ctx.is_async,
            is_generator: ctx.is_generator,
            strict: ctx.strict,
            this_mode,
            ic_props: enc.prop_sites,
            ic_globals: enc.global_sites,
            script: self.script.clone(),
            span,
            is_class_constructor,
            is_derived: ctx.is_derived,
            is_module: ctx.is_module,
            lazy: None,
        });
        self.recycle_buffers(ctx);
        crate::bytecode::note_compiled(&code, enc.instructions, enc.wide);
        Ok(code)
    }

    // ----- emission -----

    fn emit(&mut self, i: Instr) -> u32 {
        let f = self.f();
        f.instrs.push(i);
        u32::try_from(f.instrs.len() - 1).unwrap_or(u32::MAX)
    }

    fn here(&self) -> u32 {
        u32::try_from(self.fr().instrs.len()).unwrap_or(u32::MAX)
    }

    fn mark_position(&mut self, offset: u32) {
        let pc = self.here();
        let f = self.f();
        if f.positions.last().is_none_or(|p| p.1 != offset) {
            f.positions.push((pc, offset));
        }
    }

    /// Points the jump at `at` to `target`, and every jump chained to it (see
    /// [`Self::chain_jumps`]).
    fn patch(&mut self, at: u32, target: u32) {
        let mut at = at;
        loop {
            let old = self.patch_one(at, target);
            if old == u32::MAX || old & CHAINED == 0 {
                break;
            }
            at = old & !CHAINED;
        }
    }

    /// Joins two pending jumps (`later` emitted after `head`) into one list that a single
    /// [`Self::patch`] points at one target; returns the list.
    fn chain_jumps(&mut self, head: u32, later: u32) -> u32 {
        // `later` may be a list itself: link its last jump to `head`.
        let mut at = later;
        loop {
            let old = self.patch_one(at, CHAINED | head);
            if old == u32::MAX || old & CHAINED == 0 {
                break;
            }
            // Not the end: restore the link and go on.
            self.patch_one(at, old);
            at = old & !CHAINED;
        }
        later
    }

    /// Sets one jump's target; returns the old one.
    fn patch_one(&mut self, at: u32, target: u32) -> u32 {
        let instr = &mut self.f().instrs[at as usize];
        match instr {
            Instr::Jmp { target: t }
            | Instr::JmpTrue { target: t, .. }
            | Instr::JmpFalse { target: t, .. }
            | Instr::JmpNullish { target: t, .. }
            | Instr::JmpNotNullish { target: t, .. }
            | Instr::JmpUndefined { target: t, .. }
            | Instr::JmpNotUndefined { target: t, .. }
            | Instr::JmpStrictEq { target: t, .. }
            | Instr::JmpTypeof { target: t, .. }
            | Instr::JmpCmp { target: t, .. }
            | Instr::IterNext { done: t, .. }
            | Instr::ForInNext { done: t, .. }
            | Instr::DisposeNext { done: t, .. }
            | Instr::IterCall { missing: t, .. }
            | Instr::ResumeDispatch { ret_target: t, .. } => std::mem::replace(t, target),
            _ => u32::MAX,
        }
    }

    fn patch_here(&mut self, at: u32) {
        let h = self.here();
        self.patch(at, h);
    }

    fn jmp(&mut self) -> u32 {
        self.emit(Instr::Jmp { target: u32::MAX })
    }

    fn reg(&mut self) -> Reg {
        let f = self.f();
        let r = f.next_reg;
        f.next_reg += 1;
        f.max_reg = f.max_reg.max(f.next_reg);
        r
    }

    fn regs(&mut self, n: u16) -> Reg {
        let f = self.f();
        let r = f.next_reg;
        f.next_reg += n;
        f.max_reg = f.max_reg.max(f.next_reg);
        r
    }

    fn mark(&self) -> u16 {
        self.fr().next_reg
    }

    fn free_to(&mut self, m: u16) {
        self.f().next_reg = m;
    }

    fn konst(&mut self, c: Const) -> u32 {
        let f = self.f();
        f.consts.push(c);
        u32::try_from(f.consts.len() - 1).unwrap_or(u32::MAX)
    }

    fn str_const(&mut self, s: ConstStr) -> u32 {
        // Reuse identical string constants (found by text: a function can have thousands).
        if let Some(&i) = self.fr().str_consts.get(&s) {
            return i;
        }
        let i = self.konst(Const::String(s.clone()));
        self.f().str_consts.insert(s, i);
        i
    }

    fn atom(&mut self, s: &str) -> u32 {
        self.atoms.intern_str(s).0
    }

    fn ic(&mut self) -> u32 {
        let f = self.f();
        f.ics += 1;
        f.ics - 1
    }

    fn throw_error(&mut self, kind: ErrorKind, msg: &'static str) {
        let msg = self.str_const_of(msg);
        self.emit(Instr::ThrowError { kind, msg });
    }

    // ----- scopes -----

    fn is_captured(&self, name: &str) -> bool {
        // Private names stay reachable from direct eval inside class bodies.
        if name.starts_with('#') {
            return true;
        }
        let f = self.fr();
        f.all_captured || f.captures.names.contains(name)
    }

    /// Opens a scope declaring `names` (name, kind). Captured bindings get environment slots;
    /// the others get fresh registers. Emits `PushEnv` when needed and TDZ initialization.
    fn open_scope(&mut self, kind: ScopeKind, names: &[(Name<'s>, BindKind)], var_scope: bool) {
        let mut scope = self.new_scope(kind);
        for (n, k) in names {
            if scope.bindings.contains_key(n) {
                continue;
            }
            let captured = self.is_captured(n) || matches!(k, BindKind::Import(_));
            let loc = if captured {
                let slot = u16::try_from(scope.env_names.len()).unwrap_or(u16::MAX);
                let flags = u8::from(*k == BindKind::Const || *k == BindKind::FnName)
                    | (u8::from(k.lexical()) << 1);
                scope.env_names.push((*n, flags));
                Loc::Env(slot)
            } else {
                Loc::Reg(self.reg())
            };
            scope.bindings.insert(
                *n,
                Binding {
                    loc,
                    kind: *k,
                    initialized: !k.lexical(),
                },
            );
        }
        if !scope.env_names.is_empty() {
            scope.has_env = true;
            let names: Arc<[Atom]> = scope
                .env_names
                .iter()
                .map(|(n, _)| self.atoms.intern_str(n))
                .collect::<Vec<_>>()
                .into();
            let consts: Arc<[u8]> = scope
                .env_names
                .iter()
                .map(|(_, c)| *c)
                .collect::<Vec<_>>()
                .into();
            let idx = self.konst(Const::Names(Arc::new(crate::bytecode::EnvLayout {
                names,
                flags: consts,
            })));
            let size = u16::try_from(scope.env_names.len()).unwrap_or(u16::MAX);
            self.emit(Instr::PushEnv {
                size,
                names: idx,
                flags: u8::from(var_scope),
            });
            self.f().env_depth += 1;
        } else if var_scope && (self.fr().sloppy_eval || self.fr().is_eval) {
            // Sloppy eval needs a variable environment to receive new `var`s.
            scope.has_env = true;
            let idx = self.konst(Const::Names(Arc::new(crate::bytecode::EnvLayout {
                names: Arc::from(Vec::new()),
                flags: Arc::from(Vec::new()),
            })));
            self.emit(Instr::PushEnv {
                size: 0,
                names: idx,
                flags: 1,
            });
            self.f().env_depth += 1;
        }
        // Lexical registers start in the TDZ.
        for b in scope.bindings.values() {
            if b.kind.lexical()
                && let Loc::Reg(r) = b.loc
            {
                self.emit(Instr::LoadEmpty { dst: r });
            }
        }
        self.f().scopes.push(scope);
    }

    fn close_scope(&mut self) {
        let scope = self.f().scopes.pop().expect("scope");
        if scope.has_env {
            self.emit(Instr::PopEnv);
            self.f().env_depth -= 1;
        }
        self.recycle_scope(scope);
    }

    /// Closes a scope at compile time only (the code path already left it).
    fn drop_scope(&mut self) {
        let scope = self.f().scopes.pop().expect("scope");
        if scope.has_env {
            self.f().env_depth -= 1;
        }
        self.recycle_scope(scope);
    }

    fn resolve(&self, name: &str) -> Resolved {
        self.resolve_from(name, false)
    }

    /// `(register, kind, TDZ check)` when `name` resolves to a register binding of the
    /// function being compiled: what [`Self::resolve`] says as `Resolved::Local`, found
    /// without searching the enclosing functions when it is not one.
    fn local_binding(&self, name: &str) -> Option<(Reg, BindKind, bool)> {
        for scope in self.fr().scopes.iter().rev() {
            if matches!(scope.kind, ScopeKind::With | ScopeKind::EvalOuter) {
                return None;
            }
            if let Some(b) = scope.bindings.get(name) {
                return match b.loc {
                    Loc::Reg(reg) if !matches!(b.kind, BindKind::Import(_)) => Some((
                        reg,
                        b.kind,
                        b.kind.lexical() && (!b.initialized || scope.no_tdz_elision),
                    )),
                    _ => None,
                };
            }
        }
        None
    }

    /// Resolves `name` from the current point, or (`from_inner`) from inside a function
    /// nested at the current point, for which every function on the stack is an outer one.
    fn resolve_from(&self, name: &str, from_inner: bool) -> Resolved {
        let mut depth: u16 = 0;
        let nfns = self.fns.len();
        for (fi, f) in self.fns.iter().enumerate().rev() {
            let current = !from_inner && fi + 1 == nfns;
            for scope in f.scopes.iter().rev() {
                if scope.kind == ScopeKind::With {
                    return Resolved::Dynamic(0);
                }
                if scope.kind == ScopeKind::EvalOuter {
                    return Resolved::Dynamic(0);
                }
                if let Some(b) = scope.bindings.get(name) {
                    if let BindKind::Import(idx) = b.kind {
                        return Resolved::Import(idx);
                    }
                    let check =
                        b.kind.lexical() && !(current && b.initialized && !scope.no_tdz_elision);
                    return match b.loc {
                        Loc::Reg(reg) if current => Resolved::Local {
                            reg,
                            kind: b.kind,
                            check,
                        },
                        Loc::Reg(_) => Resolved::Dynamic(0),
                        Loc::Env(slot) => Resolved::Env {
                            depth,
                            slot,
                            kind: b.kind,
                            check: b.kind.lexical()
                                && (!current || !b.initialized || scope.no_tdz_elision),
                        },
                    };
                }
                if scope.has_env {
                    depth += 1;
                }
            }
            // `this`, `new.target`, the home object and the callee belong to the nearest
            // non-arrow function: an unbound one is read from the frame, never from an
            // enclosing function's environment.
            if name.starts_with('%') && f.kind != FunctionKind::Arrow && !f.is_eval {
                return Resolved::Global(0);
            }
            if f.sloppy_eval || f.is_eval {
                return Resolved::Dynamic(0);
            }
        }
        match self.outer.as_ref().map(|o| o.get(&self.source, name)) {
            None | Some(OuterRef::Global) => Resolved::Global(0),
            Some(OuterRef::Dynamic) => Resolved::Dynamic(0),
            Some(OuterRef::Import(idx)) => Resolved::Import(idx),
            Some(OuterRef::Env {
                depth: d,
                slot,
                kind,
            }) => Resolved::Env {
                depth: depth + d,
                slot,
                kind,
                check: kind.lexical(),
            },
        }
    }

    /// How `name` resolves from inside a function nested at the current point (for compiling
    /// that function later).
    fn outer_ref(&self, name: &str) -> OuterRef {
        match self.resolve_from(name, true) {
            Resolved::Global(_) => OuterRef::Global,
            Resolved::Import(idx) => OuterRef::Import(idx),
            Resolved::Env {
                depth, slot, kind, ..
            } => OuterRef::Env { depth, slot, kind },
            Resolved::Dynamic(_) | Resolved::Local { .. } => OuterRef::Dynamic,
        }
    }

    /// The placeholder code of a function compiled on its first call.
    fn lazy_stub(
        &mut self,
        func: &'s Function<'s>,
        lazy: &'s crate::ast::LazyFunction<'s>,
        name: Option<ConstStr>,
        self_binding: bool,
    ) -> Arc<Code> {
        let source = self.source.clone();
        let name = name
            .or_else(|| func.name.map(|n| self.cstr(n.0)))
            .unwrap_or_else(ConstStr::empty);
        // A name no binding can have shows how unbound names resolve.
        let fallback = self.outer_ref(" ");
        // Built in a reused buffer, so the table is one exact-size allocation.
        let mut names = std::mem::take(&mut self.outer_scratch);
        names.clear();
        names.extend(lazy.ref_entries(&source).filter_map(|(sn, n)| {
            let r = self.outer_ref(n);
            (r != fallback).then_some((sn, r))
        }));
        let extra: Box<[Arc<str>]> = if names.iter().any(|n| n.0.start == u32::MAX - 1) {
            lazy.refs_extra.iter().map(|&n| Arc::from(n)).collect()
        } else {
            Box::default()
        };
        // Sorted by text for `OuterNames::get`.
        names.sort_unstable_by(|a, b| a.0.text(&source, &extra).cmp(b.0.text(&source, &extra)));
        let table: Box<[(crate::bytecode::SourceName, OuterRef)]> = names.as_slice().into();
        self.outer_scratch = names;
        let names = table;
        let outer = OuterNames {
            names,
            extra,
            fallback,
            derived: self.this_may_be_uninit(),
        };
        let this_mode = if func.kind == FunctionKind::Arrow {
            ThisMode::Lexical
        } else if func.strict {
            ThisMode::Strict
        } else {
            ThisMode::Sloppy
        };
        let code = Arc::new(Code {
            name,
            body: None,
            consts: Box::default(),
            length: lazy.length,
            num_regs: 0,
            param_regs: 0,
            needs_args: false,
            kind: func.kind,
            is_async: func.is_async,
            is_generator: func.is_generator,
            strict: func.strict,
            this_mode,
            ic_props: 0,
            ic_globals: 0,
            script: self.script.clone(),
            span: (func.span.start, func.span.end),
            is_class_constructor: false,
            is_derived: func.kind == FunctionKind::DerivedConstructor,
            is_module: false,
            lazy: Some(Box::new(LazyCode {
                offset: lazy.offset,
                ctx: lazy.ctx,
                outer_static_block: lazy.outer_static_block,
                binding_name: lazy
                    .name
                    .map(|n| crate::bytecode::BindingName::new(n.0, &source)),
                self_binding,
                outer,
                skip: crate::bytecode::SkipData::new(self.arena.skip_copy(lazy.skip)),
                decoded: std::sync::OnceLock::new(),
                cached: None,
            })),
        });
        crate::bytecode::stats::note_placeholder(&code);
        code
    }

    /// Compiles a lazily compiled function, parsed again from its source, in the context its
    /// placeholder `code` recorded.
    ///
    /// # Errors
    ///
    /// * Reserved for compile-time limits.
    pub fn compile_lazy(
        &mut self,
        func: &'s Function<'s>,
        code: &Code,
        lazy: &LazyCode,
    ) -> CResult<Arc<Code>> {
        self.outer = Some(lazy.outer.clone());
        if lazy.self_binding {
            let src = self.source.clone();
            self.self_name = lazy.binding_name.as_ref().map(|n| self.name(n.text(&src)));
        }
        self.compile_function_with(func, Some(code.name.clone()), None)
    }

    /// Resolves and interns the name for global / dynamic results.
    fn resolve_name(&mut self, name: &str) -> Resolved {
        match self.resolve(name) {
            Resolved::Global(_) => Resolved::Global(self.atom(name)),
            Resolved::Dynamic(_) => Resolved::Dynamic(self.atom(name)),
            r => r,
        }
    }

    fn binding_mut(&mut self, name: &str) -> Option<&mut Binding> {
        let f = self.f();
        for scope in f.scopes.iter_mut().rev() {
            if let Some(b) = scope.bindings.get_mut(name) {
                return Some(b);
            }
            if scope.kind == ScopeKind::With {
                return None;
            }
        }
        None
    }

    /// Loads an identifier into `dst`.
    fn load_name(&mut self, name: &str, dst: Reg) {
        match self.resolve_name(name) {
            Resolved::Local { reg, check, .. } => {
                if reg != dst {
                    self.emit(Instr::Mov { dst, src: reg });
                }
                if check {
                    let n = self.atom(name);
                    self.emit(Instr::CheckTdz { src: dst, name: n });
                }
            }
            Resolved::Env {
                depth, slot, check, ..
            } => {
                self.emit(Instr::GetEnv { dst, depth, slot });
                if check {
                    let n = self.atom(name);
                    self.emit(Instr::CheckTdz { src: dst, name: n });
                }
            }
            Resolved::Global(n) => {
                let ic = self.ic();
                self.emit(Instr::GetGlobal { dst, name: n, ic });
            }
            Resolved::Dynamic(n) => {
                self.emit(Instr::GetName { dst, name: n });
            }
            Resolved::Import(idx) => {
                self.emit(Instr::GetImport { dst, idx });
            }
        }
    }

    /// Stores `src` into a binding (assignment semantics: TDZ and const checks).
    fn store_name(&mut self, name: &str, src: Reg) {
        match self.resolve_name(name) {
            Resolved::Local { reg, kind, check } => {
                if check {
                    let t = self.reg();
                    self.emit(Instr::Mov { dst: t, src: reg });
                    let n = self.atom(name);
                    self.emit(Instr::CheckTdz { src: t, name: n });
                    self.free_to(t);
                }
                match kind {
                    BindKind::Const => {
                        let n = self.atom(name);
                        self.emit(Instr::ThrowConstAssign { name: n });
                    }
                    BindKind::FnName => {
                        if self.fr().strict {
                            let n = self.atom(name);
                            self.emit(Instr::ThrowConstAssign { name: n });
                        }
                    }
                    _ => {
                        if reg != src {
                            self.emit(Instr::Mov { dst: reg, src });
                        }
                    }
                }
            }
            Resolved::Env {
                depth,
                slot,
                kind,
                check,
            } => {
                if check {
                    let t = self.reg();
                    self.emit(Instr::GetEnv {
                        dst: t,
                        depth,
                        slot,
                    });
                    let n = self.atom(name);
                    self.emit(Instr::CheckTdz { src: t, name: n });
                    self.free_to(t);
                }
                match kind {
                    BindKind::Const => {
                        let n = self.atom(name);
                        self.emit(Instr::ThrowConstAssign { name: n });
                    }
                    BindKind::FnName => {
                        if self.fr().strict {
                            let n = self.atom(name);
                            self.emit(Instr::ThrowConstAssign { name: n });
                        }
                    }
                    _ => {
                        self.emit(Instr::SetEnv { depth, slot, src });
                    }
                }
            }
            Resolved::Global(n) => {
                let ic = self.ic();
                self.emit(Instr::SetGlobal { name: n, src, ic });
            }
            Resolved::Dynamic(n) => {
                self.emit(Instr::SetName { name: n, src });
            }
            Resolved::Import(_) => {
                let n = self.atom(name);
                self.emit(Instr::ThrowConstAssign { name: n });
            }
        }
    }

    /// Initializes a declared binding (no TDZ / const checks) and marks it initialized.
    fn init_name(&mut self, name: &str, src: Reg) {
        match self.resolve_name(name) {
            Resolved::Local { reg, .. } => {
                if reg != src {
                    self.emit(Instr::Mov { dst: reg, src });
                }
            }
            Resolved::Env { depth, slot, .. } => {
                self.emit(Instr::SetEnv { depth, slot, src });
            }
            Resolved::Global(n) => {
                self.emit(Instr::InitGlobalLex { name: n, src });
            }
            Resolved::Dynamic(n) => {
                self.emit(Instr::InitName { name: n, src });
            }
            Resolved::Import(_) => {}
        }
        if let Some(b) = self.binding_mut(name) {
            b.initialized = true;
        }
    }

    /// Loads a derived constructor's `this` to return it, unchecked: `Return` throws the
    /// `ReferenceError` for an uninitialized one in the caller's realm.
    pub(crate) fn load_this_unchecked(&mut self, dst: Reg) {
        match self.resolve(THIS) {
            Resolved::Local { reg, .. } => {
                self.emit(Instr::Mov { dst, src: reg });
            }
            Resolved::Env { depth, slot, .. } => {
                self.emit(Instr::GetEnv { dst, depth, slot });
            }
            _ => self.load_this(dst),
        }
    }

    /// Whether `this` is the frame's own binding, read with no check (`load_this` emits
    /// `LoadThis`).
    pub(super) fn this_is_frame_this(&self) -> bool {
        !matches!(
            self.resolve(THIS),
            Resolved::Local { .. } | Resolved::Env { .. } | Resolved::Dynamic(_)
        )
    }

    /// Loads `this` (respecting derived-constructor TDZ and arrow capture).
    fn load_this(&mut self, dst: Reg) {
        match self.resolve(THIS) {
            Resolved::Local { reg, .. } => {
                self.emit(Instr::Mov { dst, src: reg });
                if self.this_may_be_uninit() {
                    self.emit(Instr::CheckThis { src: dst });
                }
            }
            Resolved::Env { depth, slot, .. } => {
                self.emit(Instr::GetEnv { dst, depth, slot });
                self.emit(Instr::CheckThis { src: dst });
            }
            Resolved::Dynamic(_) => {
                let n = self.atom(THIS);
                self.emit(Instr::GetName { dst, name: n });
                self.emit(Instr::CheckThis { src: dst });
            }
            _ => {
                self.emit(Instr::LoadThis { dst });
            }
        }
    }

    fn this_may_be_uninit(&self) -> bool {
        self.fns.iter().any(|f| f.is_derived) || self.outer.as_ref().is_some_and(|o| o.derived)
    }

    fn load_special(&mut self, name: &str, dst: Reg) {
        match self.resolve(name) {
            Resolved::Local { reg, .. } => {
                self.emit(Instr::Mov { dst, src: reg });
            }
            Resolved::Env { depth, slot, .. } => {
                self.emit(Instr::GetEnv { dst, depth, slot });
            }
            Resolved::Dynamic(_) => {
                let n = self.atom(name);
                self.emit(Instr::GetName { dst, name: n });
            }
            _ => {
                let i = match name {
                    NEW_TARGET => Instr::LoadNewTarget { dst },
                    HOME => Instr::LoadHome { dst },
                    CALLEE => Instr::LoadCallee { dst },
                    _ => Instr::LoadUndef { dst },
                };
                self.emit(i);
            }
        }
    }

    // ----- entry points -----

    /// Compiles a script or module body.
    ///
    /// # Errors
    ///
    /// * A compile-time error (none are expected after parsing; reserved for limits).
    pub fn compile_program(&mut self, program: &'s Program<'s>) -> CResult<Arc<Code>> {
        if program.module {
            return Err(SyntaxError::new("use compile_module for modules", 0));
        }
        let captures = self.analysis.captures(program.parsed, &[], program.body);
        // With a direct eval (or `with`) in the script, block bindings it can see live in
        // named environments; script-level declarations are global either way.
        let dynamic = captures.dynamic;
        self.push_fn(FunctionKind::Normal, captures, program.strict);
        self.f().all_captured = dynamic;
        self.f().is_async = program.has_top_level_await;
        let len = u32::try_from(self.source.len()).unwrap_or(u32::MAX);
        self.count_whole();
        self.compile_script_body(program.body, false)?;
        self.finish_fn(ConstStr::empty(), 0, 0, (0, len), false, false)
    }

    fn compile_script_body(&mut self, body: &'s [Stmt<'s>], is_eval: bool) -> CResult<()> {
        let mut decls = crate::bytecode::GlobalDecls {
            eval: is_eval,
            ..Default::default()
        };
        let var_names = stmt::var_declared_names(body, true);
        let fn_decls = stmt::top_function_decls(body);
        for n in &var_names {
            decls.vars.push(self.atoms.intern_str(n));
        }
        for f in &fn_decls {
            if let Some(n) = &f.name {
                decls.functions.push(self.atoms.intern_str(n));
            }
        }
        if !is_eval {
            for (n, is_const) in stmt::lexically_declared_names(body) {
                decls.lexical.push((self.atoms.intern_str(&n), is_const));
            }
        }
        let idx = self.konst(Const::Globals(Arc::new(decls)));
        self.emit(Instr::DeclareGlobals { idx });
        // Arrow functions read the script's `this` from an environment, as they do a function's.
        let shares_this = self.is_captured(THIS);
        if shares_this {
            self.open_scope(ScopeKind::Block, &[(Name(THIS), BindKind::Hidden)], false);
            let r = self.reg();
            self.emit(Instr::LoadThis { dst: r });
            self.init_name(THIS, r);
            self.free_to(r);
        }
        self.open_scope(ScopeKind::Script, &[], false);
        if is_eval {
            let lex = stmt::lexical_bindings(body);
            self.open_scope(ScopeKind::Block, &lex, false);
        }
        // Hoisted function declarations.
        for f in fn_decls {
            let r = self.reg();
            let code = self.compile_function(f, None)?;
            let idx = self.konst(Const::Function(code));
            self.emit(Instr::NewClosure { dst: r, idx });
            let name = f.name.unwrap_or(Name(""));
            let n = self.atom(&name);
            let ic = self.ic();
            self.emit(Instr::SetGlobal {
                name: n,
                src: r,
                ic,
            });
            self.free_to(r);
        }
        let result = self.reg();
        self.emit(Instr::LoadUndef { dst: result });
        self.completion_reg = Some(result);
        for (at, s) in body.iter().enumerate() {
            self.stmt(s)?;
            self.count_rest(body, at);
        }
        self.completion_reg = None;
        if is_eval {
            self.drop_scope();
        }
        self.drop_scope();
        if shares_this {
            self.drop_scope();
        }
        self.emit(Instr::Return { src: result });
        Ok(())
    }

    /// Compiles direct or indirect eval code.
    ///
    /// # Errors
    ///
    /// * Reserved for compile-time limits.
    pub fn compile_eval(
        &mut self,
        program: &'s Program<'s>,
        outer: &[EvalEnv],
        direct: bool,
        this_in_env: bool,
    ) -> CResult<Arc<Code>> {
        let captures = self.analysis.captures(program.parsed, &[], program.body);
        // Outer runtime environments, outermost first.
        self.push_fn(FunctionKind::Normal, Captures::default(), program.strict);
        for e in outer.iter().rev() {
            let mut s = self.new_scope(if e.is_with {
                ScopeKind::With
            } else {
                ScopeKind::EvalOuter
            });
            s.has_env = true;
            self.f().scopes.push(s);
        }
        let _ = this_in_env;
        let mut caps = captures;
        caps.dynamic = true;
        self.push_fn(FunctionKind::Normal, caps, program.strict);
        self.f().is_eval = direct;
        if program.strict {
            // Strict eval gets its own variable environment.
            self.f().is_eval = true;
            let mut vars: Vec<(Name<'s>, BindKind)> = stmt::var_declared_names(program.body, true)
                .into_iter()
                .map(|n| (n, BindKind::Var))
                .collect();
            for f in stmt::top_function_decls(program.body) {
                if let Some(n) = &f.name {
                    vars.push((*n, BindKind::Var));
                }
            }
            self.open_scope(ScopeKind::Function, &vars, true);
            self.compile_eval_body(program.body)?;
        } else if !direct {
            // Sloppy indirect eval: global vars, eval-local lexical declarations.
            self.f().is_eval = false;
            self.compile_script_body(program.body, true)?;
        } else {
            // Sloppy direct eval: vars go to the caller's variable environment. Every name is
            // checked (functions last to first, then vars) before any is declared.
            let fns: Vec<u32> = stmt::top_function_decls(program.body)
                .iter()
                .filter_map(|f| f.name.as_ref())
                .map(|n| self.atom(n))
                .collect();
            let vars: Vec<u32> = stmt::var_declared_names(program.body, true)
                .iter()
                .map(|n| self.atom(n))
                .collect();
            for &name in fns.iter().rev() {
                self.emit(Instr::EvalCheckVar {
                    name,
                    function: true,
                });
            }
            for &name in &vars {
                self.emit(Instr::EvalCheckVar {
                    name,
                    function: false,
                });
            }
            for n in stmt::var_declared_names(program.body, true) {
                let a = self.atom(&n);
                self.emit(Instr::EvalDeclareVar {
                    name: a,
                    function: false,
                });
            }
            for f in stmt::top_function_decls(program.body) {
                if let Some(n) = &f.name {
                    let a = self.atom(n);
                    self.emit(Instr::EvalDeclareVar {
                        name: a,
                        function: true,
                    });
                }
            }
            self.open_scope(ScopeKind::Block, &[], false);
            self.compile_eval_body(program.body)?;
        }
        let len = u32::try_from(self.source.len()).unwrap_or(u32::MAX);
        let code = self.finish_fn(ConstStr::empty(), 0, 0, (0, len), false, false)?;
        self.fns.pop();
        Ok(code)
    }

    fn compile_eval_body(&mut self, body: &'s [Stmt<'s>]) -> CResult<()> {
        let lex: Vec<(Name<'s>, BindKind)> = stmt::lexical_bindings(body);
        self.open_scope(ScopeKind::Block, &lex, false);
        self.f().eval_top_depth = self.fr().scopes.len();
        for f in stmt::top_function_decls(body) {
            let r = self.reg();
            let code = self.compile_function(f, None)?;
            let idx = self.konst(Const::Function(code));
            self.emit(Instr::NewClosure { dst: r, idx });
            let name = f.name.unwrap_or(Name(""));
            self.store_name(&name, r);
            self.free_to(r);
        }
        let result = self.reg();
        self.emit(Instr::LoadUndef { dst: result });
        self.completion_reg = Some(result);
        for (at, s) in body.iter().enumerate() {
            self.stmt(s)?;
            self.count_rest(body, at);
        }
        self.completion_reg = None;
        self.drop_scope();
        self.drop_scope();
        self.emit(Instr::Return { src: result });
        Ok(())
    }

    /// Compiles a function (declaration, expression, arrow, method).
    ///
    /// # Errors
    ///
    /// * Reserved for compile-time limits.
    pub fn compile_function(
        &mut self,
        func: &'s Function<'s>,
        name: Option<ConstStr>,
    ) -> CResult<Arc<Code>> {
        self.compile_function_with(func, name, None)
    }
}

/// Compiler state shared across statement compilation (completion values).
impl<'s> Compiler<'_, 's> {
    #[allow(clippy::too_many_lines)] // Function prologue steps follow the spec's ordered list.
    fn compile_function_with(
        &mut self,
        func: &'s Function<'s>,
        name: Option<ConstStr>,
        class: Option<&class::ClassInfo>,
    ) -> CResult<Arc<Code>> {
        let self_name = self.self_name.take();
        let field_name = self.field_name.take();
        if let Some(lazy) = &func.lazy
            && class.is_none()
        {
            let code = self.lazy_stub(func, lazy, name, self_name.is_some());
            self.count_function(func.span, func.kind, Some(&code.name), false);
            return Ok(code);
        }
        let mut captures = self.analysis.captures(func.parsed, func.params, func.body);
        if func.has_direct_eval {
            captures.dynamic = true;
        }
        let saved_completion = self.completion_reg.take();
        self.push_fn(func.kind, captures, func.strict);
        {
            let f = self.f();
            f.is_async = func.is_async;
            f.is_generator = func.is_generator;
            f.is_derived = func.kind == FunctionKind::DerivedConstructor;
            f.sloppy_eval = func.has_direct_eval && !func.strict;
        }
        if std::mem::take(&mut self.is_whole) {
            self.count_whole();
        } else if self.coverage.is_some() && class.is_none_or(|class| !class.is_default) {
            let own = func.name.map(|name| self.cstr(name.0));
            self.count_function(func.span, func.kind, name.as_ref().or(own.as_ref()), true);
        }
        // (Classes in it have parts of their own.)
        let class_part = self.class_part.take();
        let is_arrow = func.kind == FunctionKind::Arrow;
        let simple = func.simple_params;
        let param_count =
            u16::try_from(func.params.iter().filter(|p| !p.rest).count()).unwrap_or(u16::MAX);
        // Parameter registers come first.
        self.regs(param_count);
        // The name lists come from (and go back to) the compiler's spare buffers.
        let mut param_names = self.spare_name_spans.pop().unwrap_or_default();
        param_names.clear();
        for p in func.params {
            p.pattern.bound_names(&mut param_names);
        }
        let mut body_vars = self.spare_names.pop().unwrap_or_default();
        stmt::var_declared_names_into(func.body, true, &mut body_vars);
        let mut body_fns = self.spare_fn_refs.pop().unwrap_or_default();
        stmt::top_function_decls_into(func.body, &mut body_fns);
        let mut body_lex = self.spare_binds.pop().unwrap_or_default();
        stmt::lexical_bindings_into(func.body, &mut body_lex);
        // A body function or lexical declaration named `arguments` replaces the object only
        // without parameter expressions (which could observe it).
        let arguments_shadowed = param_names.iter().any(|(n, _)| &**n == "arguments")
            || (simple
                && (body_fns
                    .iter()
                    .any(|f| f.name.as_deref() == Some("arguments"))
                    || body_lex.iter().any(|(n, _)| &**n == "arguments")));
        let needs_arguments = !is_arrow
            && func.kind != FunctionKind::ClassInitializer
            && !arguments_shadowed
            && (func.uses_arguments || func.has_direct_eval);
        let mut fn_names = self.spare_binds.pop().unwrap_or_default();
        fn_names.clear();
        for (n, _) in &param_names {
            fn_names.push((*n, BindKind::Var));
        }
        if needs_arguments {
            fn_names.push((Name("arguments"), BindKind::Var));
        }
        let derived = func.kind == FunctionKind::DerivedConstructor;
        if !is_arrow {
            if self.is_captured(THIS) || derived {
                fn_names.push((Name(THIS), BindKind::Hidden));
            }
            for s in [NEW_TARGET, HOME, CALLEE] {
                if self.is_captured(s) {
                    fn_names.push((Name(s), BindKind::Hidden));
                }
            }
        }
        let self_binding = self_name.filter(|n| {
            !fn_names.iter().any(|(m, _)| m == n)
                && !body_vars.contains(n)
                && !body_lex.iter().any(|(m, _)| m == n)
                && !body_fns.iter().any(|f| f.name.as_ref() == Some(n))
        });
        if let Some(n) = &self_binding {
            fn_names.push((*n, BindKind::FnName));
        }
        let separate_body_scope = !simple;
        if !separate_body_scope {
            for n in &body_vars {
                fn_names.push((*n, BindKind::Var));
            }
            for f in &body_fns {
                if let Some(n) = &f.name {
                    fn_names.push((*n, BindKind::Var));
                }
            }
        }
        // Mapped arguments need parameters in environment slots.
        let mapped = needs_arguments && !func.strict && simple;
        if mapped {
            let f = self.f();
            for (n, _) in &param_names {
                f.captures.names.insert(*n);
            }
        }
        // Simple, uncaptured parameters use their argument registers directly.
        let mut scope = self.new_scope(ScopeKind::Function);
        let mut pre_bound = self.spare_names.pop().unwrap_or_default();
        pre_bound.clear();
        if simple {
            for (i, (n, _)) in param_names.iter().enumerate() {
                if !self.is_captured(n) {
                    // Later duplicates win (sloppy duplicate parameters).
                    scope.bindings.insert(
                        *n,
                        Binding {
                            loc: Loc::Reg(u16::try_from(i).unwrap_or(0)),
                            kind: BindKind::Var,
                            initialized: true,
                        },
                    );
                    pre_bound.push(*n);
                }
            }
        }
        if pre_bound.len() <= 32 {
            fn_names.retain(|(n, _)| !pre_bound.contains(n));
        } else {
            let bound: BTreeSet<_> = pre_bound.iter().collect();
            fn_names.retain(|(n, _)| !bound.contains(n));
        }
        let remaining = fn_names;
        self.open_scope(ScopeKind::Function, &remaining, true);
        self.give_names(pre_bound);
        self.give_binds(remaining);
        {
            let top = self.f().scopes.last_mut().expect("scope");
            for (k, v) in scope.bindings.items.drain(..) {
                top.bindings.insert(k, v);
            }
            self.recycle_scope(scope);
        }
        // Hidden bindings.
        if !is_arrow {
            if derived {
                let r = self.reg();
                self.emit(Instr::LoadEmpty { dst: r });
                self.init_name(THIS, r);
                self.free_to(r);
            } else if self.is_captured(THIS) {
                let r = self.reg();
                self.emit(Instr::LoadThis { dst: r });
                self.init_name(THIS, r);
                self.free_to(r);
            }
            for (s, i) in [
                (NEW_TARGET, Instr::LoadNewTarget { dst: 0 }),
                (HOME, Instr::LoadHome { dst: 0 }),
                (CALLEE, Instr::LoadCallee { dst: 0 }),
            ] {
                if self.is_captured(s) {
                    let r = self.reg();
                    let instr = match i {
                        Instr::LoadNewTarget { .. } => Instr::LoadNewTarget { dst: r },
                        Instr::LoadHome { .. } => Instr::LoadHome { dst: r },
                        _ => Instr::LoadCallee { dst: r },
                    };
                    self.emit(instr);
                    self.init_name(s, r);
                    self.free_to(r);
                }
            }
        }
        if let Some(n) = &self_binding {
            let r = self.reg();
            self.emit(Instr::LoadCallee { dst: r });
            self.init_name(n, r);
            self.free_to(r);
        }
        // Simple parameters captured in the environment: copy from argument registers.
        if simple {
            let mut seen = BTreeSet::new();
            for (i, (n, _)) in param_names.iter().enumerate().rev() {
                if self.is_captured(n) && seen.insert(*n) {
                    self.init_name(n, u16::try_from(i).unwrap_or(0));
                }
            }
        }
        if needs_arguments {
            let r = self.reg();
            self.emit(Instr::CreateArguments { dst: r, mapped });
            self.init_name("arguments", r);
            self.free_to(r);
        }
        // Non-simple parameters: defaults, destructuring, rest.
        if !simple {
            self.f().in_params = true;
            for (n, _) in &param_names {
                if let Some(b) = self.binding_mut(n) {
                    b.kind = BindKind::Let;
                    b.initialized = false;
                }
                if let Some(Loc::Reg(r)) = self.binding_mut(n).map(|b| b.loc) {
                    self.emit(Instr::LoadEmpty { dst: r });
                }
            }
            for (i, p) in func.params.iter().enumerate() {
                let src = u16::try_from(i).unwrap_or(0);
                if p.rest {
                    let r = self.reg();
                    self.emit(Instr::CreateRest { dst: r, from: src });
                    self.bind_pattern(&p.pattern, r, pattern::BindMode::Init)?;
                    self.free_to(r);
                } else {
                    self.bind_pattern(&p.pattern, src, pattern::BindMode::Init)?;
                }
            }
            for (n, _) in &param_names {
                if let Some(b) = self.binding_mut(n) {
                    b.kind = BindKind::Var;
                    b.initialized = true;
                }
            }
            self.f().in_params = false;
        }
        if separate_body_scope {
            let mut names: Vec<(Name<'s>, BindKind)> = Vec::new();
            for n in &body_vars {
                names.push((*n, BindKind::Var));
            }
            for f in &body_fns {
                if let Some(n) = &f.name {
                    names.push((*n, BindKind::Var));
                }
            }
            self.open_scope(ScopeKind::Function, &names, true);
            // Body vars named like parameters start with the parameter's value.
            for n in &body_vars {
                if param_names.iter().any(|(p, _)| p == n) {
                    let r = self.reg();
                    // Read from the parameter scope (one level out).
                    let outer = self.f().scopes.len() - 2;
                    let b = self.f().scopes[outer].bindings.get(n).cloned();
                    if let Some(b) = b {
                        match b.loc {
                            Loc::Reg(pr) => {
                                self.emit(Instr::Mov { dst: r, src: pr });
                            }
                            Loc::Env(slot) => {
                                let depth =
                                    u16::from(self.f().scopes.last().is_some_and(|s| s.has_env));
                                self.emit(Instr::GetEnv {
                                    dst: r,
                                    depth,
                                    slot,
                                });
                            }
                        }
                    }
                    self.init_name(n, r);
                    self.free_to(r);
                }
            }
        }
        // Lexical declarations of the body.
        self.open_scope(ScopeKind::Block, &body_lex, false);
        if let Some(c) = class
            && c.is_constructor
            && !derived
        {
            self.emit(Instr::InitInstance);
        }
        // Hoisted function declarations.
        for f in &body_fns {
            let r = self.reg();
            let code = self.compile_function(f, None)?;
            let idx = self.konst(Const::Function(code));
            self.emit(Instr::NewClosure { dst: r, idx });
            let n = f.name.unwrap_or(Name(""));
            self.init_name(&n, r);
            self.free_to(r);
        }
        if func.is_generator {
            self.emit(Instr::GeneratorStart);
        }
        self.field_name = field_name;
        self.statements(func.body)?;
        self.field_name = None;
        // Implicit return.
        let r = self.reg();
        if derived {
            self.load_this_unchecked(r);
        } else {
            self.emit(Instr::LoadUndef { dst: r });
        }
        self.emit(Instr::Return { src: r });
        self.drop_scope();
        if separate_body_scope {
            self.drop_scope();
        }
        self.drop_scope();
        let length = u32::try_from(
            func.params
                .iter()
                .take_while(|p| !p.rest && !matches!(p.pattern, crate::ast::Pattern::Assign(..)))
                .count(),
        )
        .unwrap_or(0);
        let name = name
            .or_else(|| func.name.map(|n| self.cstr(n.0)))
            .unwrap_or_else(ConstStr::empty);
        let needs_args = needs_arguments || func.params.iter().any(|p| p.rest);
        let is_ctor = matches!(
            func.kind,
            FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor
        );
        let code = self.finish_fn(
            name,
            length,
            param_count,
            (func.span.start, func.span.end),
            needs_args,
            is_ctor,
        )?;
        self.completion_reg = saved_completion;
        self.class_part = class_part;
        let mut code = code;
        // Only a mapped arguments object reads the parameter names.
        if mapped && let Some(c) = Arc::get_mut(&mut code).and_then(|c| c.body.as_deref_mut()) {
            let names: Box<[crate::value::Atom]> = param_names
                .iter()
                .map(|(n, _)| self.atoms.intern_str(n))
                .collect();
            let handlers = c.extra.take().map_or_else(Box::default, |e| e.handlers);
            c.extra = crate::bytecode::Extra::new(handlers, names);
        }
        param_names.clear();
        if self.spare_name_spans.len() < 16 {
            self.spare_name_spans.push(param_names);
        }
        self.give_names(body_vars);
        body_fns.clear();
        if self.spare_fn_refs.len() < 16 {
            self.spare_fn_refs.push(body_fns);
        }
        self.give_binds(body_lex);
        Ok(code)
    }

    /// Keeps a name list for reuse.
    fn give_names(&mut self, mut v: Vec<Name<'s>>) {
        v.clear();
        if self.spare_names.len() < 16 {
            self.spare_names.push(v);
        }
    }

    /// Keeps a binding list for reuse.
    fn give_binds(&mut self, mut v: Vec<(Name<'s>, BindKind)>) {
        v.clear();
        if self.spare_binds.len() < 64 {
            self.spare_binds.push(v);
        }
    }

    /// Stores into the nearest function-level (variable scope) binding named `name`.
    fn store_var_scope(&mut self, name: &str, src: Reg) {
        let mut depth: u16 = 0;
        let mut found = None;
        for scope in self.fr().scopes.iter().rev() {
            if scope.kind == ScopeKind::Function || scope.kind == ScopeKind::Script {
                if let Some(b) = scope.bindings.get(name) {
                    found = Some(b.loc);
                }
                break;
            }
            if scope.has_env {
                depth += 1;
            }
        }
        match found {
            Some(Loc::Reg(r)) => {
                self.emit(Instr::Mov { dst: r, src });
            }
            Some(Loc::Env(slot)) => {
                self.emit(Instr::SetEnv { depth, slot, src });
            }
            None => {
                if self.fr().scopes.iter().any(|s| s.kind == ScopeKind::Script)
                    && self.fns.len() == 1
                {
                    let n = self.atom(name);
                    let ic = self.ic();
                    self.emit(Instr::SetGlobal { name: n, src, ic });
                } else if self.fr().is_eval || self.fr().sloppy_eval {
                    let n = self.atom(name);
                    self.emit(Instr::SetName { name: n, src });
                }
            }
        }
    }
}

/// The `this` operand of a call whose receiver is `undefined` (a plain call `f(...)`) until
/// the function is finished: it becomes a register past every other one, which nothing
/// writes, so it holds the `undefined` a frame's registers start with. Such calls then need
/// no `LoadUndef` (and the dispatch loop no test). Only `Call` and `CallSpread` read it.
pub(super) const UNDEFINED_REG: Reg = Reg::MAX - 1;

/// Points the calls' undefined `this` at the function's undefined register; returns the
/// register count, one more when that register is used.
fn place_undefined_register(instrs: &mut [Instr], num_regs: u16) -> u16 {
    let mut used = false;
    for i in instrs {
        if let Instr::Call { this, .. } | Instr::CallSpread { this, .. } = i
            && *this == UNDEFINED_REG
        {
            *this = num_regs;
            used = true;
        }
    }
    num_regs + u16::from(used)
}
