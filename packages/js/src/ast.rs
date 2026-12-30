//! The abstract syntax tree produced by [`crate::parser`].

pub use crate::lexer::Span;

/// Where the first name that repeats an earlier one is.
#[must_use]
pub fn first_repeat<T>(names: &[(Name<'_>, T)]) -> Option<usize> {
    if names.len() <= 32 {
        return (1..names.len()).find(|&i| names[..i].iter().any(|(n, _)| *n == names[i].0));
    }
    let mut seen = std::collections::BTreeSet::new();
    names.iter().position(|(n, _)| !seen.insert(*n))
}

/// An identifier name: a slice of the source, or of the parse's arena when the source spells
/// it with escapes. Copying one copies a pointer and a length.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name<'a>(pub &'a str);

impl std::ops::Deref for Name<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        self.0
    }
}

impl std::fmt::Debug for Name<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.0, f)
    }
}

impl std::fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl PartialEq<str> for Name<'_> {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for Name<'_> {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl std::borrow::Borrow<str> for Name<'_> {
    fn borrow(&self) -> &str {
        self.0
    }
}

/// A UTF-16 string value in the parse's arena.
pub type Str16<'a> = &'a [u16];

/// An identifier name kept beyond its parse (lazily compiled functions and their references).
pub type OwnedName = std::sync::Arc<str>;

/// A parsed script or module.
#[derive(Debug, Clone, Copy)]
pub struct Program<'a> {
    /// Top-level statements (module items included).
    pub body: &'a [Stmt<'a>],
    /// Whether this is a module.
    pub module: bool,
    /// Whether the code is strict (modules always are).
    pub strict: bool,
    /// Whether a module uses top-level `await`.
    pub has_top_level_await: bool,
    /// The whole program.
    pub span: Span,
    /// The references collected while parsing it.
    pub parsed: Option<&'a ParsedRefs<'a>>,
}

/// The keyword of a variable declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarKind {
    /// `var`
    Var,
    /// `let`
    Let,
    /// `const`
    Const,
    /// `using`
    Using,
    /// `await using`
    AwaitUsing,
}

impl VarKind {
    /// Whether it declares resources disposed of when the scope ends.
    #[must_use]
    pub const fn disposes(self) -> bool {
        matches!(self, Self::Using | Self::AwaitUsing)
    }

    /// Whether its bindings are never assigned again and need an initializer.
    #[must_use]
    pub const fn is_constant(self) -> bool {
        matches!(self, Self::Const | Self::Using | Self::AwaitUsing)
    }
}

/// One declarator: `pattern = init`.
#[derive(Debug, Clone, Copy)]
pub struct VarDecl<'a> {
    /// The binding.
    pub target: Pattern<'a>,
    /// The initializer.
    pub init: Option<Expr<'a>>,
    /// Source range.
    pub span: Span,
}

/// A block of statements.
#[derive(Debug, Clone, Copy)]
pub struct Block<'a> {
    /// Statements.
    pub body: &'a [Stmt<'a>],
    /// Source range.
    pub span: Span,
}

