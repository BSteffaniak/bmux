//! A recursive-descent parser for the complete ECMAScript grammar with early errors.
//!
//! Expressions use precedence climbing. Arrow parameters and destructuring assignment are parsed
//! with a cover grammar: the parser reads an expression and reinterprets it as a pattern when an
//! `=>` or `=` follows.

mod expr;
mod func;
pub(crate) mod skip;
mod stmt;

use std::collections::{BTreeMap, BTreeSet};

use crate::arena::Arena;
use crate::ast::{Function, Name, Program, Stmt};
use crate::lexer::{Lexer, Punct, Span, SyntaxError, Token, TokenKind};

/// Options for [`parse`].
#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)] // Independent switches mirroring the eval contexts.
pub struct ParseOptions {
    /// Parse with the `Module` goal.
    pub module: bool,
    /// Start in strict mode (for example, direct eval in strict code).
    pub strict: bool,
    /// Eval code inside a function: `new.target` is allowed.
    pub allow_new_target: bool,
    /// Eval code inside a method: `super.x` is allowed.
    pub allow_super_property: bool,
    /// Eval code inside a derived constructor: `super()` is allowed.
    pub allow_super_call: bool,
    /// Eval code inside a class field initializer: `arguments` is forbidden.
    pub in_class_field: bool,
    /// Private names visible to eval code from enclosing classes.
    pub private_names_visible: bool,
    /// Parse a function body for the `Function` constructor (allows `return`).
    pub function_body: bool,
    /// The body is a generator body (for `Function` constructor variants).
    pub generator: bool,
    /// The body is an async body.
    pub is_async: bool,
    /// Allow `await` at the top level of a script, as prompts do.
    pub top_level_await: bool,
    /// Drop the bodies of nested functions after checking them (see
    /// [`crate::ast::LazyFunction`]); they are parsed again when first called.
    pub lazy: bool,
}

/// Parses `src` as a script or module.
///
/// # Errors
///
/// * The source has a syntax error or violates an early error rule.
pub fn parse<'a>(
    src: &'a str,
    arena: &'a Arena,
    options: ParseOptions,
) -> Result<Program<'a>, SyntaxError> {
    let mut p = Parser::new(src, arena, options)?;
    let program = p.parse_program()?;
    crate::stack::finish()?;
    Ok(program)
}

/// Parses `src` as the body of a function with these parameters (distinct names).
///
/// # Errors
///
/// * The source has a syntax error or violates an early error rule.
pub fn parse_function_body<'a>(
    src: &'a str,
    arena: &'a Arena,
    parameters: &[&str],
) -> Result<Function<'a>, SyntaxError> {
    let options = ParseOptions {
        lazy: true,
        ..ParseOptions::default()
    };
    let mut p = Parser::new(src, arena, options)?;
    let f = p.parse_whole_function_body(parameters)?;
    crate::stack::finish()?;
    Ok(f)
}

/// Parses eval code with a set of private names visible from the enclosing class scopes.
///
/// # Errors
///
/// * The source has a syntax error or violates an early error rule.
pub fn parse_with_private_names<'a>(
    src: &'a str,
    arena: &'a Arena,
    options: ParseOptions,
    private_names: &[crate::ast::OwnedName],
) -> Result<Program<'a>, SyntaxError> {
    let mut p = Parser::new(src, arena, options)?;
    if !private_names.is_empty() {
        let mut scope = PrivateScope::default();
        for n in private_names {
            scope
                .declared
                .insert(Name(arena.alloc_str(n)), PrivateKind::Field);
        }
        p.private_scopes.push(scope);
    }
    let program = p.parse_program()?;
    crate::stack::finish()?;
    Ok(program)
}

/// What [`reparse_function`] needs to know about a lazily compiled function.
#[derive(Debug, Clone)]
pub struct LazyHeader {
    /// The binding identifier.
    pub name: Option<crate::bytecode::BindingName>,
    /// Kind.
    pub kind: crate::ast::FunctionKind,
    /// `async`.
    pub is_async: bool,
    /// Generator.
    pub is_generator: bool,
    /// The function's whole source range.
    pub span: Span,
    /// Byte offset where parsing starts again.
    pub offset: u32,
    /// The parser context around the function.
    pub(crate) ctx: Ctx,
    /// The enclosing context is a class static block.
    pub outer_static_block: bool,
}

impl LazyHeader {
    /// A header made from a function's place in `src` alone, for one that was never lazy: what
    /// is around it is unknown, so everything that may be allowed there is. `None` when its
    /// parameter list is not found at a glance (computed names, classes).
    pub(crate) fn of_place(src: &str, arena: &Arena, code: &crate::bytecode::Code) -> Option<Self> {
        use crate::ast::FunctionKind;
        let span = Span::new(code.span.0, code.span.1);
        src.get(span.start as usize..span.end as usize)?;
        let offset = match code.kind {
            FunctionKind::Arrow => span.start,
            FunctionKind::ClassInitializer => return None,
            _ => {
                // `async function * name (` has the most tokens before it.
                let mut lexer = Lexer::new(src, arena, false);
                lexer.seek(span.start as usize);
                (0..5).find_map(|at| match lexer.next_token().ok()? {
                    Token {
                        kind: TokenKind::Punct(Punct::LParen),
                        span,
                        ..
                    } => Some(Some(span.start)),
                    Token {
                        kind: TokenKind::Punct(Punct::LBracket),
                        ..
                    } => Some(None),
                    Token {
                        kind: TokenKind::Identifier { name, .. },
                        ..
                    } if at == 0 && name.0 == "class" => Some(None),
                    _ => None,
                })??
            }
        };
        Some(Self {
            name: None,
            kind: code.kind,
            is_async: code.is_async,
            is_generator: code.is_generator,
            span,
            offset,
            ctx: Ctx {
                strict: code.strict,
                in_function: true,
                return_ok: true,
                super_prop: true,
                super_call: true,
                new_target: true,
                ..Ctx::default()
            },
            outer_static_block: false,
        })
    }
}

