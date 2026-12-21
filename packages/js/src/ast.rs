//! The abstract syntax tree produced by [`crate::parser`].

use std::rc::Rc;

pub use crate::lexer::Span;

/// An identifier name, cheap to clone.
pub type Name = Rc<str>;

/// A UTF-16 string value.
pub type Str16 = Rc<[u16]>;

/// A parsed script or module.
#[derive(Debug, Clone)]
pub struct Program {
    /// Top-level statements (module items included).
    pub body: Vec<Stmt>,
    /// Whether this is a module.
    pub module: bool,
    /// Whether the code is strict (modules always are).
    pub strict: bool,
    /// Whether a module uses top-level `await`.
    pub has_top_level_await: bool,
    /// The whole program.
    pub span: Span,
}

/// `var`, `let` or `const`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarKind {
    /// `var`
    Var,
    /// `let`
    Let,
    /// `const`
    Const,
}

/// One declarator: `pattern = init`.
#[derive(Debug, Clone)]
pub struct VarDecl {
    /// The binding.
    pub target: Pattern,
    /// The initializer.
    pub init: Option<Expr>,
    /// Source range.
    pub span: Span,
}

/// A block of statements.
#[derive(Debug, Clone)]
pub struct Block {
    /// Statements.
    pub body: Vec<Stmt>,
    /// Source range.
    pub span: Span,
}

/// Statements and module items.
#[derive(Debug, Clone)]
#[allow(missing_docs)]
pub enum Stmt {
    Expr(Box<Expr>, Span),
    Var {
        kind: VarKind,
        decls: Vec<VarDecl>,
        span: Span,
    },
    Function(Rc<Function>),
    Class(Rc<Class>),
    Return(Option<Box<Expr>>, Span),
    If {
        test: Box<Expr>,
        cons: Box<Self>,
        alt: Option<Box<Self>>,
        span: Span,
    },
    Block(Block),
    For {
        init: Option<ForInit>,
        test: Option<Box<Expr>>,
        update: Option<Box<Expr>>,
        body: Box<Self>,
        span: Span,
    },
    ForIn {
        left: ForHead,
        right: Box<Expr>,
        body: Box<Self>,
        span: Span,
    },
    ForOf {
        left: ForHead,
        right: Box<Expr>,
        body: Box<Self>,
        is_await: bool,
        span: Span,
    },
    While {
        test: Box<Expr>,
        body: Box<Self>,
        span: Span,
    },
    DoWhile {
        body: Box<Self>,
        test: Box<Expr>,
        span: Span,
    },
    Break(Option<Name>, Span),
    Continue(Option<Name>, Span),
    Throw(Box<Expr>, Span),
    Try {
        block: Block,
        param: Option<Pattern>,
        handler: Option<Block>,
        finalizer: Option<Block>,
        span: Span,
    },
    Switch {
        disc: Box<Expr>,
        cases: Vec<SwitchCase>,
        span: Span,
    },
    Labeled {
        label: Name,
        body: Box<Self>,
        span: Span,
    },
    Empty(Span),
    Debugger(Span),
    With {
        object: Box<Expr>,
        body: Box<Self>,
        span: Span,
    },
    Import(Rc<ImportDecl>),
    Export(Rc<ExportDecl>),
}

/// `case test: body` or `default: body`.
#[derive(Debug, Clone)]
pub struct SwitchCase {
    /// `None` for `default`.
    pub test: Option<Expr>,
    /// Statements.
    pub body: Vec<Stmt>,
}

/// The first clause of a `for (;;)`.
#[derive(Debug, Clone)]
pub enum ForInit {
    /// A declaration.
    Var(VarKind, Vec<VarDecl>),
    /// An expression.
    Expr(Box<Expr>),
}

/// The left side of `for-in` / `for-of`.
#[derive(Debug, Clone)]
pub enum ForHead {
    /// A declaration (`var` may carry a legacy initializer in sloppy `for-in`).
    Var(VarKind, Pattern, Option<Box<Expr>>),
    /// An assignment target.
    Target(Pattern),
}

/// Binding and assignment patterns.
#[derive(Debug, Clone)]
pub enum Pattern {
    /// A name.
    Ident(Name, Span),
    /// `{ a, b: c, ...rest }`.
    Object {
        /// Properties.
        props: Vec<PatProp>,
        /// Rest element.
        rest: Option<Box<Self>>,
        /// Source range.
        span: Span,
    },
    /// `[a, , b, ...rest]`.
    Array {
        /// Elements (`None` is a hole).
        elems: Vec<Option<Self>>,
        /// Rest element.
        rest: Option<Box<Self>>,
        /// Source range.
        span: Span,
    },
    /// `target = default`.
    Assign(Box<Self>, Box<Expr>),
    /// A member expression target (assignment patterns only).
    Expr(Box<Expr>),
}