/// Statements and module items.
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs)]
pub enum Stmt<'a> {
    Expr(&'a Expr<'a>, Span),
    Var {
        kind: VarKind,
        decls: &'a [VarDecl<'a>],
        span: Span,
    },
    Function(&'a Function<'a>),
    Class(&'a Class<'a>),
    Return(Option<&'a Expr<'a>>, Span),
    If {
        test: &'a Expr<'a>,
        cons: &'a Self,
        alt: Option<&'a Self>,
        span: Span,
    },
    Block(Block<'a>),
    For {
        init: Option<ForInit<'a>>,
        test: Option<&'a Expr<'a>>,
        update: Option<&'a Expr<'a>>,
        body: &'a Self,
        span: Span,
    },
    ForIn {
        left: ForHead<'a>,
        right: &'a Expr<'a>,
        body: &'a Self,
        span: Span,
    },
    ForOf {
        left: ForHead<'a>,
        right: &'a Expr<'a>,
        body: &'a Self,
        is_await: bool,
        span: Span,
    },
    While {
        test: &'a Expr<'a>,
        body: &'a Self,
        span: Span,
    },
    DoWhile {
        body: &'a Self,
        test: &'a Expr<'a>,
        span: Span,
    },
    Break(Option<Name<'a>>, Span),
    Continue(Option<Name<'a>>, Span),
    Throw(&'a Expr<'a>, Span),
    Try {
        block: Block<'a>,
        param: Option<Pattern<'a>>,
        handler: Option<Block<'a>>,
        finalizer: Option<Block<'a>>,
        span: Span,
    },
    Switch {
        disc: &'a Expr<'a>,
        cases: &'a [SwitchCase<'a>],
        span: Span,
    },
    Labeled {
        label: Name<'a>,
        body: &'a Self,
        span: Span,
    },
    Empty(Span),
    Debugger(Span),
    With {
        object: &'a Expr<'a>,
        body: &'a Self,
        span: Span,
    },
    Import(&'a ImportDecl<'a>),
    Export(&'a ExportDecl<'a>),
}

/// `case test: body` or `default: body`.
#[derive(Debug, Clone, Copy)]
pub struct SwitchCase<'a> {
    /// `None` for `default`.
    pub test: Option<Expr<'a>>,
    /// Statements.
    pub body: &'a [Stmt<'a>],
    /// Source range.
    pub span: Span,
}

/// The first clause of a `for (;;)`.
#[derive(Debug, Clone, Copy)]
pub enum ForInit<'a> {
    /// A declaration.
    Var(VarKind, &'a [VarDecl<'a>]),
    /// An expression.
    Expr(&'a Expr<'a>),
}