/// Parses a lazily compiled function again (see [`crate::ast::LazyFunction`]), with its own
/// parameters and body; functions nested in it are lazy again.
///
/// # Errors
///
/// * The source no longer parses (it was checked by the first parse, so only when `src` is
///   not the text the function came from).
pub fn reparse_function<'a>(
    src: &'a str,
    arena: &'a Arena,
    header: &LazyHeader,
) -> Result<crate::ast::Function<'a>, SyntaxError> {
    use crate::ast::{Expr, FunctionKind, Param, Pattern};
    let options = ParseOptions {
        module: header.ctx.module,
        lazy: true,
        ..ParseOptions::default()
    };
    let mut lx = Lexer::new(src, arena, options.module);
    lx.seek(header.offset as usize);
    let tok = lx.next_token()?;
    let mut p = Parser::new_with(lx, tok, options);
    p.ctx = header.ctx;
    p.reparse_offset = Some(header.offset);
    // The arena's skip buffer starts with the function's skip data: its nested functions.
    let len = u32::try_from(arena.skip().len()).unwrap_or(0);
    if skip::index(&arena.skip(), (0, len), &mut p.skip).is_none() {
        // Damaged skip data only costs parsing the nested functions again.
        p.skip.clear();
    }
    p.private_scopes.push(PrivateScope::default());
    p.push_scope(ScopeKind::Function);
    let start = header.span.start;
    let f = if header.kind == FunctionKind::Arrow {
        if header.is_async {
            p.advance()?;
        }
        let params = if p.is(Punct::LParen) {
            p.parse_params()?
        } else {
            let TokenKind::Identifier { name, .. } = &p.tok.kind else {
                return p.unexpected();
            };
            let name: Name<'a> = *name;
            let span = p.tok.span;
            p.advance()?;
            vec![Param {
                pattern: Pattern::Ident(name, span),
                rest: false,
            }]
        };
        p.ctx = header.ctx;
        p.ctx.static_block = header.outer_static_block;
        match p.parse_arrow_function(start, params, header.is_async, false)? {
            Expr::Arrow(f) => *f,
            _ => return p.unexpected(),
        }
    } else {
        let name = header
            .name
            .as_ref()
            .map(|n| (Name(n.in_parse(src, arena)), Span::new(start, start)));
        *(p.parse_function_rest(
            start,
            name,
            header.kind,
            header.is_async,
            header.is_generator,
        )?)
    };
    crate::stack::finish()?;
    Ok(crate::ast::Function {
        span: header.span,
        ..f
    })
}

#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)] // Independent grammar parameters, as in the spec.
pub(crate) struct Ctx {
    pub strict: bool,
    pub in_function: bool,
    pub yield_kw: bool,
    pub await_kw: bool,
    pub module: bool,
    pub return_ok: bool,
    pub super_prop: bool,
    pub super_call: bool,
    pub new_target: bool,
    pub class_field: bool,
    pub static_block: bool,
    /// `in` is allowed as a binary operator (false in `for (` initializers).
    pub no_in: bool,
    /// Inside formal parameters: `yield`/`await` expressions are errors.
    pub in_params: bool,
}

impl Ctx {
    /// The flags as bits (for the code cache).
    pub(crate) const fn bits(self) -> u16 {
        let f = [
            self.strict,
            self.in_function,
            self.yield_kw,
            self.await_kw,
            self.module,
            self.return_ok,
            self.super_prop,
            self.super_call,
            self.new_target,
            self.class_field,
            self.static_block,
            self.no_in,
            self.in_params,
        ];
        let mut bits = 0;
        let mut i = 0;
        while i < f.len() {
            if f[i] {
                bits |= 1 << i;
            }
            i += 1;
        }
        bits
    }

