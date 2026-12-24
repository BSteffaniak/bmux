//! Capture analysis: which names a function's nested closures may reference.
//!
//! A binding captured by a nested function lives in a heap environment; every other binding
//! lives in a register. The analysis is a conservative over-approximation by name: if any
//! nested function references `x` (and does not declare it as its own parameter-free special),
//! every binding named `x` in the enclosing function is captured.

use std::collections::BTreeSet;
use std::rc::Rc;

use crate::ast::{
    Class, ClassMember, Expr, ExprOrSpread, ForHead, ForInit, Function, FunctionKind, MemberProp,
    Name, Pattern, Prop, PropKey, Stmt,
};

/// Results for one function.
#[derive(Debug, Default, Clone)]
pub struct Captures<'s> {
    /// Names referenced by nested functions.
    pub names: BTreeSet<Name<'s>>,
    /// A nested function (transitively) contains a direct `eval`, or the function has `with`.
    pub dynamic: bool,
}

/// Memoized analysis keyed by function identity, for one parse of `src`.
pub struct Analysis<'s> {
    /// The source the syntax tree was parsed from (names in [`Refs`] point into it).
    src: &'s str,
    /// The parse's arena, for names that are not in the source (`#private`).
    arena: &'s crate::arena::Arena,
    all_refs: std::collections::HashMap<usize, Refs, crate::atoms::UnitsHashBuilder>,
    /// Scratch for building [`Refs`].
    ref_buf: Vec<SourceName>,
    /// Where the [`Refs`] it builds are kept.
    chunk: Option<Rc<RefsChunk>>,
    /// Name sets kept for reuse (they keep their capacity).
    spare_sets: Vec<NameSet<'s>>,
}

use crate::bytecode::{STATIC_NAMES, SourceName};

/// Names referenced in a function and its nested functions, as seen from outside. It outlives
/// the parse, so names are kept as [`SourceName`]s instead of copies.
#[derive(Debug, Default, Clone)]
pub struct Refs {
    /// A range of a shared [`RefsChunk`] (none when empty), so cloning is cheap.
    names: Option<(Rc<RefsChunk>, u32, u32)>,
    extra: Option<Rc<[crate::ast::OwnedName]>>,
    eval: bool,
}

/// Storage many [`Refs`] share: names are appended to it and never changed, so the lazy
/// functions of a parse keep their references in a few allocations instead of one each.
#[derive(Debug)]
pub struct RefsChunk {
    names: Box<[std::cell::Cell<SourceName>]>,
    used: std::cell::Cell<usize>,
}

/// Names a new chunk holds at least.
const CHUNK_NAMES: usize = 2048;

impl RefsChunk {
    /// Appends `names` to `chunk` (a new chunk when it lacks room): their range.
    fn append(chunk: &mut Option<Rc<Self>>, names: &[SourceName]) -> (Rc<Self>, u32, u32) {
        let fits = chunk
            .as_ref()
            .is_some_and(|c| c.names.len() - c.used.get() >= names.len());
        if !fits {
            let cap = names.len().max(CHUNK_NAMES);
            *chunk = Some(Rc::new(Self {
                names: (0..cap)
                    .map(|_| std::cell::Cell::new(SourceName { start: 0, len: 0 }))
                    .collect(),
                used: std::cell::Cell::new(0),
            }));
        }
        let c = chunk.as_ref().map_or_else(|| unreachable!(), Rc::clone);
        let start = c.used.get();
        for (slot, n) in c.names[start..start + names.len()].iter().zip(names) {
            slot.set(*n);
        }
        c.used.set(start + names.len());
        (
            Rc::clone(&c),
            u32::try_from(start).unwrap_or(u32::MAX),
            u32::try_from(names.len()).unwrap_or(0),
        )
    }
}