/// The left side of `for-in` / `for-of`.
#[derive(Debug, Clone, Copy)]
pub enum ForHead<'a> {
    /// A declaration (`var` may carry a legacy initializer in sloppy `for-in`).
    Var(VarKind, Pattern<'a>, Option<&'a Expr<'a>>),
    /// An assignment target.
    Target(Pattern<'a>),
}

/// Binding and assignment patterns.
#[derive(Debug, Clone, Copy)]
pub enum Pattern<'a> {
    /// A name.
    Ident(Name<'a>, Span),
    /// `{ a, b: c, ...rest }`.
    Object {
        /// Properties.
        props: &'a [PatProp<'a>],
        /// Rest element.
        rest: Option<&'a Self>,
        /// Source range.
        span: Span,
    },
    /// `[a, , b, ...rest]`.
    Array {
        /// Elements (`None` is a hole).
        elems: &'a [Option<Self>],
        /// Rest element.
        rest: Option<&'a Self>,
        /// Source range.
        span: Span,
    },
    /// `target = default`.
    Assign(&'a Self, &'a Expr<'a>),
    /// A member expression target (assignment patterns only).
    Expr(&'a Expr<'a>),
}

impl<'a> Pattern<'a> {
    /// Collects bound names in source order.
    pub fn bound_names(&self, out: &mut Vec<(Name<'a>, Span)>) {
        self.each_bound_name(&mut |n, s| out.push((n, s)));
    }

    /// Calls `f` with each bound name in source order.
    pub fn each_bound_name(&self, f: &mut dyn FnMut(Name<'a>, Span)) {
        if crate::stack::low() {
            return;
        }
        match self {
            Self::Ident(n, s) => f(*n, *s),
            Self::Object { props, rest, .. } => {
                for p in *props {
                    p.value.each_bound_name(f);
                }
                if let Some(r) = rest {
                    r.each_bound_name(f);
                }
            }
            Self::Array { elems, rest, .. } => {
                for p in elems.iter().flatten() {
                    p.each_bound_name(f);
                }
                if let Some(r) = rest {
                    r.each_bound_name(f);
                }
            }
            Self::Assign(p, _) => p.each_bound_name(f),
            Self::Expr(_) => {}
        }
    }

    /// Whether this is a plain identifier.
    #[must_use]
    pub const fn is_ident(&self) -> bool {
        matches!(self, Self::Ident(..))
    }
}

/// A property in an object pattern.
#[derive(Debug, Clone, Copy)]
pub struct PatProp<'a> {
    /// The key.
    pub key: PropKey<'a>,
    /// The target (possibly with default).
    pub value: Pattern<'a>,
}

/// Property keys.
#[derive(Debug, Clone, Copy)]
pub enum PropKey<'a> {
    /// An identifier or string key.
    Name(Str16<'a>),
    /// A numeric key (canonicalized to a string at runtime).
    Number(f64),
    /// A `BigInt` key: decimal digits.
    BigInt(Name<'a>),
    /// `[expr]`.
    Computed(&'a Expr<'a>),
    /// `#name` (class members only).
    Private(Name<'a>),
}

/// Function parameters.
#[derive(Debug, Clone, Copy)]
pub struct Param<'a> {
    /// The binding (possibly with default).
    pub pattern: Pattern<'a>,
    /// `...pattern`.
    pub rest: bool,
}

/// What kind of callable a function is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionKind {
    /// A declaration or expression.
    Normal,
    /// An arrow function.
    Arrow,
    /// An object or class method.
    Method,
    /// A getter.
    Getter,
    /// A setter.
    Setter,
    /// A base class constructor.
    ClassConstructor,
    /// A derived class constructor.
    DerivedConstructor,
    /// A class field initializer or static block, compiled as a method.
    ClassInitializer,
}

/// A function of any kind.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // Independent syntactic flags.
pub struct Function<'a> {
    /// The binding identifier.
    pub name: Option<Name<'a>>,
    /// Parameters.
    pub params: &'a [Param<'a>],
    /// Body statements (an expression-bodied arrow has one `Return`).
    pub body: &'a [Stmt<'a>],
    /// Kind.
    pub kind: FunctionKind,
    /// `async`.
    pub is_async: bool,
    /// `function*`.
    pub is_generator: bool,
    /// Strict code.
    pub strict: bool,
    /// Parameters are all plain identifiers without defaults or rest.
    pub simple_params: bool,
    /// An arrow function with an expression body.
    pub expression_body: bool,
    /// The function contains a direct `eval` call (in itself or a nested arrow).
    pub has_direct_eval: bool,
    /// The function references `arguments` (itself or nested arrows).
    pub uses_arguments: bool,
    /// The source range for `Function.prototype.toString`.
    pub span: Span,
    /// Set when the body was parsed (and checked for early errors) but dropped: `params` and
    /// `body` are empty and the function is parsed again and compiled on its first call.
    pub lazy: Option<&'a LazyFunction<'a>>,
    /// The references collected while parsing it, for a function compiled from this tree.
    pub parsed: Option<&'a ParsedRefs<'a>>,
}

/// Names collected while parsing a function or script, as the capture analysis would find
/// them by walking it (see `compiler::analysis`).
#[derive(Debug, Clone, Copy)]
pub struct ParsedRefs<'a> {
    /// Names it and its nested functions reference from outside it (its `Refs`).
    pub outward: &'a [&'a str],
    /// Names its nested functions reference from outside them (its captures).
    pub inner: &'a [&'a str],
}