impl Pattern {
    /// Collects bound names in source order.
    pub fn bound_names(&self, out: &mut Vec<(Name, Span)>) {
        match self {
            Self::Ident(n, s) => out.push((n.clone(), *s)),
            Self::Object { props, rest, .. } => {
                for p in props {
                    p.value.bound_names(out);
                }
                if let Some(r) = rest {
                    r.bound_names(out);
                }
            }
            Self::Array { elems, rest, .. } => {
                for p in elems.iter().flatten() {
                    p.bound_names(out);
                }
                if let Some(r) = rest {
                    r.bound_names(out);
                }
            }
            Self::Assign(p, _) => p.bound_names(out),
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
#[derive(Debug, Clone)]
pub struct PatProp {
    /// The key.
    pub key: PropKey,
    /// The target (possibly with default).
    pub value: Pattern,
}

/// Property keys.
#[derive(Debug, Clone)]
pub enum PropKey {
    /// An identifier or string key.
    Name(Str16),
    /// A numeric key (canonicalized to a string at runtime).
    Number(f64),
    /// A `BigInt` key: decimal digits.
    BigInt(Name),
    /// `[expr]`.
    Computed(Box<Expr>),
    /// `#name` (class members only).
    Private(Name),
}

impl PropKey {
    /// The static string value, if the key is a literal name.
    #[must_use]
    pub fn static_name(&self) -> Option<String> {
        match self {
            Self::Name(s) => Some(String::from_utf16_lossy(s)),
            _ => None,
        }
    }
}

/// Function parameters.
#[derive(Debug, Clone)]
pub struct Param {
    /// The binding (possibly with default).
    pub pattern: Pattern,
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
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // Independent syntactic flags.
pub struct Function {
    /// The binding identifier.
    pub name: Option<Name>,
    /// Parameters.
    pub params: Vec<Param>,
    /// Body statements (an expression-bodied arrow has one `Return`).
    pub body: Vec<Stmt>,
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
    pub lazy: Option<Box<LazyFunction>>,
}

/// What a lazily compiled function keeps from its first parse.
#[derive(Debug, Clone)]
pub struct LazyFunction {
    /// Byte offset where parsing starts again: the parameter list, or the start of an arrow
    /// function.
    pub offset: u32,
    /// The parser context around the function.
    pub(crate) ctx: crate::parser::Ctx,
    /// The enclosing context is a class static block (arrow parameter checks).
    pub outer_static_block: bool,
    /// The `length` (parameters before the first default or rest).
    pub length: u32,
    /// Names the function and its nested functions reference, as seen from outside.
    pub refs: Rc<crate::compiler::analysis::Refs>,
    /// Its nested lazy functions, so parsing it again can skip them.
    pub inner: Vec<crate::parser::LazyChild>,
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
#[derive(Debug, Clone)]
pub struct ClassMember {
    /// Kind.
    pub kind: ClassMemberKind,
    /// `static`.
    pub is_static: bool,
    /// The key (unused for static blocks).
    pub key: PropKey,
    /// The method, the field initializer wrapped as a function, or the static block.
    pub value: Option<Rc<Function>>,
    /// Source range.
    pub span: Span,
}

/// A class.
#[derive(Debug, Clone)]
pub struct Class {
    /// The binding identifier.
    pub name: Option<Name>,
    /// `extends` expression.
    pub super_class: Option<Box<Expr>>,
    /// The constructor (synthesized when absent).
    pub constructor: Option<Rc<Function>>,
    /// Other members.
    pub members: Vec<ClassMember>,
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
#[derive(Debug, Clone)]
pub struct ExprOrSpread {
    /// The expression.
    pub expr: Expr,
    /// `...expr`.
    pub spread: bool,
}

/// Object literal properties.
#[derive(Debug, Clone)]
pub enum Prop {
    /// `key: value` (or shorthand).
    KeyValue(PropKey, Expr),
    /// A method, getter or setter.
    Method(PropKey, Rc<Function>),
    /// `...expr`.
    Spread(Expr),
    /// `__proto__: value` (sets the prototype).
    Proto(Expr),
}

/// The member part of `obj.prop`, `obj[expr]`, `obj.#priv`.
#[derive(Debug, Clone)]
pub enum MemberProp {
    /// `.name`
    Name(Name),
    /// `[expr]`
    Computed(Box<Expr>),
    /// `.#name`
    Private(Name),
}

/// A template literal's string pieces.
#[derive(Debug, Clone)]
pub struct TemplateStrings {
    /// Cooked values (`None` for invalid escapes in tagged templates).
    pub cooked: Vec<Option<Str16>>,
    /// Raw values.
    pub raw: Vec<Str16>,
}

/// Expressions.
#[derive(Debug, Clone)]
#[allow(missing_docs)]
pub enum Expr {
    Ident(Name, Span),
    This(Span),
    Null(Span),
    Bool(bool, Span),
    Number(f64, Span),
    BigInt(Name, Span),
    String(Str16, Span),
    Template {
        strings: Rc<TemplateStrings>,
        exprs: Vec<Self>,
        span: Span,
    },
    TaggedTemplate {
        tag: Box<Self>,
        strings: Rc<TemplateStrings>,
        exprs: Vec<Self>,
        span: Span,
    },
    RegExp {
        pattern: Name,
        flags: Name,
        span: Span,
    },
    Array(Vec<Option<ExprOrSpread>>, Span),
    Object(Vec<Prop>, Span),
    Function(Rc<Function>),
    Arrow(Rc<Function>),
    Class(Rc<Class>),
    Unary(UnaryOp, Box<Self>, Span),
    Update {
        increment: bool,
        prefix: bool,
        target: Box<Self>,
        span: Span,
    },
    Binary(BinaryOp, Box<Self>, Box<Self>, Span),
    Logical(LogicalOp, Box<Self>, Box<Self>, Span),
    Assign {
        op: AssignOp,
        target: Box<Pattern>,
        value: Box<Self>,
        span: Span,
    },
    Cond(Box<Self>, Box<Self>, Box<Self>, Span),
    Call {
        callee: Box<Self>,
        args: Vec<ExprOrSpread>,
        optional: bool,
        span: Span,
    },
    New {
        callee: Box<Self>,
        args: Vec<ExprOrSpread>,
        span: Span,
    },
    Member {
        object: Box<Self>,
        prop: MemberProp,
        optional: bool,
        span: Span,
    },
    SuperMember(MemberProp, Span),
    SuperCall(Vec<ExprOrSpread>, Span),
    /// The outer boundary of an optional chain: short-circuits to `undefined`.
    OptionalChain(Box<Self>, Span),
    Seq(Vec<Self>, Span),
    Paren(Box<Self>, Span),
    Yield {
        arg: Option<Box<Self>>,
        delegate: bool,
        span: Span,
    },
    Await(Box<Self>, Span),
    NewTarget(Span),
    ImportMeta(Span),
    ImportCall(Box<Self>, Option<Box<Self>>, Span),
    PrivateIn(Name, Box<Self>, Span),
}

impl Expr {
    /// The source range.
    #[must_use]
    pub fn span(&self) -> Span {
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
    pub fn unparen(&self) -> &Self {
        let mut e = self;
        while let Self::Paren(inner, _) = e {
            e = inner;
        }
        e
    }

    /// Whether this is an anonymous function or class definition (for name inference).
    #[must_use]
    pub fn is_anonymous_function(&self) -> bool {
        match self.unparen() {
            Self::Function(f) => f.name.is_none(),
            Self::Arrow(_) => true,
            Self::Class(c) => c.name.is_none(),
            _ => false,
        }
    }
}

/// An import specifier.
#[derive(Debug, Clone)]
pub enum ImportSpec {
    /// `import x from`
    Default(Name),
    /// `import * as x from`
    Namespace(Name),
    /// `import { imported as local } from`
    Named {
        /// The exported name in the source module.
        imported: Name,
        /// The local binding.
        local: Name,
    },
}

/// `import ... from "source"` or `import "source"`.
#[derive(Debug, Clone)]
pub struct ImportDecl {
    /// Specifiers.
    pub specifiers: Vec<ImportSpec>,
    /// The module request.
    pub source: Name,
    /// Source range.
    pub span: Span,
}

/// An export specifier `local as exported`.
#[derive(Debug, Clone)]
pub struct ExportSpec {
    /// The local name (or the imported name for re-exports).
    pub local: Name,
    /// The exported name.
    pub exported: Name,
}

/// Export declarations.
#[derive(Debug, Clone)]
pub enum ExportDecl {
    /// `export var/let/const/function/class ...`
    Decl(Stmt),
    /// `export default function/class ...` (named or anonymous).
    DefaultDecl(Stmt),
    /// `export default expr;`
    DefaultExpr(Expr),
    /// `export { a as b };`
    Named(Vec<ExportSpec>),
    /// `export { a as b } from "m";`
    NamedFrom(Vec<ExportSpec>, Name),
    /// `export * from "m";`
    All(Name),
    /// `export * as ns from "m";`
    AllAs(Name, Name),
}