impl Refs {
    /// The references `names` (distinct), read from `src`, built in `scratch` and kept in
    /// `chunk` (or in an exact chunk of their own when there is none).
    pub(crate) fn from_names<'n>(
        src: &str,
        names: impl Iterator<Item = &'n str>,
        scratch: &mut Vec<SourceName>,
        chunk: Option<&mut Option<Rc<RefsChunk>>>,
    ) -> Self {
        let base = src.as_ptr() as usize;
        let end = base + src.len();
        let mut extra = Vec::new();
        scratch.clear();
        scratch.extend(names.map(|n| {
            let p = n.as_ptr() as usize;
            if p >= base && p + n.len() <= end {
                SourceName {
                    start: u32::try_from(p - base).unwrap_or(u32::MAX - 2),
                    len: u32::try_from(n.len()).unwrap_or(0),
                }
            } else if let Some(i) = STATIC_NAMES.iter().position(|s| *s == n) {
                SourceName {
                    start: u32::MAX,
                    len: u32::try_from(i).unwrap_or(0),
                }
            } else {
                extra.push(crate::ast::OwnedName::from(n));
                SourceName {
                    start: u32::MAX - 1,
                    len: u32::try_from(extra.len() - 1).unwrap_or(0),
                }
            }
        }));
        scratch.sort_unstable_by_key(|n| (n.start, n.len));
        let names = (!scratch.is_empty()).then(|| {
            chunk.map_or_else(
                || RefsChunk::append(&mut None, scratch),
                |chunk| RefsChunk::append(chunk, scratch),
            )
        });
        Self {
            names,
            extra: (!extra.is_empty()).then(|| Rc::from(extra)),
            eval: false,
        }
    }

    /// The names (in source order of their ranges, so not sorted), read from `src`, the text
    /// the function was parsed from.
    pub fn names<'r>(&'r self, src: &'r str) -> impl Iterator<Item = &'r str> + 'r {
        self.entries(src).map(|(_, n)| n)
    }

    /// The names with their stored form.
    pub fn entries<'r>(&'r self, src: &'r str) -> impl Iterator<Item = (SourceName, &'r str)> + 'r {
        let extra = self.extra();
        let names: &[std::cell::Cell<SourceName>] = match &self.names {
            Some((chunk, start, len)) => &chunk.names[*start as usize..(*start + *len) as usize],
            None => &[],
        };
        names.iter().map(move |n| {
            let n = n.get();
            (n, n.text(src, extra))
        })
    }

    /// The owned names the entries' extras index.
    #[must_use]
    pub fn extra(&self) -> &[crate::ast::OwnedName] {
        self.extra.as_deref().unwrap_or_default()
    }

    /// Whether the function (or a nested one) has a direct `eval` or a `with` statement.
    #[must_use]
    pub const fn has_eval(&self) -> bool {
        self.eval
    }
}

/// Hidden binding names.
pub const THIS: &str = "%this";
/// Hidden `new.target` binding.
pub const NEW_TARGET: &str = "%newtarget";
/// Hidden home object binding.
pub const HOME: &str = "%home";
/// Hidden active function binding (for `super()` in arrows).
pub const CALLEE: &str = "%callee";

/// Names collected while walking a body: every identifier reference is offered, and most are
/// already in, so a hash set (in-crate FNV hasher, as for atoms) answers with one hash instead of
/// a string comparison per tree level.
type NameSet<'s> = std::collections::HashSet<&'s str, crate::atoms::UnitsHashBuilder>;

struct Collector<'a, 's> {
    analysis: &'a mut Analysis<'s>,
    names: NameSet<'s>,
    eval: bool,
    has_with: bool,
}

/// An analysis's buffers, kept for another parse (see [`crate::arena::Spare`]).
pub struct Parts {
    all_refs: std::collections::HashMap<usize, Refs, crate::atoms::UnitsHashBuilder>,
    ref_buf: Vec<SourceName>,
    chunk: Option<Rc<RefsChunk>>,
}

