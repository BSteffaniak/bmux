//! Capture analysis: which names a function's nested closures may reference.
//!
//! A binding captured by a nested function lives in a heap environment; every other binding
//! lives in a register. The analysis is a conservative over-approximation by name: if any
//! nested function references `x` (and does not declare it as its own parameter-free special),
//! every binding named `x` in the enclosing function is captured.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::ast::{
    Class, ClassMember, Expr, ExprOrSpread, ForHead, ForInit, Function, FunctionKind, MemberProp,
    Name, Pattern, Prop, PropKey, Stmt,
};

/// Results for one function.
#[derive(Debug, Default, Clone)]
pub struct Captures {
    /// Names referenced by nested functions.
    pub names: BTreeSet<Name>,
    /// A nested function (transitively) contains a direct `eval`, or the function has `with`.
    pub dynamic: bool,
}

/// Memoized analysis keyed by function identity.
#[derive(Default)]
pub struct Analysis {
    all_refs: BTreeMap<usize, Rc<Refs>>,
}

/// Names referenced in a function and its nested functions, as seen from outside.
#[derive(Debug, Default)]
pub struct Refs {
    names: BTreeSet<Name>,
    eval: bool,
}

impl Refs {
    /// The names, in order.
    pub fn names(&self) -> impl Iterator<Item = &Name> {
        self.names.iter()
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
/// a string comparison per tree level. The result is ordered once, in [`Refs`].
type NameSet = std::collections::HashSet<Name, crate::atoms::UnitsHashBuilder>;

struct Collector<'a> {
    analysis: &'a mut Analysis,
    names: NameSet,
    eval: bool,
    has_with: bool,
}

impl Analysis {
    fn key(f: &Function) -> usize {
        std::ptr::from_ref(f) as usize
    }

    /// Everything `f` and its nested functions reference, as visible to an enclosing function.
    pub fn refs(&mut self, f: &Function) -> Rc<Refs> {
        if let Some(lazy) = &f.lazy {
            return lazy.refs.clone();
        }
        if let Some(r) = self.all_refs.get(&Self::key(f)) {
            return r.clone();
        }
        let mut c = Collector {
            analysis: self,
            names: NameSet::default(),
            eval: f.has_direct_eval,
            has_with: false,
        };
        for p in &f.params {
            c.pattern(&p.pattern);
        }
        let param_refs = std::mem::take(&mut c.names);
        c.stmts(&f.body);
        let mut names = c.names;
        let eval = c.eval;
        if eval {
            names.extend(param_refs);
        } else {
            // Names the function declares itself never refer outward. Parameter expressions see
            // the parameters but not the body's declarations.
            let mut params = Vec::new();
            for p in &f.params {
                p.pattern.bound_names(&mut params);
            }
            for (n, _) in &params {
                names.remove(n);
            }
            for n in super::stmt::var_declared_names(&f.body, true) {
                names.remove(&n);
            }
            for d in super::stmt::top_function_decls(&f.body) {
                if let Some(n) = &d.name {
                    names.remove(n);
                }
            }
            for (n, _) in super::stmt::lexical_bindings(&f.body) {
                names.remove(&n);
            }
            for n in param_refs {
                if !params.iter().any(|(p, _)| *p == n) {
                    names.insert(n);
                }
            }
        }
        if f.kind != FunctionKind::Arrow {
            // A non-arrow function's own specials do not refer outward.
            for s in [THIS, NEW_TARGET, HOME, CALLEE, "arguments"] {
                names.remove(s);
            }
        }
        // Ordered once, after the function's own names are gone.
        let names: BTreeSet<Name> = names.into_iter().collect();
        let r = Rc::new(Refs { names, eval });
        self.all_refs.insert(Self::key(f), r.clone());
        r
    }