    /// The flags from [`Self::bits`].
    pub(crate) fn from_bits(bits: u16) -> Self {
        let b = |i: u16| bits & (1 << i) != 0;
        Self {
            strict: b(0),
            in_function: b(1),
            yield_kw: b(2),
            await_kw: b(3),
            module: b(4),
            return_ok: b(5),
            super_prop: b(6),
            super_call: b(7),
            new_target: b(8),
            class_field: b(9),
            static_block: b(10),
            no_in: b(11),
            in_params: b(12),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeKind {
    Function,
    Block,
    /// The clauses of a `switch`.
    Switch,
    Catch,
    /// Top level of a script, eval code or function constructor body.
    Script,
    Module,
}

/// A set of names in a parser scope. Hashed (in-crate FNV hasher, as for atoms): scopes are
/// made and dropped for every block and function, an ordered set would allocate a node per few
/// names, and a hash set keeps its capacity when the scope is reused.
/// A set of declared names: a list searched linearly while small (most scopes declare a few
/// names), with a hash index once it grows.
#[derive(Debug, Default, Clone)]
pub(crate) struct NameSet<'a> {
    items: Vec<Name<'a>>,
    index: Option<std::collections::HashSet<Name<'a>, crate::atoms::UnitsHashBuilder>>,
}

impl<'a> NameSet<'a> {
    /// Sets up to this many names have no index.
    const LINEAR: usize = 16;

    pub fn contains(&self, n: &Name<'a>) -> bool {
        self.index
            .as_ref()
            .map_or_else(|| self.items.iter().any(|x| x.0 == n.0), |i| i.contains(n))
    }

    pub fn insert(&mut self, n: Name<'a>) -> bool {
        if self.contains(&n) {
            return false;
        }
        self.items.push(n);
        if let Some(i) = &mut self.index {
            i.insert(n);
        } else if self.items.len() > Self::LINEAR {
            self.index = Some(self.items.iter().copied().collect());
        }
        true
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.index = None;
    }

    fn relife<'b>(self) -> NameSet<'b> {
        NameSet {
            items: crate::arena::recycle(self.items),
            index: None,
        }
    }
}

impl Scope<'_> {
    fn relife<'b>(self) -> Scope<'b> {
        Scope {
            kind: None,
            lexical: self.lexical.relife(),
            vars: self.vars.relife(),
            params: self.params.relife(),
            block_functions: self.block_functions.relife(),
            simple_catch: false,
        }
    }
}

/// The parser's buffers kept between parses (see [`crate::arena::Spare`]).
#[derive(Default)]
pub(crate) struct Parts<'a> {
    scopes: Vec<Scope<'a>>,
    labels: Vec<Label<'a>>,
    private_scopes: Vec<PrivateScope<'a>>,
    fn_flags: Vec<FnFlags>,
    direct_evals: Vec<u32>,
    ref_log: Vec<Logged<'a>>,
    inner_log: Vec<Logged<'a>>,
    names_scratch: Vec<&'a str>,
    names_out: Vec<&'a str>,
    source_names: Vec<crate::bytecode::SourceName>,
    ref_dedupe: Vec<u32>,
    ref_seen: Vec<u8>,
    array_trailing_comma: Vec<u32>,
    export_locals: Vec<(Name<'a>, u32)>,
    skip: Vec<skip::Entry>,
    name_scratch: Vec<(Name<'a>, Span)>,
    pools: Pools<'a>,
    spare_scopes: Vec<Scope<'a>>,
    analysis: Option<crate::compiler::analysis::Parts>,
}

impl Parts<'_> {
    /// The same buffers, emptied, for a parse with another lifetime.
    fn relife<'b>(self) -> Parts<'b> {
        use crate::arena::recycle;
        let mut skip = self.skip;
        skip.clear();
        let mut fn_flags = self.fn_flags;
        fn_flags.clear();
        let mut direct_evals = self.direct_evals;
        direct_evals.clear();
        let mut array_trailing_comma = self.array_trailing_comma;
        array_trailing_comma.clear();
        let mut private_scopes = self.private_scopes;
        private_scopes.clear();
        Parts {
            scopes: recycle(self.scopes),
            labels: recycle(self.labels),
            private_scopes: recycle(private_scopes),
            fn_flags,
            direct_evals,
            ref_log: recycle(self.ref_log),
            inner_log: recycle(self.inner_log),
            names_scratch: recycle(self.names_scratch),
            names_out: recycle(self.names_out),
            source_names: self.source_names,
            ref_dedupe: self.ref_dedupe,
            ref_seen: self.ref_seen,
            array_trailing_comma,
            export_locals: recycle(self.export_locals),
            skip,
            name_scratch: recycle(self.name_scratch),
            pools: self.pools.relife(),
            spare_scopes: self.spare_scopes.into_iter().map(Scope::relife).collect(),
            analysis: self.analysis,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Scope<'a> {
    pub kind: Option<ScopeKind>,
    pub lexical: NameSet<'a>,
    pub vars: NameSet<'a>,
    pub params: NameSet<'a>,
    /// Sloppy block-level function declarations, which may repeat.
    pub block_functions: NameSet<'a>,
    /// Names bound by a simple catch parameter (Annex B lets `var` redeclare them).
    pub simple_catch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrivateKind {
    Field,
    Method,
    Getter,
    Setter,
    StaticGetter,
    StaticSetter,
    Accessor,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct PrivateScope<'a> {
    pub declared: BTreeMap<Name<'a>, PrivateKind>,
    pub referenced: Vec<(Name<'a>, u32)>,
}

#[derive(Debug, Clone)]
pub(crate) struct Label<'a> {
    pub name: Name<'a>,
    pub is_loop: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FnFlags {
    pub has_direct_eval: bool,
    pub uses_arguments: bool,
    /// The function or a nested one has a direct `eval` or a `with` statement: its references
    /// are not narrowed to outward ones (see [`Parser::ref_log`]).
    pub dynamic: bool,
    /// Where the body's references start in [`Parser::ref_log`] (after the parameters').
    pub body_mark: usize,
    /// Where the function's outward references start in [`Parser::ref_log`] once it is closed.
    pub refs_start: usize,
    /// Where its nested functions' outward references start in [`Parser::inner_log`].
    pub inner_start: usize,
}

pub(crate) struct Parser<'a> {
    pub lx: Lexer<'a>,
    /// Where the syntax tree goes.
    pub arena: &'a Arena,
    pub tok: Token<'a>,
    pub prev_end: u32,
    pub ctx: Ctx,
    pub scopes: Vec<Scope<'a>>,
    pub labels: Vec<Label<'a>>,
    pub breakable: u32,
    pub iteration: u32,
    pub private_scopes: Vec<PrivateScope<'a>>,
    pub fn_flags: Vec<FnFlags>,
    /// Offsets of direct `eval(` calls, in source order (an arrow function's parameters are
    /// parsed before it is known to be one, so their evals are found by position).
    pub direct_evals: Vec<u32>,
    /// Every name referenced or bound so far, with its offset, in source order: identifiers,
    /// the hidden names `this`, `new.target` and `super` use, and `#private` names. A closed
    /// function's entries are replaced by its outward references (with its offset), so an
    /// open function's entries are its references, and its nested functions' outward ones
    /// (the capture analysis's `Refs`, collected while parsing).
    pub ref_log: Vec<Logged<'a>>,
    /// The outward references of closed functions whose enclosing function is still open
    /// (entries as in [`Self::ref_log`]): an open function's captures.
    pub inner_log: Vec<Logged<'a>>,
    /// The captures of the function just closed, and a scratch list of names.
    pub names_scratch: Vec<&'a str>,
    pub names_out: Vec<&'a str>,
    /// Scratch for a lazy function's references.
    pub source_names: Vec<crate::bytecode::SourceName>,
    /// Scratch for closing a function's references: a probe table and per-name flags.
    pub ref_dedupe: Vec<u32>,
    pub ref_seen: Vec<u8>,
    /// Offset of the first `CoverInitializedName` (`{a = 1}`) not yet reinterpreted as a pattern.
    pub cover_init_error: Option<u32>,
    /// Offset of the first `yield` or `await` expression seen (for arrow parameter checks).
    pub yield_await_pos: Option<u32>,
    /// Offset of an `await` used as an identifier (for async arrow parameter checks).
    pub await_ident_pos: Option<u32>,
    pub has_top_level_await: bool,
    /// Arrow-only parenthesized parameter lists awaiting `=>`.
    pub arrow_cover: Option<expr::ArrowCover<'a>>,
    /// Start of an `async(...)` call that may become an async arrow.
    pub async_arrow_cover: Option<u32>,
    /// Array literals whose spread element is followed by a trailing comma.
    pub array_trailing_comma: Vec<u32>,
    /// The next `parse_assignment` may leave a cover-grammar error pending for its caller.
    pub defer_cover: bool,
    /// Parsing the body of `if`/loops/`with`/labels (not a statement list item).
    pub in_substatement: bool,
    /// Where the statement after the last label starts, and whether a loop ends the chain of
    /// labels there.
    pub label_chain: Option<(u32, bool)>,
    pub options: ParseOptions,
    /// Exported names (modules) for duplicate detection, and local names to check at the end.
    pub exported: BTreeSet<Name<'a>>,
    pub export_locals: Vec<(Name<'a>, u32)>,
    /// The function being parsed again for lazy compilation (its offset): it is kept whole.
    pub reparse_offset: Option<u32>,
    /// The start of the function expression whose parameters come next (see
    /// [`Parser::invoked`]).
    pub fn_expr: Option<u32>,
    /// The start of the call whose arguments come next when its callee is a function
    /// expression.
    pub eager_args: Option<u32>,
    /// The start of the argument being parsed of such a call: a function expression there is
    /// compiled with its caller (a UMD factory), not lazily.
    pub eager_fn: Option<u32>,
    /// Where the skip records of the function just closed's nested functions start in the
    /// arena's skip buffer.
    pub children_mark: usize,
    /// When parsing a function again: where its nested lazy functions' records are.
    pub skip: Vec<skip::Entry>,
    /// Scratch for a lazy function's extra reference names.
    pub extra_names: Vec<&'a str>,
    /// Reused for the bound names of one declaration at a time.
    pub name_scratch: Vec<(Name<'a>, Span)>,
    /// Reusable list buffers (see [`Parser::take_vec`]).
    pub pools: Pools<'a>,
    /// Closed scopes kept for reuse.
    pub spare_scopes: Vec<Scope<'a>>,
    /// The capture analysis for lazy functions (made on first use, its buffers reused).
    pub analysis: Option<crate::compiler::analysis::Analysis<'a>>,
    /// Buffers for [`Self::analysis`] from an earlier parse.
    pub spare_analysis: Option<crate::compiler::analysis::Parts>,
}

/// A buffer to keep for the next parse, unless one big parse grew it (a bundle's reference
/// log reaches megabytes): the next parse, usually a function's, would not need it, and keeping
/// it would hold the memory while the big parse's code compiles.
fn modest<T>(v: Vec<T>) -> Vec<T> {
    const KEEP_BYTES: usize = 64 * 1024;
    if v.capacity().saturating_mul(std::mem::size_of::<T>()) > KEEP_BYTES {
        Vec::new()
    } else {
        v
    }
}

impl Drop for Parser<'_> {
    /// Gives the parser's buffers back to the arena for the next parse.
    fn drop(&mut self) {
        let mut spare_scopes = std::mem::take(&mut self.spare_scopes);
        // Open scopes (a parse that failed) are kept too.
        spare_scopes.append(&mut self.scopes);
        let parts = Parts {
            scopes: std::mem::take(&mut self.scopes),
            labels: std::mem::take(&mut self.labels),
            private_scopes: std::mem::take(&mut self.private_scopes),
            fn_flags: std::mem::take(&mut self.fn_flags),
            direct_evals: std::mem::take(&mut self.direct_evals),
            ref_log: modest(std::mem::take(&mut self.ref_log)),
            inner_log: modest(std::mem::take(&mut self.inner_log)),
            names_scratch: modest(std::mem::take(&mut self.names_scratch)),
            names_out: modest(std::mem::take(&mut self.names_out)),
            source_names: modest(std::mem::take(&mut self.source_names)),
            ref_dedupe: modest(std::mem::take(&mut self.ref_dedupe)),
            ref_seen: modest(std::mem::take(&mut self.ref_seen)),
            array_trailing_comma: std::mem::take(&mut self.array_trailing_comma),
            export_locals: std::mem::take(&mut self.export_locals),
            skip: std::mem::take(&mut self.skip),
            name_scratch: std::mem::take(&mut self.name_scratch),
            pools: std::mem::take(&mut self.pools),
            spare_scopes,
            analysis: self
                .analysis
                .take()
                .map(crate::compiler::analysis::Analysis::into_parts)
                .or_else(|| self.spare_analysis.take()),
        };
        self.arena.spare().parser = Some(parts.relife());
    }
}

/// A list element type with a pool of reusable buffers in [`Pools`].
pub(crate) trait Pooled<'a>: Copy {
    fn pool<'p>(pools: &'p Pools<'a>) -> &'p std::cell::RefCell<Vec<Vec<Self>>>;
}

macro_rules! pools {
    ($($field:ident: $ty:ty),* $(,)?) => {
        /// Buffers for building the tree's lists: a list is built in a buffer, copied into the
        /// arena and the buffer reused, so parsing does not allocate per list.
        #[derive(Default)]
        pub(crate) struct Pools<'a> {
            $($field: std::cell::RefCell<Vec<Vec<$ty>>>,)*
        }

        impl<'a> Pools<'a> {
            /// The same buffers, emptied, for a parse with another lifetime.
            fn relife<'b>(self) -> Pools<'b> {
                Pools {
                    $($field: std::cell::RefCell::new(
                        self.$field
                            .into_inner()
                            .into_iter()
                            .map(crate::arena::recycle)
                            .collect(),
                    ),)*
                }
            }
        }
        $(impl<'a> Pooled<'a> for $ty {
            fn pool<'p>(pools: &'p Pools<'a>) -> &'p std::cell::RefCell<Vec<Vec<Self>>> {
                &pools.$field
            }
        })*
    };
}

pools! {
    exprs: crate::ast::Expr<'a>,
    args: crate::ast::ExprOrSpread<'a>,
    elems: Option<crate::ast::ExprOrSpread<'a>>,
    stmts: crate::ast::Stmt<'a>,
    decls: crate::ast::VarDecl<'a>,
    props: crate::ast::Prop<'a>,
    params: crate::ast::Param<'a>,
    pat_props: crate::ast::PatProp<'a>,
    pat_elems: Option<crate::ast::Pattern<'a>>,
    cases: crate::ast::SwitchCase<'a>,
    members: crate::ast::ClassMember<'a>,
    imports: crate::ast::ImportSpec<'a>,
    exports: crate::ast::ExportSpec<'a>,
    cooked: Option<crate::ast::Str16<'a>>,
    raw: crate::ast::Str16<'a>,
}

impl<'a> Parser<'a> {
    pub fn new(src: &'a str, arena: &'a Arena, options: ParseOptions) -> Result<Self, SyntaxError> {
        let mut lx = Lexer::new(src, arena, options.module);
        lx.skip_hashbang();
        let tok = lx.next_token()?;
        Ok(Self::new_with(lx, tok, options))
    }

    /// A parser whose lexer stands after `tok`.
    pub fn new_with(lx: Lexer<'a>, tok: Token<'a>, options: ParseOptions) -> Self {
        crate::stack::start();
        let ctx = Ctx {
            strict: options.module || options.strict,
            module: options.module,
            await_kw: options.module || options.is_async || options.top_level_await,
            yield_kw: options.generator,
            in_function: options.function_body,
            return_ok: options.function_body,
            new_target: options.allow_new_target || options.function_body,
            super_prop: options.allow_super_property,
            super_call: options.allow_super_call,
            class_field: options.in_class_field,
            ..Ctx::default()
        };
        let parts = lx
            .arena()
            .spare()
            .parser
            .take()
            .unwrap_or_default()
            .relife();
        let mut fn_flags = parts.fn_flags;
        fn_flags.push(FnFlags::default());
        Self {
            arena: lx.arena(),
            lx,
            tok,
            prev_end: 0,
            ctx,
            scopes: parts.scopes,
            labels: parts.labels,
            breakable: 0,
            iteration: 0,
            private_scopes: parts.private_scopes,
            fn_flags,
            direct_evals: parts.direct_evals,
            ref_log: parts.ref_log,
            inner_log: parts.inner_log,
            names_scratch: parts.names_scratch,
            names_out: parts.names_out,
            source_names: parts.source_names,
            ref_dedupe: parts.ref_dedupe,
            ref_seen: parts.ref_seen,
            cover_init_error: None,
            yield_await_pos: None,
            await_ident_pos: None,
            has_top_level_await: false,
            arrow_cover: None,
            async_arrow_cover: None,
            array_trailing_comma: parts.array_trailing_comma,
            defer_cover: false,
            in_substatement: false,
            label_chain: None,
            options,
            exported: BTreeSet::new(),
            export_locals: parts.export_locals,
            reparse_offset: None,
            fn_expr: None,
            eager_args: None,
            eager_fn: None,
            children_mark: 0,
            skip: parts.skip,
            extra_names: Vec::new(),
            name_scratch: parts.name_scratch,
            pools: parts.pools,
            spare_scopes: parts.spare_scopes,
            analysis: None,
            spare_analysis: parts.analysis,
        }
    }

    // ----- arena helpers -----

    /// Moves a node into the arena.
    pub fn alloc<T: Copy>(&self, value: T) -> &'a T {
        self.arena.alloc(value)
    }

    /// Moves a list into the arena; the list's buffer goes back to its pool.
    pub fn slice<T: Pooled<'a>>(&self, mut items: Vec<T>) -> &'a [T] {
        let out = self.arena.alloc_slice(&items);
        items.clear();
        let mut pool = T::pool(&self.pools).borrow_mut();
        if pool.len() < 32 {
            pool.push(items);
        }
        out
    }

    /// Returns a list buffer that did not go into the arena to its pool.
    pub fn give_back<T: Pooled<'a>>(&self, mut items: Vec<T>) {
        items.clear();
        let mut pool = T::pool(&self.pools).borrow_mut();
        if pool.len() < 32 {
            pool.push(items);
        }
    }

    /// An empty list, reusing a buffer from its pool (lists end up in the arena through
    /// [`Self::slice`], which returns the buffer).
    pub fn take_vec<T: Pooled<'a>>(&self) -> Vec<T> {
        T::pool(&self.pools).borrow_mut().pop().unwrap_or_default()
    }