impl<'s> Analysis<'s> {
    /// An analysis of a tree parsed from `src` into `arena`.
    #[must_use]
    pub fn new(src: &'s str, arena: &'s crate::arena::Arena) -> Self {
        Self::with_parts(src, arena, None)
    }

    /// An analysis reusing the buffers of an earlier one.
    #[must_use]
    pub fn with_parts(src: &'s str, arena: &'s crate::arena::Arena, parts: Option<Parts>) -> Self {
        let (all_refs, ref_buf, chunk) = parts.map_or_else(Default::default, |mut p| {
            p.all_refs.clear();
            (p.all_refs, p.ref_buf, p.chunk)
        });
        Self {
            src,
            arena,
            all_refs,
            ref_buf,
            chunk,
            spare_sets: Vec::new(),
        }
    }

    /// The buffers, for another analysis.
    #[must_use]
    pub fn into_parts(self) -> Parts {
        Parts {
            all_refs: self.all_refs,
            ref_buf: self.ref_buf,
            chunk: self.chunk,
        }
    }

    /// Forgets the memoized results (kept buffers stay): for an analysis reused across a
    /// parse, where released tree memory may hold new functions at old addresses.
    pub fn forget(&mut self) {
        self.all_refs.clear();
    }

    fn key(f: &'s Function<'s>) -> usize {
        std::ptr::from_ref(f) as usize
    }