/// What a lazily compiled function keeps from its parse, in the arena: what compiling the
/// enclosing function and making its placeholder need (see [`crate::parser::skip`] for what
/// outlives the parse).
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // Independent syntactic flags.
pub struct LazyFunction<'a> {
    /// The binding identifier.
    pub name: Option<Name<'a>>,
    /// Kind.
    pub kind: FunctionKind,
    /// `async`.
    pub is_async: bool,
    /// `function*`.
    pub is_generator: bool,
    /// Strict code.
    pub strict: bool,
    /// The function references `arguments` (itself or nested arrows).
    pub uses_arguments: bool,
    /// The source range.
    pub span: Span,
    /// Byte offset where parsing starts again: the parameter list, or the start of an arrow
    /// function.
    pub offset: u32,
    /// The parser context around the function.
    pub(crate) ctx: crate::parser::Ctx,
    /// The enclosing context is a class static block (arrow parameter checks).
    pub outer_static_block: bool,
    /// Its parameters are plain identifiers.
    pub simple_params: bool,
    /// The `length` (parameters before the first default or rest).
    pub length: u32,
    /// Names the function and its nested functions reference, as seen from outside, distinct
    /// (`SourceName`s; an index marker points into `refs_extra`).
    pub refs: &'a [crate::bytecode::SourceName],
    /// Referenced names the source does not spell as-is (escaped names).
    pub refs_extra: &'a [&'a str],
    /// Its nested lazy functions' skip data: a range of the arena's skip buffer.
    pub skip: (u32, u32),
}

impl<'a> LazyFunction<'a> {
    /// Its references with their text (`src` is the source it was parsed from).
    pub fn ref_entries<'r>(
        &self,
        src: &'r str,
    ) -> impl Iterator<Item = (crate::bytecode::SourceName, &'r str)> + 'r
    where
        'a: 'r,
    {
        let extra: &'r [&'r str] = self.refs_extra;
        let refs: &'r [crate::bytecode::SourceName] = self.refs;
        refs.iter().map(move |&n| {
            let text = match n.start {
                u32::MAX => crate::bytecode::STATIC_NAMES
                    .get(n.len as usize)
                    .copied()
                    .unwrap_or(""),
                s if s == u32::MAX - 1 => extra.get(n.len as usize).copied().unwrap_or(""),
                s => src
                    .get(s as usize..s.saturating_add(n.len) as usize)
                    .unwrap_or(""),
            };
            (n, text)
        })
    }
}

/// Class element kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassMemberKind {
    /// A method.
    Method,
    /// A getter.
    Getter,
    /// A setter.
    Setter,
    /// A field.
    Field,
    /// `static { }`.
    StaticBlock,
}

/// A class element.
#[derive(Debug, Clone, Copy)]
pub struct ClassMember<'a> {
    /// Kind.
    pub kind: ClassMemberKind,
    /// `static`.
    pub is_static: bool,
    /// The key (unused for static blocks).
    pub key: PropKey<'a>,
    /// The method, the field initializer wrapped as a function, or the static block.
    pub value: Option<&'a Function<'a>>,
    /// Source range.
    pub span: Span,
}

/// A class.
#[derive(Debug, Clone, Copy)]
pub struct Class<'a> {
    /// The binding identifier.
    pub name: Option<Name<'a>>,
    /// `extends` expression.
    pub super_class: Option<&'a Expr<'a>>,
    /// The constructor (synthesized when absent).
    pub constructor: Option<&'a Function<'a>>,
    /// Other members.
    pub members: &'a [ClassMember<'a>],
    /// Source range.
    pub span: Span,
}

/// Unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum UnaryOp {
    Minus,
    Plus,
    Not,
    BitNot,
    Typeof,
    Void,
    Delete,
}

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Exp,
    Shl,
    Shr,
    UShr,
    BitAnd,
    BitOr,
    BitXor,
    Eq,
    NotEq,
    StrictEq,
    StrictNotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    In,
    InstanceOf,
}

/// Short-circuit operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum LogicalOp {
    And,
    Or,
    Nullish,
}

/// Assignment operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    /// `=`
    Assign,
    /// `op=` for an arithmetic or bitwise operator.
    Binary(BinaryOp),
    /// `&&=`, `||=`, `??=`.
    Logical(LogicalOp),
}