    /// Called before a push to a list that grows with the source: ends the parse when the list
    /// is about to outgrow the memory left (lists move to the arena, which has the budget,
    /// only once complete).
    #[inline]
    pub fn grown<T>(&self, list: &Vec<T>) {
        if list.len() == list.capacity() && list.len() >= 1024 {
            self.arena.check_room(list.len() * 3 * size_of::<T>());
        }
    }

    /// A name for text that is not a slice of the source.
    pub fn name_str(&self, text: &str) -> Name<'a> {
        Name(self.arena.alloc_str(text))
    }

    // ----- token helpers -----

    pub fn advance(&mut self) -> Result<Token<'a>, SyntaxError> {
        let next = self.lx.next_token()?;
        self.prev_end = self.tok.span.end;
        Ok(std::mem::replace(&mut self.tok, next))
    }

    pub fn is(&self, p: Punct) -> bool {
        self.tok.is(p)
    }

    pub fn eat(&mut self, p: Punct) -> Result<bool, SyntaxError> {
        if self.is(p) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn expect(&mut self, p: Punct) -> Result<Token<'a>, SyntaxError> {
        if self.is(p) {
            self.advance()
        } else {
            self.unexpected()
        }
    }

    pub fn is_kw(&self, kw: &str) -> bool {
        self.tok.is_keyword(kw)
    }

    /// Identifier token with this name, escaped or not (for contextual keywords that must not
    /// be escaped, use [`Self::is_kw`]).
    pub fn is_name(&self, name: &str) -> bool {
        matches!(&self.tok.kind, TokenKind::Identifier { name: n, .. } if &**n == name)
    }

    pub fn eat_kw(&mut self, kw: &str) -> Result<bool, SyntaxError> {
        if self.is_kw(kw) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn expect_kw(&mut self, kw: &str) -> Result<(), SyntaxError> {
        if self.eat_kw(kw)? {
            Ok(())
        } else {
            self.unexpected()
        }
    }

    pub fn unexpected<T>(&self) -> Result<T, SyntaxError> {
        let what = match &self.tok.kind {
            TokenKind::Eof => "end of input".to_string(),
            TokenKind::Identifier { name, .. } => format!("identifier `{name}`"),
            TokenKind::Punct(p) => format!("{p:?}"),
            other => format!("{other:?}"),
        };
        Err(SyntaxError::new(
            format!("unexpected {what}"),
            self.tok.span.start,
        ))
    }

    #[allow(clippy::unused_self)] // A method for call-site symmetry with `unexpected`.
    pub fn error<T>(&self, msg: impl Into<String>, at: u32) -> Result<T, SyntaxError> {
        Err(SyntaxError::new(msg, at))
    }

    pub const fn start(&self) -> u32 {
        self.tok.span.start
    }

    pub const fn span_from(&self, start: u32) -> Span {
        Span::new(start, self.prev_end)
    }

    /// Automatic semicolon insertion.
    pub fn semicolon(&mut self) -> Result<(), SyntaxError> {
        if self.eat(Punct::Semicolon)? {
            return Ok(());
        }
        if self.is(Punct::RBrace)
            || matches!(self.tok.kind, TokenKind::Eof)
            || self.tok.newline_before
        {
            return Ok(());
        }
        self.unexpected()
    }

    /// Peeks at the token after the current one.
    pub fn peek(&self) -> Result<Token<'a>, SyntaxError> {
        let mut lx = self.lx.clone();
        lx.next_token()
    }

    pub const fn source(&self) -> &'a str {
        self.lx.source()
    }

    // ----- scope tracking for early errors -----

    pub fn push_scope(&mut self, kind: ScopeKind) {
        let mut scope = self.spare_scopes.pop().unwrap_or_default();
        scope.kind = Some(kind);
        self.scopes.push(scope);
    }

    pub fn pop_scope(&mut self) {
        if let Some(mut s) = self.scopes.pop()
            && self.spare_scopes.len() < 64
        {
            s.lexical.clear();
            s.vars.clear();
            s.params.clear();
            s.block_functions.clear();
            s.simple_catch = false;
            self.spare_scopes.push(s);
        }
    }

    fn redeclared<T>(&self, name: &str, at: u32) -> Result<T, SyntaxError> {
        self.error(format!("identifier `{name}` has already been declared"), at)
    }

    pub fn declare_lexical(&mut self, name: &Name<'a>, at: u32) -> Result<(), SyntaxError> {
        if &**name == "let" {
            return self.error("`let` cannot be a lexically bound name", at);
        }
        let Some(scope) = self.scopes.last_mut() else {
            return Ok(());
        };
        if scope.lexical.contains(name) || scope.vars.contains(name) || scope.params.contains(name)
        {
            return self.redeclared(name, at);
        }
        scope.lexical.insert(*name);
        Ok(())
    }

    /// Declares a function in a block (lexical; sloppy duplicates allowed per Annex B).
    pub fn declare_block_function(
        &mut self,
        name: &Name<'a>,
        at: u32,
        plain: bool,
    ) -> Result<(), SyntaxError> {
        let strict = self.ctx.strict;
        let Some(scope) = self.scopes.last_mut() else {
            return Ok(());
        };
        if !strict && plain && scope.block_functions.contains(name) {
            return Ok(());
        }
        if scope.lexical.contains(name) || scope.vars.contains(name) || scope.params.contains(name)
        {
            return self.redeclared(name, at);
        }
        scope.lexical.insert(*name);
        if !strict && plain {
            scope.block_functions.insert(*name);
        }
        Ok(())
    }

    pub fn declare_var(&mut self, name: &Name<'a>, at: u32) -> Result<(), SyntaxError> {
        let n = self.scopes.len();
        for i in (0..n).rev() {
            let scope = &self.scopes[i];
            let is_catch_simple = scope.kind == Some(ScopeKind::Catch) && scope.simple_catch;
            if scope.lexical.contains(name) && !is_catch_simple {
                return self.redeclared(name, at);
            }
            self.scopes[i].vars.insert(*name);
            if matches!(
                self.scopes[i].kind,
                Some(ScopeKind::Function | ScopeKind::Script | ScopeKind::Module)
            ) {
                break;
            }
        }
        Ok(())
    }

    /// Declares a function at the top of a function body or script (var-scoped).
    pub fn declare_top_function(&mut self, name: &Name<'a>, at: u32) -> Result<(), SyntaxError> {
        let Some(scope) = self.scopes.last_mut() else {
            return Ok(());
        };
        if scope.kind == Some(ScopeKind::Module) {
            return self.declare_lexical(name, at);
        }
        if scope.lexical.contains(name) {
            return self.redeclared(name, at);
        }
        scope.vars.insert(*name);
        Ok(())
    }

    // ----- identifiers -----

    pub fn is_reserved_word(&self, name: &str) -> bool {
        matches!(
            name,
            "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "debugger"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "function"
                | "if"
                | "import"
                | "in"
                | "instanceof"
                | "new"
                | "null"
                | "return"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "typeof"
                | "var"
                | "void"
                | "while"
                | "with"
                | "yield"
        ) || (self.ctx.strict && is_strict_reserved(name))
    }

    /// Validates an identifier reference or binding name in the current context.
    pub fn check_identifier(
        &mut self,
        name: &'a str,
        at: u32,
        binding: bool,
    ) -> Result<(), SyntaxError> {
        self.ref_log.push(Logged::new(at, name));
        match name {
            "yield" => {
                if self.ctx.yield_kw || self.ctx.strict {
                    return self.error("unexpected `yield`", at);
                }
            }
            "await" => {
                if self.ctx.await_kw || self.ctx.module || self.ctx.static_block {
                    return self.error("unexpected `await`", at);
                }
                self.await_ident_pos.get_or_insert(at);
            }
            "arguments" | "eval" if binding && self.ctx.strict => {
                return self.error(format!("cannot bind `{name}` in strict mode"), at);
            }
            "arguments" if !binding && self.ctx.class_field => {
                return self.error("`arguments` in class field initializer", at);
            }
            _ => {
                if self.is_reserved_word(name) {
                    return self.error(format!("unexpected reserved word `{name}`"), at);
                }
            }
        }
        if name == "arguments"
            && !binding
            && let Some(f) = self.fn_flags.last_mut()
        {
            f.uses_arguments = true;
        }
        Ok(())
    }

    /// Validates a label name (only `yield` / `await` restrictions apply).
    pub fn check_label(&self, name: &str, at: u32) -> Result<(), SyntaxError> {
        match name {
            "yield" if self.ctx.yield_kw || self.ctx.strict => self.error("unexpected `yield`", at),
            "await" if self.ctx.await_kw || self.ctx.module || self.ctx.static_block => {
                self.error("unexpected `await`", at)
            }
            "yield" | "await" => Ok(()),
            _ if self.is_reserved_word(name) => {
                self.error(format!("unexpected reserved word `{name}`"), at)
            }
            _ => Ok(()),
        }
    }

    /// Parses a `BindingIdentifier`.
    pub fn binding_identifier(&mut self) -> Result<(Name<'a>, Span), SyntaxError> {
        let TokenKind::Identifier { name, .. } = &self.tok.kind else {
            return self.unexpected();
        };
        let name: Name<'a> = *name;
        let span = self.tok.span;
        self.check_identifier(name.0, span.start, true)?;
        self.advance()?;
        Ok((name, span))
    }

    // ----- program -----

    pub fn parse_program(&mut self) -> Result<Program<'a>, SyntaxError> {
        let module = self.options.module;
        self.push_scope(if module {
            ScopeKind::Module
        } else {
            ScopeKind::Script
        });
        let mut body = self.take_vec();
        if !module {
            self.parse_directives(&mut body)?;
        }
        while !matches!(self.tok.kind, TokenKind::Eof) {
            let item = if module {
                self.parse_module_item()?
            } else {
                self.parse_statement_list_item()?
            };
            self.grown(&body);
            body.push(item);
        }
        if module {
            for (name, at) in std::mem::take(&mut self.export_locals) {
                let scope = &self.scopes[0];
                if !scope.lexical.contains(&name) && !scope.vars.contains(&name) {
                    return self.error(format!("export of undeclared `{name}`"), at);
                }
            }
        }
        self.check_private_references_top()?;
        let parsed = self.program_parsed();
        self.pop_scope();
        Ok(Program {
            body: self.slice(body),
            module,
            strict: self.ctx.strict,
            has_top_level_await: self.has_top_level_await,
            span: Span::new(0, u32::try_from(self.source().len()).unwrap_or(u32::MAX)),
            parsed,
        })
    }

    /// The script's captures (its functions' outward references), unless it has `eval` or
    /// `with`.
    fn program_parsed(&mut self) -> Option<&'a crate::ast::ParsedRefs<'a>> {
        let top = self.fn_flags.last().copied().unwrap_or_default();
        let all = FnFlags {
            inner_start: 0,
            dynamic: true,
            ..FnFlags::default()
        };
        self.close_inner(&all, false, 0);
        if top.dynamic || top.has_direct_eval {
            return None;
        }
        let inner = self.arena.alloc_slice(&self.names_scratch);
        Some(self.alloc(crate::ast::ParsedRefs {
            outward: &[],
            inner,
        }))
    }

    fn check_private_references_top(&self) -> Result<(), SyntaxError> {
        if let Some(scope) = self.private_scopes.last()
            && self.private_scopes.len() == 1
            && self.options.private_names_visible
        {
            for (name, at) in &scope.referenced {
                if !scope.declared.contains_key(name) {
                    return self.error(format!("undeclared private name #{name}"), *at);
                }
            }
        }
        Ok(())
    }

    /// Parses a directive prologue, switching to strict mode on `"use strict"`.
    /// Returns whether `"use strict"` was found.
    pub fn parse_directives(&mut self, body: &mut Vec<Stmt<'a>>) -> Result<bool, SyntaxError> {
        let mut found_strict = false;
        let mut octal_before: Option<u32> = None;
        while let TokenKind::String { octal_escape, .. } = &self.tok.kind {
            let octal_escape = *octal_escape;
            let raw_span = self.tok.span;
            let raw = &self.source()[raw_span.start as usize + 1..raw_span.end as usize - 1];
            let is_use_strict = raw == "use strict";
            // A directive is an expression statement consisting solely of a string literal.
            let next = self.peek()?;
            let ends = next.is(Punct::Semicolon)
                || next.is(Punct::RBrace)
                || matches!(next.kind, TokenKind::Eof)
                || (next.newline_before && !starts_expression_continuation(&next));
            if !ends {
                break;
            }
            if is_use_strict {
                found_strict = true;
                self.ctx.strict = true;
                if let Some(at) = octal_before.or(octal_escape) {
                    return self.error("octal escape before \"use strict\"", at);
                }
            } else if let Some(at) = octal_escape {
                if self.ctx.strict {
                    return self.error("octal escape in strict mode", at);
                }
                octal_before.get_or_insert(at);
            }
            let stmt = self.parse_statement()?;
            self.grown(body);
            body.push(stmt);
        }
        Ok(found_strict)
    }
}