    /// `n` (a name read from some [`Refs`]) as text living as long as the tree: the same slice
    /// of the source, a static name, or a copy in the arena.
    fn intern(&self, n: &str) -> &'s str {
        let base = self.src.as_ptr() as usize;
        let p = n.as_ptr() as usize;
        if p >= base && p + n.len() <= base + self.src.len() {
            return &self.src[p - base..p - base + n.len()];
        }
        if let Some(s) = STATIC_NAMES.iter().find(|s| **s == n) {
            return s;
        }
        self.arena.alloc_str(n)
    }

    /// Everything `f` and its nested functions reference, as visible to an enclosing function.
    pub fn refs(&mut self, f: &'s Function<'s>) -> Refs {
        if let Some(r) = self.all_refs.get(&Self::key(f)) {
            return r.clone();
        }
        let r = match (f.lazy, f.parsed) {
            (Some(lazy), _) => {
                let mut out = std::mem::take(&mut self.ref_buf);
                let r = Refs::from_names(
                    self.src,
                    lazy.ref_entries(self.src).map(|e| e.1),
                    &mut out,
                    Some(&mut self.chunk),
                );
                self.ref_buf = out;
                r
            }
            (None, Some(p)) => {
                let mut out = std::mem::take(&mut self.ref_buf);
                let r = Refs::from_names(
                    self.src,
                    p.outward.iter().copied(),
                    &mut out,
                    Some(&mut self.chunk),
                );
                self.ref_buf = out;
                #[cfg(debug_assertions)]
                self.check_parsed_refs(f, &r);
                r
            }
            (None, None) => self.compute_refs(f),
        };
        self.all_refs.insert(Self::key(f), r.clone());
        r
    }

    fn compute_refs(&mut self, f: &'s Function<'s>) -> Refs {
        let names = self.spare_sets.pop().unwrap_or_default();
        let fresh = self.spare_sets.pop().unwrap_or_default();
        let mut c = Collector {
            analysis: self,
            names,
            eval: f.has_direct_eval,
            has_with: false,
        };
        for p in f.params {
            c.pattern(&p.pattern);
        }
        let mut param_refs = std::mem::replace(&mut c.names, fresh);
        c.stmts(f.body);
        let mut names = c.names;
        let eval = c.eval;
        if !eval {
            // Names the function declares itself never refer outward. Parameter expressions see
            // the parameters but not the body's declarations.
            for p in f.params {
                p.pattern.each_bound_name(&mut |n, _| {
                    names.remove(n.0);
                    param_refs.remove(n.0);
                });
            }
            super::stmt::each_var_declared(f.body, true, &mut |n| {
                names.remove(n.0);
            });
            super::stmt::each_top_function(f.body, &mut |d| {
                if let Some(n) = d.name {
                    names.remove(n.0);
                }
            });
            super::stmt::each_lexical(f.body, &mut |n, _| {
                names.remove(n.0);
            });
        }
        names.extend(param_refs.drain());
        if f.kind != FunctionKind::Arrow {
            // A non-arrow function's own specials do not refer outward.
            for s in STATIC_NAMES {
                names.remove(s);
            }
        }
        let r = self.persist(&names, eval);
        for mut set in [names, param_refs] {
            set.clear();
            if self.spare_sets.len() < 32 {
                self.spare_sets.push(set);
            }
        }
        r
    }

    /// The names as [`Refs`]: ranges of the source where they are slices of it.
    fn persist(&mut self, names: &NameSet<'s>, eval: bool) -> Refs {
        let mut out = std::mem::take(&mut self.ref_buf);
        let mut refs = Refs::from_names(self.src, names.iter().copied(), &mut out, None);
        refs.eval = eval;
        self.ref_buf = out;
        refs
    }

    /// The captures for compiling a function or script: those collected while parsing it
    /// when there are some, else found by walking `params` and `body`.
    pub fn captures(
        &mut self,
        parsed: Option<&'s crate::ast::ParsedRefs<'s>>,
        params: &'s [crate::ast::Param<'s>],
        body: &'s [Stmt<'s>],
    ) -> Captures<'s> {
        let Some(p) = parsed else {
            return self.captures_of_body(params, body);
        };
        let out = Captures {
            names: p.inner.iter().map(|&n| Name(n)).collect(),
            dynamic: false,
        };
        #[cfg(debug_assertions)]
        self.check_parsed_captures(&out, params, body);
        out
    }

    /// Debug builds: references collected while parsing include all the walk finds.
    #[cfg(debug_assertions)]
    fn check_parsed_refs(&mut self, f: &'s Function<'s>, r: &Refs) {
        let walked = self.compute_refs(f);
        let mine: BTreeSet<&str> = r.names(self.src).collect();
        assert!(!walked.eval, "a parsed function without eval or with");
        for n in walked.names(self.src) {
            assert!(
                mine.contains(n),
                "reference `{n}` not collected while parsing"
            );
        }
    }

    /// Debug builds: captures collected while parsing include all the walk finds.
    #[cfg(debug_assertions)]
    fn check_parsed_captures(
        &mut self,
        out: &Captures<'s>,
        params: &'s [crate::ast::Param<'s>],
        body: &'s [Stmt<'s>],
    ) {
        // (The walk also counts `eval?.()`, an indirect eval, as dynamic.)
        let walked = self.captures_of_body(params, body);
        for n in walked.names.iter().filter(|_| !walked.dynamic) {
            assert!(
                out.names.contains(n),
                "capture `{}` not collected while parsing",
                n.0
            );
        }
    }

    /// The captures for compiling `f`'s body: names referenced by its nested functions.
    pub fn captures_of_body(
        &mut self,
        params: &'s [crate::ast::Param<'s>],
        body: &'s [Stmt<'s>],
    ) -> Captures<'s> {
        let mut c = InnerCollector {
            analysis: self,
            out: Captures::default(),
        };
        for p in params {
            c.pattern(&p.pattern);
        }
        c.stmts(body);
        c.out
    }

    /// Captures for class element functions compiled inside a class scope.
    pub fn captures_of_class(&mut self, class: &'s Class<'s>) -> Captures<'s> {
        let mut c = InnerCollector {
            analysis: self,
            out: Captures::default(),
        };
        c.class(class);
        c.out
    }
}