/// An argument or array element, possibly spread.
#[derive(Debug, Clone, Copy)]
pub struct ExprOrSpread<'a> {
    /// The expression.
    pub expr: Expr<'a>,
    /// `...expr`.
    pub spread: bool,
}

/// Object literal properties.
#[derive(Debug, Clone, Copy)]
pub enum Prop<'a> {
    /// `key: value` (or shorthand).
    KeyValue(PropKey<'a>, Expr<'a>),
    /// A method, getter or setter.
    Method(PropKey<'a>, &'a Function<'a>),
    /// `...expr`.
    Spread(Expr<'a>),
    /// `__proto__: value` (sets the prototype).
    Proto(Expr<'a>),
}

/// The member part of `obj.prop`, `obj[expr]`, `obj.#priv`.
#[derive(Debug, Clone, Copy)]
pub enum MemberProp<'a> {
    /// `.name`
    Name(Name<'a>),
    /// `[expr]`
    Computed(&'a Expr<'a>),
    /// `.#name`
    Private(Name<'a>),
}

/// A template literal's string pieces.
#[derive(Debug, Clone, Copy)]
pub struct TemplateStrings<'a> {
    /// Cooked values (`None` for invalid escapes in tagged templates).
    pub cooked: &'a [Option<Str16<'a>>],
    /// Raw values.
    pub raw: &'a [Str16<'a>],
}