/// Words reserved only in strict mode.
#[must_use]
pub fn is_strict_reserved(name: &str) -> bool {
    matches!(
        name,
        "implements"
            | "interface"
            | "let"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "static"
            | "yield"
    )
}

/// Whether a token on a new line would continue the previous expression statement
/// (so the previous string literal is not a complete directive).
fn starts_expression_continuation(t: &Token<'_>) -> bool {
    match &t.kind {
        TokenKind::Punct(p) => !matches!(
            p,
            Punct::LBrace | Punct::Bang | Punct::Tilde | Punct::PlusPlus | Punct::MinusMinus
        ),
        TokenKind::Template(_) => true,
        TokenKind::Identifier { name, .. } => name == "in" || name == "instanceof",
        _ => false,
    }
}

/// An entry of the reference logs ([`Parser::ref_log`]): a name and the offset it was
/// logged at, in sixteen bytes (a `(u32, &str)` takes 24; mermaid's prelude parse logs some
/// 130 000 at once).
#[derive(Clone, Copy)]
pub struct Logged<'a> {
    ptr: std::ptr::NonNull<u8>,
    len: u32,
    /// The offset.
    pub at: u32,
    life: std::marker::PhantomData<&'a str>,
}

impl<'a> Logged<'a> {
    /// `name`, logged at `at`.
    #[inline]
    #[must_use]
    pub fn new(at: u32, name: &'a str) -> Self {
        // Names are slices of a source (offsets are `u32`s), static names or short decoded
        // text, so their length fits.
        debug_assert!(u32::try_from(name.len()).is_ok());
        Self {
            ptr: std::ptr::NonNull::from(name.as_bytes()).cast(),
            len: u32::try_from(name.len()).unwrap_or(0),
            at,
            life: std::marker::PhantomData,
        }
    }

    /// The name.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'a str {
        // SAFETY: `ptr` and `len` are those of a `&'a str` (`len` is never truncated: when it
        // would be, it is 0), so this is that string again.
        unsafe {
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(
                self.ptr.as_ptr(),
                self.len as usize,
            ))
        }
    }
}

#[cfg(test)]
mod tests;