// The collector for a function's own body: identifier references count as names; nested
// functions contribute their outward references.
impl<'s> Collector<'_, 's> {
    fn add(&mut self, n: &'s str) {
        self.names.insert(n);
    }

    fn add_name(&mut self, n: &Name<'s>) {
        self.names.insert(n.0);
    }

    /// `#name` as text living as long as the tree.
    fn private(&self, n: &str) -> &'s str {
        self.analysis.arena.alloc_str(&format!("#{n}"))
    }

    fn func(&mut self, f: &'s Function<'s>) {
        let r = self.analysis.refs(f);
        for n in r.names(self.analysis.src) {
            let n = self.analysis.intern(n);
            self.names.insert(n);
        }
        self.eval |= r.eval;
    }

    fn class(&mut self, c: &'s Class<'s>) {
        if crate::stack::low() {
            return;
        }
        if let Some(h) = &c.super_class {
            self.expr(h);
        }
        if let Some(ctor) = &c.constructor {
            self.func(ctor);
        }
        for m in c.members {
            self.member(m);
        }
    }

    fn member(&mut self, m: &'s ClassMember<'s>) {
        if let PropKey::Computed(e) = &m.key {
            self.expr(e);
        }
        if let PropKey::Private(n) = &m.key {
            {
                let p = self.private(n);
                self.add(p);
            }
        }
        if let Some(f) = &m.value {
            self.func(f);
        }
    }

    fn stmts(&mut self, s: &'s [Stmt<'s>]) {
        for st in s {
            self.stmt(st);
        }
    }

    fn stmt(&mut self, s: &'s Stmt<'s>) {
        walk_stmt(s, &mut |node| match node {
            Node::Expr(e) => self.expr(e),
            Node::Pattern(p) => self.pattern(p),
            Node::Function(f) => self.func(f),
            Node::Class(c) => self.class(c),
            Node::With => self.has_with = true,
        });
        if self.has_with {
            self.eval = true;
        }
    }

    fn pattern(&mut self, p: &'s Pattern<'s>) {
        if crate::stack::low() {
            return;
        }
        walk_pattern(p, &mut |node| match node {
            Node::Expr(e) => self.expr(e),
            Node::Pattern(Pattern::Ident(n, _)) => self.add_name(n),
            Node::Pattern(_) | Node::With => {}
            Node::Function(f) => self.func(f),
            Node::Class(c) => self.class(c),
        });
    }

    fn expr(&mut self, e: &'s Expr<'s>) {
        if crate::stack::low() {
            return;
        }
        match e {
            Expr::Ident(n, _) => self.add_name(n),
            Expr::This(_) => self.add(THIS),
            Expr::NewTarget(_) => self.add(NEW_TARGET),
            Expr::SuperMember(p, _) => {
                self.add(HOME);
                self.add(THIS);
                if let MemberProp::Computed(k) = p {
                    self.expr(k);
                }
            }
            Expr::SuperCall(args, _) => {
                self.add(THIS);
                self.add(NEW_TARGET);
                self.add(CALLEE);
                for a in *args {
                    self.expr(&a.expr);
                }
            }
            Expr::Member {
                prop: MemberProp::Private(n),
                object,
                ..
            } => {
                {
                    let p = self.private(n);
                    self.add(p);
                }
                self.expr(object);
            }
            Expr::PrivateIn(n, r, _) => {
                {
                    let p = self.private(n);
                    self.add(p);
                }
                self.expr(r);
            }
            Expr::Function(f) | Expr::Arrow(f) => self.func(f),
            Expr::Class(c) => self.class(c),
            _ => walk_expr_children(e, &mut |node| match node {
                Node::Expr(e) => self.expr(e),
                Node::Pattern(p) => self.pattern(p),
                Node::Function(f) => self.func(f),
                Node::Class(c) => self.class(c),
                Node::With => {}
            }),
        }
    }
}

/// Collects what nested functions reference, without counting the body's own references.
struct InnerCollector<'a, 's> {
    analysis: &'a mut Analysis<'s>,
    out: Captures<'s>,
}