/// Expressions.
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs)]
pub enum Expr<'a> {
    Ident(Name<'a>, Span),
    This(Span),
    Null(Span),
    Bool(bool, Span),
    Number(f64, Span),
    BigInt(Name<'a>, Span),
    String(Str16<'a>, Span),
    Template {
        strings: &'a TemplateStrings<'a>,
        exprs: &'a [Self],
        span: Span,
    },
    TaggedTemplate {
        tag: &'a Self,
        strings: &'a TemplateStrings<'a>,
        exprs: &'a [Self],
        span: Span,
    },
    RegExp {
        pattern: Name<'a>,
        flags: Name<'a>,
        span: Span,
    },
    Array(&'a [Option<ExprOrSpread<'a>>], Span),
    Object(&'a [Prop<'a>], Span),
    Function(&'a Function<'a>),
    Arrow(&'a Function<'a>),
    Class(&'a Class<'a>),
    Unary(UnaryOp, &'a Self, Span),
    Update {
        increment: bool,
        prefix: bool,
        target: &'a Self,
        span: Span,
    },
    Binary(BinaryOp, &'a Self, &'a Self, Span),
    Logical(LogicalOp, &'a Self, &'a Self, Span),
    Assign {
        op: AssignOp,
        target: &'a Pattern<'a>,
        value: &'a Self,
        span: Span,
    },
    Cond(&'a Self, &'a Self, &'a Self, Span),
    Call {
        callee: &'a Self,
        args: &'a [ExprOrSpread<'a>],
        optional: bool,
        span: Span,
    },
    New {
        callee: &'a Self,
        args: &'a [ExprOrSpread<'a>],
        span: Span,
    },
    Member {
        object: &'a Self,
        prop: MemberProp<'a>,
        optional: bool,
        span: Span,
    },
    SuperMember(MemberProp<'a>, Span),
    SuperCall(&'a [ExprOrSpread<'a>], Span),
    /// The outer boundary of an optional chain: short-circuits to `undefined`.
    OptionalChain(&'a Self, Span),
    Seq(&'a [Self], Span),
    Paren(&'a Self, Span),
    Yield {
        arg: Option<&'a Self>,
        delegate: bool,
        span: Span,
    },
    Await(&'a Self, Span),
    NewTarget(Span),
    ImportMeta(Span),
    ImportCall(&'a Self, Option<&'a Self>, Span),
    PrivateIn(Name<'a>, &'a Self, Span),
}

impl Expr<'_> {
    /// The source range.
    #[must_use]
    pub const fn span(&self) -> Span {
        match self {
            Self::Ident(_, s)
            | Self::This(s)
            | Self::Null(s)
            | Self::Bool(_, s)
            | Self::Number(_, s)
            | Self::BigInt(_, s)
            | Self::String(_, s)
            | Self::Template { span: s, .. }
            | Self::TaggedTemplate { span: s, .. }
            | Self::RegExp { span: s, .. }
            | Self::Array(_, s)
            | Self::Object(_, s)
            | Self::Unary(_, _, s)
            | Self::Update { span: s, .. }
            | Self::Binary(_, _, _, s)
            | Self::Logical(_, _, _, s)
            | Self::Assign { span: s, .. }
            | Self::Cond(_, _, _, s)
            | Self::Call { span: s, .. }
            | Self::New { span: s, .. }
            | Self::Member { span: s, .. }
            | Self::SuperMember(_, s)
            | Self::SuperCall(_, s)
            | Self::OptionalChain(_, s)
            | Self::Seq(_, s)
            | Self::Paren(_, s)
            | Self::Yield { span: s, .. }
            | Self::Await(_, s)
            | Self::NewTarget(s)
            | Self::ImportMeta(s)
            | Self::ImportCall(_, _, s)
            | Self::PrivateIn(_, _, s) => *s,
            Self::Function(f) | Self::Arrow(f) => f.span,
            Self::Class(c) => c.span,
        }
    }

    /// Strips parentheses.
    #[must_use]
    pub const fn unparen(&self) -> &Self {
        let mut e = self;
        while let Self::Paren(inner, _) = e {
            e = inner;
        }
        e
    }

    /// Whether this is an anonymous function or class definition (for name inference).
    #[must_use]
    pub const fn is_anonymous_function(&self) -> bool {
        match self.unparen() {
            Self::Function(f) => f.name.is_none(),
            Self::Arrow(_) => true,
            Self::Class(c) => c.name.is_none(),
            _ => false,
        }
    }
}

/// An import specifier.
#[derive(Debug, Clone, Copy)]
pub enum ImportSpec<'a> {
    /// `import x from`
    Default(Name<'a>),
    /// `import * as x from`
    Namespace(Name<'a>),
    /// `import { imported as local } from`
    Named {
        /// The exported name in the source module.
        imported: Name<'a>,
        /// The local binding.
        local: Name<'a>,
    },
}

/// What a declaration imports from: `"name" with { key: "value" }`.
#[derive(Debug, Clone, Copy)]
pub struct ModuleSource<'a> {
    /// The module request.
    pub name: Name<'a>,
    /// Its attributes: keys and values.
    pub attributes: &'a [(Name<'a>, Name<'a>)],
}

/// `import ... from "source"` or `import "source"`.
#[derive(Debug, Clone, Copy)]
pub struct ImportDecl<'a> {
    /// Specifiers.
    pub specifiers: &'a [ImportSpec<'a>],
    /// The module request.
    pub source: ModuleSource<'a>,
    /// Source range.
    pub span: Span,
}

/// An export specifier `local as exported`.
#[derive(Debug, Clone, Copy)]
pub struct ExportSpec<'a> {
    /// The local name (or the imported name for re-exports).
    pub local: Name<'a>,
    /// The exported name.
    pub exported: Name<'a>,
}

/// Export declarations.
#[derive(Debug, Clone, Copy)]
pub enum ExportDecl<'a> {
    /// `export var/let/const/function/class ...`
    Decl(Stmt<'a>),
    /// `export default function/class ...` (named or anonymous).
    DefaultDecl(Stmt<'a>),
    /// `export default expr;`
    DefaultExpr(Expr<'a>),
    /// `export { a as b };`
    Named(&'a [ExportSpec<'a>]),
    /// `export { a as b } from "m";`
    NamedFrom(&'a [ExportSpec<'a>], ModuleSource<'a>),
    /// `export * from "m";`
    All(ModuleSource<'a>),
    /// `export * as ns from "m";`
    AllAs(Name<'a>, ModuleSource<'a>),
}