    /// The captures for compiling `f`'s body: names referenced by its nested functions.
    pub fn captures_of_body(&mut self, params: &[crate::ast::Param], body: &[Stmt]) -> Captures {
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
    pub fn captures_of_class(&mut self, class: &Class) -> Captures {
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
impl Collector<'_> {
    fn add(&mut self, n: &str) {
        if !self.names.contains(n) {
            self.names.insert(Rc::from(n));
        }
    }

    fn add_name(&mut self, n: &Name) {
        if !self.names.contains(n) {
            self.names.insert(n.clone());
        }
    }

    fn func(&mut self, f: &Function) {
        let r = self.analysis.refs(f);
        for n in &r.names {
            self.add_name(n);
        }
        self.eval |= r.eval;
    }

    fn class(&mut self, c: &Class) {
        if let Some(h) = &c.super_class {
            self.expr(h);
        }
        if let Some(ctor) = &c.constructor {
            self.func(ctor);
        }
        for m in &c.members {
            self.member(m);
        }
    }

    fn member(&mut self, m: &ClassMember) {
        if let PropKey::Computed(e) = &m.key {
            self.expr(e);
        }
        if let PropKey::Private(n) = &m.key {
            self.add(&format!("#{n}"));
        }
        if let Some(f) = &m.value {
            self.func(f);
        }
    }

    fn stmts(&mut self, s: &[Stmt]) {
        for st in s {
            self.stmt(st);
        }
    }

    fn stmt(&mut self, s: &Stmt) {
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

    fn pattern(&mut self, p: &Pattern) {
        walk_pattern(p, &mut |node| match node {
            Node::Expr(e) => self.expr(e),
            Node::Pattern(Pattern::Ident(n, _)) => self.add_name(n),
            Node::Pattern(_) | Node::With => {}
            Node::Function(f) => self.func(f),
            Node::Class(c) => self.class(c),
        });
    }

    fn expr(&mut self, e: &Expr) {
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
                for a in args {
                    self.expr(&a.expr);
                }
            }
            Expr::Member {
                prop: MemberProp::Private(n),
                object,
                ..
            } => {
                self.add(&format!("#{n}"));
                self.expr(object);
            }
            Expr::PrivateIn(n, r, _) => {
                self.add(&format!("#{n}"));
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
struct InnerCollector<'a> {
    analysis: &'a mut Analysis,
    out: Captures,
}

impl InnerCollector<'_> {
    fn func(&mut self, f: &Function) {
        let r = self.analysis.refs(f);
        self.out.names.extend(r.names.iter().cloned());
        self.out.dynamic |= r.eval;
    }

    fn class(&mut self, c: &Class) {
        // Class elements are functions; computed keys and heritage run in the enclosing scope.
        if let Some(h) = &c.super_class {
            self.expr(h);
        }
        if let Some(ctor) = &c.constructor {
            self.func(ctor);
        }
        for m in &c.members {
            if let PropKey::Computed(e) = &m.key {
                self.expr(e);
            }
            if let Some(f) = &m.value {
                self.func(f);
            }
        }
        // A class binding and private names are referenced by the class's own functions.
    }

    fn stmts(&mut self, s: &[Stmt]) {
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

    fn pattern(&mut self, p: &Pattern) {
        walk_pattern(p, &mut |node| match node {
            Node::Expr(e) => self.expr(e),
            Node::Function(f) => self.func(f),
            Node::Class(c) => self.class(c),
            Node::Pattern(_) | Node::With => {}
        });
    }

    fn expr(&mut self, e: &Expr) {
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

    fn node(&mut self, node: Node<'_>) {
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
    Expr(&'a Expr),
    /// A pattern.
    Pattern(&'a Pattern),
    /// A nested function.
    Function(&'a Function),
    /// A class.
    Class(&'a Class),
    /// A `with` statement was seen.
    With,
}

/// Visits the direct children of a statement (recursing through nested statements).
#[allow(clippy::too_many_lines)] // One arm per statement form.
pub fn walk_stmt<'a>(s: &'a Stmt, f: &mut dyn FnMut(Node<'a>)) {
    match s {
        Stmt::Expr(e, _) | Stmt::Throw(e, _) => f(Node::Expr(e)),
        Stmt::Var { decls, .. } => {
            for d in decls {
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
            for s in &b.body {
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
                    for d in decls {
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
            for s in &block.body {
                walk_stmt(s, f);
            }
            if let Some(p) = param {
                f(Node::Pattern(p));
            }
            if let Some(h) = handler {
                for s in &h.body {
                    walk_stmt(s, f);
                }
            }
            if let Some(fin) = finalizer {
                for s in &fin.body {
                    walk_stmt(s, f);
                }
            }
        }
        Stmt::Switch { disc, cases, .. } => {
            f(Node::Expr(disc));
            for c in cases {
                if let Some(t) = &c.test {
                    f(Node::Expr(t));
                }
                for s in &c.body {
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
pub fn walk_pattern<'a>(p: &'a Pattern, f: &mut dyn FnMut(Node<'a>)) {
    match p {
        Pattern::Ident(..) => f(Node::Pattern(p)),
        Pattern::Object { props, rest, .. } => {
            for pp in props {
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

fn args<'a>(a: &'a [ExprOrSpread], f: &mut dyn FnMut(Node<'a>)) {
    for x in a {
        f(Node::Expr(&x.expr));
    }
}

/// Visits the direct children of an expression.
#[allow(clippy::too_many_lines)] // A flat list of definitions / one arm per case.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
pub fn walk_expr_children<'a>(e: &'a Expr, f: &mut dyn FnMut(Node<'a>)) {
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
            for x in exprs {
                f(Node::Expr(x));
            }
        }
        Expr::TaggedTemplate { tag, exprs, .. } => {
            f(Node::Expr(tag));
            for x in exprs {
                f(Node::Expr(x));
            }
        }
        Expr::Array(items, _) => {
            for x in items.iter().flatten() {
                f(Node::Expr(&x.expr));
            }
        }
        Expr::Object(props, _) => {
            for p in props {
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
            for x in items {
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