impl<'s> InnerCollector<'_, 's> {
    fn func(&mut self, f: &'s Function<'s>) {
        let r = self.analysis.refs(f);
        for n in r.names(self.analysis.src) {
            let n = self.analysis.intern(n);
            self.out.names.insert(Name(n));
        }
        self.out.dynamic |= r.eval;
    }

    fn class(&mut self, c: &'s Class<'s>) {
        if crate::stack::low() {
            return;
        }
        // Class elements are functions; computed keys and heritage run in the enclosing scope.
        if let Some(h) = &c.super_class {
            self.expr(h);
        }
        if let Some(ctor) = &c.constructor {
            self.func(ctor);
        }
        for m in c.members {
            if let PropKey::Computed(e) = &m.key {
                self.expr(e);
            }
            if let Some(f) = &m.value {
                self.func(f);
            }
        }
        // A class binding and private names are referenced by the class's own functions.
    }

    fn stmts(&mut self, s: &'s [Stmt<'s>]) {
        for st in s {
            walk_stmt(st, &mut |node| match node {
                Node::Expr(e) => self.expr(e),
                Node::Pattern(p) => self.pattern(p),
                Node::Function(f) => self.func(f),
                Node::Class(c) => self.class(c),
                Node::With => self.out.dynamic = true,
            });
        }
    }

    fn pattern(&mut self, p: &'s Pattern<'s>) {
        if crate::stack::low() {
            return;
        }
        walk_pattern(p, &mut |node| match node {
            Node::Expr(e) => self.expr(e),
            Node::Function(f) => self.func(f),
            Node::Class(c) => self.class(c),
            Node::Pattern(_) | Node::With => {}
        });
    }

    fn expr(&mut self, e: &'s Expr<'s>) {
        if crate::stack::low() {
            return;
        }
        match e {
            Expr::Function(f) | Expr::Arrow(f) => self.func(f),
            Expr::Class(c) => self.class(c),
            Expr::Call { callee, .. } if matches!(&**callee, Expr::Ident(n, _) if &**n == "eval") =>
            {
                self.out.dynamic = true;
                walk_expr_children(e, &mut |node| self.node(node));
            }
            _ => walk_expr_children(e, &mut |node| self.node(node)),
        }
    }

    fn node(&mut self, node: Node<'s>) {
        match node {
            Node::Expr(e) => self.expr(e),
            Node::Pattern(p) => self.pattern(p),
            Node::Function(f) => self.func(f),
            Node::Class(c) => self.class(c),
            Node::With => self.out.dynamic = true,
        }
    }
}

/// AST nodes visited by the walkers.
#[derive(Clone, Copy)]
pub enum Node<'a> {
    /// An expression.
    Expr(&'a Expr<'a>),
    /// A pattern.
    Pattern(&'a Pattern<'a>),
    /// A nested function.
    Function(&'a Function<'a>),
    /// A class.
    Class(&'a Class<'a>),
    /// A `with` statement was seen.
    With,
}

/// Visits the direct children of a statement (recursing through nested statements).
#[allow(clippy::too_many_lines)] // One arm per statement form.
pub fn walk_stmt<'a>(s: &'a Stmt<'a>, f: &mut dyn FnMut(Node<'a>)) {
    if crate::stack::low() {
        return;
    }
    match s {
        Stmt::Expr(e, _) | Stmt::Throw(e, _) => f(Node::Expr(e)),
        Stmt::Var { decls, .. } => {
            for d in *decls {
                f(Node::Pattern(&d.target));
                if let Some(i) = &d.init {
                    f(Node::Expr(i));
                }
            }
        }
        Stmt::Function(func) => f(Node::Function(func)),
        Stmt::Class(c) => f(Node::Class(c)),
        Stmt::Return(e, _) => {
            if let Some(e) = e {
                f(Node::Expr(e));
            }
        }
        Stmt::If {
            test, cons, alt, ..
        } => {
            f(Node::Expr(test));
            walk_stmt(cons, f);
            if let Some(a) = alt {
                walk_stmt(a, f);
            }
        }
        Stmt::Block(b) => {
            for s in b.body {
                walk_stmt(s, f);
            }
        }
        Stmt::For {
            init,
            test,
            update,
            body,
            ..
        } => {
            match init {
                Some(ForInit::Var(_, decls)) => {
                    for d in *decls {
                        f(Node::Pattern(&d.target));
                        if let Some(i) = &d.init {
                            f(Node::Expr(i));
                        }
                    }
                }
                Some(ForInit::Expr(e)) => f(Node::Expr(e)),
                None => {}
            }
            if let Some(t) = test {
                f(Node::Expr(t));
            }
            if let Some(u) = update {
                f(Node::Expr(u));
            }
            walk_stmt(body, f);
        }
        Stmt::ForIn {
            left, right, body, ..
        }
        | Stmt::ForOf {
            left, right, body, ..
        } => {
            match left {
                ForHead::Var(_, p, init) => {
                    f(Node::Pattern(p));
                    if let Some(i) = init {
                        f(Node::Expr(i));
                    }
                }
                ForHead::Target(p) => f(Node::Pattern(p)),
            }
            f(Node::Expr(right));
            walk_stmt(body, f);
        }
        Stmt::While { test, body, .. } | Stmt::DoWhile { body, test, .. } => {
            f(Node::Expr(test));
            walk_stmt(body, f);
        }
        Stmt::Try {
            block,
            param,
            handler,
            finalizer,
            ..
        } => {
            for s in block.body {
                walk_stmt(s, f);
            }
            if let Some(p) = param {
                f(Node::Pattern(p));
            }
            if let Some(h) = handler {
                for s in h.body {
                    walk_stmt(s, f);
                }
            }
            if let Some(fin) = finalizer {
                for s in fin.body {
                    walk_stmt(s, f);
                }
            }
        }
        Stmt::Switch { disc, cases, .. } => {
            f(Node::Expr(disc));
            for c in *cases {
                if let Some(t) = &c.test {
                    f(Node::Expr(t));
                }
                for s in c.body {
                    walk_stmt(s, f);
                }
            }
        }
        Stmt::Labeled { body, .. } => walk_stmt(body, f),
        Stmt::With { object, body, .. } => {
            f(Node::With);
            f(Node::Expr(object));
            walk_stmt(body, f);
        }
        Stmt::Export(e) => match &**e {
            crate::ast::ExportDecl::Decl(s) | crate::ast::ExportDecl::DefaultDecl(s) => {
                walk_stmt(s, f);
            }
            crate::ast::ExportDecl::DefaultExpr(e) => f(Node::Expr(e)),
            _ => {}
        },
        Stmt::Break(..)
        | Stmt::Continue(..)
        | Stmt::Empty(_)
        | Stmt::Debugger(_)
        | Stmt::Import(_) => {}
    }
}

/// Visits the children of a pattern.
pub fn walk_pattern<'a>(p: &'a Pattern<'a>, f: &mut dyn FnMut(Node<'a>)) {
    if crate::stack::low() {
        return;
    }
    match p {
        Pattern::Ident(..) => f(Node::Pattern(p)),
        Pattern::Object { props, rest, .. } => {
            for pp in *props {
                if let PropKey::Computed(e) = &pp.key {
                    f(Node::Expr(e));
                }
                walk_pattern(&pp.value, f);
            }
            if let Some(r) = rest {
                walk_pattern(r, f);
            }
        }
        Pattern::Array { elems, rest, .. } => {
            for e in elems.iter().flatten() {
                walk_pattern(e, f);
            }
            if let Some(r) = rest {
                walk_pattern(r, f);
            }
        }
        Pattern::Assign(t, v) => {
            walk_pattern(t, f);
            f(Node::Expr(v));
        }
        Pattern::Expr(e) => f(Node::Expr(e)),
    }
}

fn args<'a>(a: &'a [ExprOrSpread<'a>], f: &mut dyn FnMut(Node<'a>)) {
    for x in a {
        f(Node::Expr(&x.expr));
    }
}

/// Visits the direct children of an expression.
#[allow(clippy::too_many_lines)] // A flat list of definitions / one arm per case.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
pub fn walk_expr_children<'a>(e: &'a Expr<'a>, f: &mut dyn FnMut(Node<'a>)) {
    match e {
        Expr::Ident(..)
        | Expr::This(_)
        | Expr::Null(_)
        | Expr::Bool(..)
        | Expr::Number(..)
        | Expr::BigInt(..)
        | Expr::String(..)
        | Expr::RegExp { .. }
        | Expr::NewTarget(_)
        | Expr::ImportMeta(_) => {}
        Expr::Template { exprs, .. } => {
            for x in *exprs {
                f(Node::Expr(x));
            }
        }
        Expr::TaggedTemplate { tag, exprs, .. } => {
            f(Node::Expr(tag));
            for x in *exprs {
                f(Node::Expr(x));
            }
        }
        Expr::Array(items, _) => {
            for x in items.iter().flatten() {
                f(Node::Expr(&x.expr));
            }
        }
        Expr::Object(props, _) => {
            for p in *props {
                match p {
                    Prop::KeyValue(k, v) => {
                        if let PropKey::Computed(e) = k {
                            f(Node::Expr(e));
                        }
                        f(Node::Expr(v));
                    }
                    Prop::Method(k, func) => {
                        if let PropKey::Computed(e) = k {
                            f(Node::Expr(e));
                        }
                        f(Node::Function(func));
                    }
                    Prop::Spread(e) | Prop::Proto(e) => f(Node::Expr(e)),
                }
            }
        }
        Expr::Function(func) | Expr::Arrow(func) => f(Node::Function(func)),
        Expr::Class(c) => f(Node::Class(c)),
        Expr::Unary(_, a, _)
        | Expr::Await(a, _)
        | Expr::Paren(a, _)
        | Expr::OptionalChain(a, _) => f(Node::Expr(a)),
        Expr::Update { target, .. } => f(Node::Expr(target)),
        Expr::Binary(_, a, b, _) | Expr::Logical(_, a, b, _) => {
            f(Node::Expr(a));
            f(Node::Expr(b));
        }
        Expr::Assign { target, value, .. } => {
            walk_pattern(target, f);
            f(Node::Expr(value));
        }
        Expr::Cond(a, b, c, _) => {
            f(Node::Expr(a));
            f(Node::Expr(b));
            f(Node::Expr(c));
        }
        Expr::Call {
            callee, args: a, ..
        }
        | Expr::New {
            callee, args: a, ..
        } => {
            f(Node::Expr(callee));
            args(a, f);
        }
        Expr::Member { object, prop, .. } => {
            f(Node::Expr(object));
            if let MemberProp::Computed(k) = prop {
                f(Node::Expr(k));
            }
        }
        Expr::SuperMember(prop, _) => {
            if let MemberProp::Computed(k) = prop {
                f(Node::Expr(k));
            }
        }
        Expr::SuperCall(a, _) => args(a, f),
        Expr::Seq(items, _) => {
            for x in *items {
                f(Node::Expr(x));
            }
        }
        Expr::Yield { arg, .. } => {
            if let Some(a) = arg {
                f(Node::Expr(a));
            }
        }
        Expr::ImportCall(a, b, _) => {
            f(Node::Expr(a));
            if let Some(b) = b {
                f(Node::Expr(b));
            }
        }
        Expr::PrivateIn(_, r, _) => f(Node::Expr(r)),
    }
}
