//! The words of a program for what could not be called, constructed, iterated or taken apart:
//! `o.b` in `o.b is not a function`, as Node and browsers have it.
//!
//! Nothing is kept for this beforehand. When the error is thrown, the instruction that failed
//! tells its place in the source; the function there is parsed once more, and the expression
//! found at that place is written out in V8's way. What this costs is bounded for a runtime
//! ([`BUDGET`]): after that, and wherever the expression is not found, the
//! message has the value in its place.

use crate::ast::{AssignOp, BinaryOp};
use crate::ast::{
    Block, Class, ExportDecl, Expr, ExprOrSpread, ForHead, ForInit, Function, LazyFunction,
    LogicalOp, MemberProp, PatProp, Pattern, Program, Prop, PropKey, Stmt, UnaryOp, VarDecl,
};
use std::sync::Arc;

use crate::bytecode::{FunctionCode, Instr, UnOp};
use crate::compiler::places;
use crate::lexer::Span;
use crate::parser::{LazyHeader, ParseOptions};
use crate::runtime::Runtime;
use crate::runtime::refusals::LONGEST;
use crate::value::{JsResult, Value};

/// How much source is parsed again for the messages of one runtime.
const BUDGET: usize = 64 * 1024 * 1024;

/// What V8 has for an expression it does not write out.
const VALUE: &str = "(intermediate value)";

/// How many messages are kept for the next failure at the same place.
const KEPT: usize = 32;

/// What a message depends on besides its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Failure {
    /// Its place in the source.
    place: u32,
    failed: Failed,
    /// `undefined` or `null`, for the failures that name it.
    nothing: &'static str,
    /// The value is `undefined` or `null`.
    is_nothing: bool,
    is_async: bool,
}

/// The message of a failure: programs that try what may fail do it again and again.
#[derive(Debug)]
pub struct Worded {
    source: Arc<str>,
    failure: Failure,
    message: Option<String>,
}

/// What failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failed {
    Call,
    Construct,
    Iterate,
    Destructure,
}

/// The expression that failed.
#[derive(Clone, Copy)]
enum Found<'a> {
    /// What is called or constructed.
    Callee(&'a Expr<'a>),
    /// What a loop, an array literal or a declaration iterates.
    Iterated(&'a Expr<'a>),
    /// What is spread as the last arguments of a call.
    Arguments(&'a Expr<'a>),
    /// The value of a pattern that iterates it.
    Elements,
    /// An object pattern and its value.
    Properties(&'a [PatProp<'a>], Origin<'a>),
}

/// Where the value of a pattern is from.
#[derive(Clone, Copy)]
enum Origin<'a> {
    /// The value written after it in a declaration (`true`) or an assignment.
    Value(&'a Expr<'a>, bool),
    /// A parameter, a caught value, what a loop is at.
    Given,
    /// A pattern around it.
    Pattern,
}

/// What a search came to.
enum Outcome {
    Message(Option<String>),
    /// The place is in this function, whose body was not kept.
    Inside(LazyHeader),
}

impl Runtime {
    /// The error of a call of `v`.
    #[cold]
    pub(crate) fn throw_not_callable<T>(&mut self, v: &Value) -> JsResult<T> {
        let message = self
            .written(Failed::Call, v)
            .unwrap_or_else(|| format!("{} is not a function", self.kind_and_value(v)));
        self.type_error(&message)
    }

    /// The error of `new` with `v`.
    #[cold]
    pub(crate) fn throw_not_constructor<T>(&mut self, v: &Value) -> JsResult<T> {
        let message = self
            .written(Failed::Construct, v)
            .unwrap_or_else(|| format!("{} is not a constructor", self.value_text(v)));
        self.type_error(&message)
    }

    /// The error of iterating `v`.
    #[cold]
    pub(crate) fn throw_not_iterable<T>(&mut self, v: &Value) -> JsResult<T> {
        let message = self.written(Failed::Iterate, v).unwrap_or_else(|| {
            format!(
                "{} is not iterable (cannot read property Symbol(Symbol.iterator))",
                self.kind_and_value(v)
            )
        });
        self.type_error(&message)
    }

    /// The error of taking the properties of `v`, which is `undefined` or `null`.
    #[cold]
    pub(crate) fn throw_not_destructurable<T>(&mut self, v: &Value) -> JsResult<T> {
        let message = self.written(Failed::Destructure, v).unwrap_or_else(|| {
            let (text, nothing) = (self.kind_and_value(v), nothing_text(v));
            format!("Cannot destructure '{text}' as it is {nothing}.")
        });
        self.type_error(&message)
    }

    /// The error of a promise that is made with `v`.
    #[cold]
    pub(crate) fn throw_not_resolving<T>(&mut self, v: &Value) -> JsResult<T> {
        let value = self.value_text(v);
        self.type_error(&format!("Promise resolver {value} is not a function"))
    }

    /// The error of sorting with `v`.
    #[cold]
    pub(crate) fn throw_not_comparing<T>(&mut self, v: &Value) -> JsResult<T> {
        let value = self.value_text(v);
        self.type_error(&format!(
            "The comparison function must be either a function or undefined: {value}"
        ))
    }

    /// The error of `Reflect.apply` with `v`.
    #[cold]
    pub(crate) fn throw_not_applicable<T>(&mut self, v: &Value) -> JsResult<T> {
        let (value, kind) = (self.value_text(v), self.type_of(v));
        self.type_error(&format!(
            "Function.prototype.apply was called on {value}, which is {} {kind} and not a function",
            if matches!(kind, "undefined" | "object") {
                "an"
            } else {
                "a"
            }
        ))
    }

    /// The kind of `v` and, for what is short, the value: `number 5`.
    fn kind_and_value(&mut self, v: &Value) -> String {
        let kind = self.type_of(v);
        match v {
            Value::Null => "object null".to_string(),
            Value::Bool(_) | Value::Number(_) => format!("{kind} {}", self.display_value(v)),
            Value::String(text) => {
                let text = self.start_of(*text);
                format!("{kind} \"{text}\"")
            }
            _ => kind.to_string(),
        }
    }

    /// The message for `v`, if the running function's instruction is what failed with it (and
    /// no function of the engine that it called), and the place in the source is found.
    fn written(&mut self, failed: Failed, v: &Value) -> Option<String> {
        let frame = self.frames.last()?;
        let code = frame.code.clone();
        let (end, base) = (frame.pc, frame.base);
        let mut at = 0;
        let instr = loop {
            let (instr, next) = crate::bytecode::decode(code.code(), at)?;
            if next >= end {
                break (next == end).then_some(instr)?;
            }
            at = next;
        };
        let register = match (failed, instr) {
            (
                Failed::Call,
                Instr::Call { callee, .. }
                | Instr::CallSpread { callee, .. }
                | Instr::CallEval { callee, .. }
                | Instr::CallEvalSpread { callee, .. },
            )
            | (Failed::Construct, Instr::New { callee, .. } | Instr::NewSpread { callee, .. }) => {
                callee
            }
            (Failed::Iterate, Instr::GetIterator { obj, .. }) => obj,
            (Failed::Iterate, Instr::ArraySpread { src, .. })
            | (
                Failed::Destructure,
                Instr::Un {
                    op: UnOp::ToObject,
                    src,
                    ..
                },
            ) => src,
            _ => return None,
        };
        let held = self.stack.get(base + register as usize)?.get();
        if !self.heap.same_value(&held, v) {
            return None;
        }
        let is_async = matches!(instr, Instr::GetIterator { is_async: true, .. });
        let source = code.source()?.clone();
        let place = code
            .positions()?
            .at(u32::try_from(end.saturating_sub(1)).ok()?)?;
        let failure = Failure {
            place,
            failed,
            nothing: nothing_text(v),
            is_nothing: v.is_nullish(),
            is_async,
        };
        let kept = self.traces.worded.iter();
        if let Some(kept) = kept
            .rev()
            .find(|kept| kept.failure == failure && Arc::ptr_eq(&kept.source, &source))
        {
            return kept.message.clone();
        }
        let message = self.word(&code, &source, failure);
        if self.traces.worded.len() >= KEPT {
            self.traces.worded.pop_front();
        }
        self.traces.worded.push_back(Worded {
            source,
            failure,
            message: message.clone(),
        });
        message
    }

    /// The message of a failure in `code`, if its place in the source is found.
    fn word(&mut self, code: &FunctionCode, source: &str, failure: Failure) -> Option<String> {
        let search = Search { source, failure };
        // A function that was compiled when it was called is parsed from its own start.
        let header = code
            .placeholder()
            .and_then(|code| code.lazy.as_ref().map(|lazy| (code, lazy)))
            .filter(|(_, lazy)| lazy.cached.is_none())
            .map(|(code, lazy)| LazyHeader {
                name: None,
                kind: code.kind,
                is_async: code.is_async,
                is_generator: code.is_generator,
                span: Span::new(code.span.0, code.span.1),
                offset: lazy.offset,
                ctx: lazy.ctx,
                outer_static_block: lazy.outer_static_block,
            });
        if header.is_none() {
            // One that was compiled with its script, or came from a code cache, is too, if it
            // can be. (A script can be large, and what it tries can fail in many places.)
            let arena = self.take_arena();
            let guess = LazyHeader::of_place(source, &arena, code);
            self.put_arena(arena);
            if let Some(message) = guess.and_then(|guess| self.search_from(&search, Some(guess))) {
                return Some(message);
            }
        }
        self.search_from(&search, header)
    }

    /// Searches from the function `header` is of, or the start of the script, inwards.
    fn search_from(
        &mut self,
        search: &Search<'_>,
        mut header: Option<LazyHeader>,
    ) -> Option<String> {
        loop {
            let outcome = match &header {
                Some(header) => self.search_function(search, header)?,
                None => self.search_script(search)?,
            };
            match outcome {
                Outcome::Message(message) => return message,
                Outcome::Inside(inner) => {
                    // Always further in.
                    if header.is_some_and(|outer| inner.offset <= outer.offset) {
                        return None;
                    }
                    header = Some(inner);
                }
            }
        }
    }

    /// Takes the parsing of `bytes` of source from what is left for messages.
    const fn spend(&mut self, bytes: usize) -> Option<()> {
        let spent = self.traces.parsed_again.saturating_add(bytes);
        if spent > BUDGET {
            return None;
        }
        self.traces.parsed_again = spent;
        Some(())
    }

    fn search_function(&mut self, search: &Search<'_>, header: &LazyHeader) -> Option<Outcome> {
        // (Offsets from a code cache may be damaged.)
        let (from, to) = (header.span.start, header.span.end);
        let is_whole = |at: u32| search.source.is_char_boundary(at as usize);
        if !is_whole(header.offset) || !is_whole(from) || !is_whole(to) {
            return None;
        }
        self.spend(to.saturating_sub(from) as usize)?;
        let arena = self.take_arena();
        let outcome = crate::parser::reparse_function(search.source, &arena, header)
            .ok()
            .map(|function| {
                let mut walk = Walk::new(search);
                walk.body_of(arena.alloc(function));
                search.outcome(&walk)
            });
        self.put_arena(arena);
        outcome
    }

    /// Nothing says whether the source is a script, the body of a function or a module.
    fn search_script(&mut self, search: &Search<'_>) -> Option<Outcome> {
        let script = ParseOptions {
            allow_new_target: true,
            allow_super_property: true,
            allow_super_call: true,
            top_level_await: true,
            lazy: true,
            ..ParseOptions::default()
        };
        let module = ParseOptions {
            module: true,
            ..script
        };
        for way in 0..3 {
            self.spend(search.source.len())?;
            let arena = self.take_arena();
            let outcome = if way == 1 {
                crate::parser::parse_function_body(search.source, &arena, &[]).map(|function| {
                    let mut walk = Walk::new(search);
                    walk.body_of(arena.alloc(function));
                    search.outcome(&walk)
                })
            } else {
                let options = if way == 0 { script } else { module };
                crate::parser::parse(search.source, &arena, options).map(
                    |Program { body, .. }| {
                        let mut walk = Walk::new(search);
                        walk.statements(body);
                        search.outcome(&walk)
                    },
                )
            };
            self.put_arena(arena);
            if let Ok(outcome) = outcome {
                return Some(outcome);
            }
        }
        None
    }
}

const fn nothing_text(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        _ => "undefined",
    }
}

/// What is looked for.
struct Search<'s> {
    source: &'s str,
    failure: Failure,
}

impl Search<'_> {
    fn outcome(&self, walk: &Walk<'_, '_>) -> Outcome {
        if let Some(found) = walk.found {
            return Outcome::Message(self.message(found));
        }
        walk.inside.map_or(Outcome::Message(None), |lazy| {
            Outcome::Inside(LazyHeader {
                name: None,
                kind: lazy.kind,
                is_async: lazy.is_async,
                is_generator: lazy.is_generator,
                span: lazy.span,
                offset: lazy.offset,
                ctx: lazy.ctx,
                outer_static_block: lazy.outer_static_block,
            })
        })
    }

    /// The message, unless one with the value itself is right.
    fn message(&self, found: Found<'_>) -> Option<String> {
        let nothing = self.failure.nothing;
        Some(match found {
            Found::Callee(callee) => {
                let what = if self.failure.failed == Failed::Call {
                    "a function"
                } else {
                    "a constructor"
                };
                format!("{} is not {what}", written(callee)?)
            }
            Found::Iterated(value) if self.failure.is_async => {
                format!("{} is not async iterable", written(value)?)
            }
            Found::Iterated(value) => match value.unparen() {
                Expr::Call { callee, .. } | Expr::New { callee, .. } => format!(
                    "{} is not a function or its return value is not iterable",
                    written(callee)?
                ),
                value => format!("{} is not iterable", written(value)?),
            },
            Found::Arguments(value) if self.failure.is_nothing => format!(
                "{} is not iterable (cannot read property {nothing})",
                written(value)?
            ),
            Found::Arguments(_) => {
                "Spread syntax requires ...iterable[Symbol.iterator] to be a function".to_string()
            }
            Found::Elements => return None,
            Found::Properties(props, origin) => {
                let first = props.first().and_then(|prop| {
                    let mut name = Text(String::new());
                    match prop.key {
                        PropKey::Name(units) => name.units(units)?,
                        PropKey::Number(number) => name.number(number)?,
                        _ => return None,
                    }
                    let is_direct = !matches!(prop.value, Pattern::Assign(..) | Pattern::Expr(_));
                    Some((name.0, is_direct))
                });
                match (first, origin) {
                    (Some((name, is_direct)), _)
                        if !is_direct || matches!(origin, Origin::Pattern) =>
                    {
                        format!("Cannot read properties of {nothing} (reading '{name}')")
                    }
                    (Some((name, _)), Origin::Value(value, _)) => format!(
                        "Cannot destructure property '{name}' of '{}' as it is {nothing}.",
                        written(value)?
                    ),
                    (Some((name, _)), _) => {
                        let kind = if nothing == "null" { "object " } else { "" };
                        format!(
                            "Cannot destructure property '{name}' of '{kind}{nothing}' as it is {nothing}."
                        )
                    }
                    (None, Origin::Value(value, _)) => format!(
                        "Cannot destructure '{}' as it is {nothing}.",
                        written(value)?
                    ),
                    (None, _) => return None,
                }
            }
        })
    }
}

/// Goes through the source to the expression that failed.
struct Walk<'w, 'a> {
    search: &'w Search<'w>,
    found: Option<Found<'a>>,
    /// The function without its body that the place is in.
    inside: Option<&'a LazyFunction<'a>>,
}

impl<'w, 'a> Walk<'w, 'a> {
    const fn new(search: &'w Search<'w>) -> Self {
        Self {
            search,
            found: None,
            inside: None,
        }
    }

    /// Whether it goes on, and into `span`.
    fn enters(&self, span: Span) -> bool {
        self.found.is_none()
            && span.start <= self.search.failure.place
            && self.search.failure.place <= span.end
            && crate::stack::check(0).is_ok()
    }

    fn is_at(&self, failed: Failed, place: u32) -> bool {
        self.found.is_none()
            && self.search.failure.failed == failed
            && self.search.failure.place == place
    }

    fn body_of(&mut self, function: &'a Function<'a>) {
        for param in function.params {
            self.pattern(&param.pattern, Origin::Given);
        }
        self.statements(function.body);
    }

    fn function(&mut self, function: &'a Function<'a>) {
        match function.lazy {
            Some(lazy) => {
                if self.enters(lazy.span) {
                    self.inside = Some(lazy);
                }
            }
            None => self.body_of(function),
        }
    }

    fn statements(&mut self, body: &'a [Stmt<'a>]) {
        for statement in body {
            self.statement(statement);
        }
    }

    fn block(&mut self, block: &'a Block<'a>) {
        if self.enters(block.span) {
            self.statements(block.body);
        }
    }

    fn declarations(&mut self, declarations: &'a [VarDecl<'a>]) {
        for VarDecl { target, init, .. } in declarations {
            match init {
                Some(init) => self.value_of(target, init, true),
                None => self.pattern(target, Origin::Given),
            }
        }
    }

    /// `value` and the pattern that takes it.
    fn value_of(&mut self, target: &'a Pattern<'a>, value: &'a Expr<'a>, declares: bool) {
        self.expression(value);
        self.pattern(target, Origin::Value(value, declares));
    }

    #[allow(clippy::too_many_lines)] // One arm for each kind of statement.
    fn statement(&mut self, statement: &'a Stmt<'a>) {
        match statement {
            Stmt::Expr(e, span) | Stmt::Throw(e, span) | Stmt::Return(Some(e), span) => {
                if self.enters(*span) {
                    self.expression(e);
                }
            }
            Stmt::Var { decls, span, .. } => {
                if self.enters(*span) {
                    self.declarations(decls);
                }
            }
            Stmt::Function(function) => self.function(function),
            Stmt::Class(class) => self.class(class),
            Stmt::If {
                test,
                cons,
                alt,
                span,
            } => {
                if self.enters(*span) {
                    self.expression(test);
                    self.statement(cons);
                    if let Some(alt) = alt {
                        self.statement(alt);
                    }
                }
            }
            Stmt::Block(block) => self.block(block),
            Stmt::For {
                init,
                test,
                update,
                body,
                span,
            } => {
                if self.enters(*span) {
                    match init {
                        Some(ForInit::Var(_, declarations)) => self.declarations(declarations),
                        Some(ForInit::Expr(e)) => self.expression(e),
                        None => {}
                    }
                    for e in [test, update].into_iter().flatten() {
                        self.expression(e);
                    }
                    self.statement(body);
                }
            }
            Stmt::ForIn {
                left,
                right,
                body,
                span,
            } => {
                if self.enters(*span) {
                    self.head(left);
                    self.expression(right);
                    self.statement(body);
                }
            }
            Stmt::ForOf {
                left,
                right,
                body,
                span,
                ..
            } => {
                if self.enters(*span) {
                    self.iterated(right);
                    self.head(left);
                    self.expression(right);
                    self.statement(body);
                }
            }
            Stmt::While { test, body, span } | Stmt::DoWhile { body, test, span } => {
                if self.enters(*span) {
                    self.expression(test);
                    self.statement(body);
                }
            }
            Stmt::Try {
                block,
                param,
                handler,
                finalizer,
                span,
            } => {
                if self.enters(*span) {
                    self.block(block);
                    if let Some(param) = param {
                        self.pattern(param, Origin::Given);
                    }
                    for block in [handler, finalizer].into_iter().flatten() {
                        self.block(block);
                    }
                }
            }
            Stmt::Switch { disc, cases, span } => {
                if self.enters(*span) {
                    self.expression(disc);
                    for case in *cases {
                        if let Some(test) = &case.test {
                            self.expression(test);
                        }
                        self.statements(case.body);
                    }
                }
            }
            Stmt::Labeled { body, span, .. } => {
                if self.enters(*span) {
                    self.statement(body);
                }
            }
            Stmt::With { object, body, span } => {
                if self.enters(*span) {
                    self.expression(object);
                    self.statement(body);
                }
            }
            Stmt::Export(ExportDecl::Decl(s) | ExportDecl::DefaultDecl(s)) => self.statement(s),
            Stmt::Export(ExportDecl::DefaultExpr(e)) => self.expression(e),
            Stmt::Return(None, _)
            | Stmt::Break(..)
            | Stmt::Continue(..)
            | Stmt::Empty(_)
            | Stmt::Debugger(_)
            | Stmt::Import(_)
            | Stmt::Export(_) => {}
        }
    }

    fn head(&mut self, head: &'a ForHead<'a>) {
        match head {
            ForHead::Var(_, target, init) => {
                if let Some(init) = init {
                    self.expression(init);
                }
                self.pattern(target, Origin::Given);
            }
            ForHead::Target(target) => self.pattern(target, Origin::Given),
        }
    }

    fn iterated(&mut self, value: &'a Expr<'a>) {
        if self.is_at(Failed::Iterate, places::value(self.search.source, value)) {
            self.found = Some(Found::Iterated(value));
        }
    }

    fn pattern(&mut self, pattern: &'a Pattern<'a>, origin: Origin<'a>) {
        if self.found.is_some() || crate::stack::check(0).is_err() {
            return;
        }
        match pattern {
            Pattern::Ident(..) => {}
            Pattern::Object { props, rest, span } => {
                let place = places::object_pattern(self.search.source, props, *rest, *span);
                if self.is_at(Failed::Destructure, place) {
                    self.found = Some(Found::Properties(props, origin));
                    return;
                }
                for prop in *props {
                    self.key(&prop.key);
                    self.pattern(&prop.value, Origin::Pattern);
                }
                if let Some(rest) = rest {
                    self.pattern(rest, Origin::Pattern);
                }
            }
            Pattern::Array { elems, rest, span } => {
                let place = match origin {
                    Origin::Value(value, declares) => {
                        places::array_value(self.search.source, pattern, value, declares)
                    }
                    _ => span.start,
                };
                if self.is_at(Failed::Iterate, place) {
                    self.found = Some(match origin {
                        // (V8 writes out these.)
                        Origin::Value(value, true)
                            if !matches!(
                                value,
                                Expr::Paren(..)
                                    | Expr::Member { .. }
                                    | Expr::Call { .. }
                                    | Expr::Binary(..)
                                    | Expr::OptionalChain(..)
                            ) =>
                        {
                            Found::Iterated(value)
                        }
                        _ => Found::Elements,
                    });
                    return;
                }
                for element in elems.iter().flatten().chain(*rest) {
                    self.pattern(element, Origin::Pattern);
                }
            }
            Pattern::Assign(target, default) => {
                self.expression(default);
                self.pattern(target, origin);
            }
            Pattern::Expr(target) => self.expression(target),
        }
    }

    fn key(&mut self, key: &'a PropKey<'a>) {
        if let PropKey::Computed(e) = key {
            self.expression(e);
        }
    }

    fn class(&mut self, class: &'a Class<'a>) {
        if !self.enters(class.span) {
            return;
        }
        if let Some(parent) = class.super_class {
            self.expression(parent);
        }
        if let Some(constructor) = class.constructor {
            self.function(constructor);
        }
        for member in class.members {
            self.key(&member.key);
            if let Some(value) = member.value {
                self.function(value);
            }
        }
    }

    /// The arguments of the call at `call`.
    fn arguments(&mut self, arguments: &'a [ExprOrSpread<'a>], call: u32) {
        if let Some(last) = arguments.last()
            && places::spreads_last(arguments)
            && self.is_at(Failed::Iterate, call)
        {
            self.found = Some(Found::Arguments(&last.expr));
        }
        for argument in arguments {
            self.expression(&argument.expr);
        }
    }

    #[allow(clippy::too_many_lines)] // One arm for each kind of expression.
    fn expression(&mut self, e: &'a Expr<'a>) {
        if !self.enters(e.span()) {
            return;
        }
        match e {
            Expr::Call { callee, args, .. } => {
                let place = places::call(self.search.source, callee);
                if self.is_at(Failed::Call, place) {
                    self.found = Some(Found::Callee(callee));
                }
                self.expression(callee);
                self.arguments(args, place);
            }
            Expr::New { callee, args, span } => {
                if self.is_at(Failed::Construct, span.start) {
                    self.found = Some(Found::Callee(callee));
                }
                self.expression(callee);
                self.arguments(args, span.start);
            }
            Expr::TaggedTemplate { tag, exprs, .. } => {
                if self.is_at(Failed::Call, places::after(self.search.source, tag)) {
                    self.found = Some(Found::Callee(tag));
                }
                self.expression(tag);
                self.expressions(exprs);
            }
            Expr::SuperCall(args, span) => self.arguments(args, span.start),
            Expr::Template { exprs, .. } => self.expressions(exprs),
            Expr::Seq(all, _) => self.expressions(all),
            Expr::Array(items, _) => {
                for ExprOrSpread { expr, spread } in items.iter().flatten() {
                    if *spread {
                        self.iterated(expr);
                    }
                    self.expression(expr);
                }
            }
            Expr::Object(props, _) => {
                for prop in *props {
                    match prop {
                        Prop::KeyValue(key, value) => {
                            self.key(key);
                            self.expression(value);
                        }
                        Prop::Method(key, function) => {
                            self.key(key);
                            self.function(function);
                        }
                        Prop::Spread(value) | Prop::Proto(value) => self.expression(value),
                    }
                }
            }
            Expr::Function(function) | Expr::Arrow(function) => self.function(function),
            Expr::Class(class) => self.class(class),
            Expr::Unary(_, e, _)
            | Expr::Update { target: e, .. }
            | Expr::OptionalChain(e, _)
            | Expr::Paren(e, _)
            | Expr::Await(e, _)
            | Expr::PrivateIn(_, e, _)
            | Expr::Yield { arg: Some(e), .. }
            | Expr::SuperMember(MemberProp::Computed(e), _) => self.expression(e),
            Expr::Binary(_, a, b, _) | Expr::Logical(_, a, b, _) => {
                self.expression(a);
                self.expression(b);
            }
            Expr::Assign { target, value, .. } => self.value_of(target, value, false),
            Expr::Cond(test, yes, no, _) => {
                self.expression(test);
                self.expression(yes);
                self.expression(no);
            }
            Expr::Member { object, prop, .. } => {
                self.expression(object);
                if let MemberProp::Computed(key) = prop {
                    self.expression(key);
                }
            }
            Expr::ImportCall(name, options, _) => {
                self.expression(name);
                if let Some(options) = options {
                    self.expression(options);
                }
            }
            Expr::Ident(..)
            | Expr::This(_)
            | Expr::Null(_)
            | Expr::Bool(..)
            | Expr::Number(..)
            | Expr::BigInt(..)
            | Expr::String(..)
            | Expr::RegExp { .. }
            | Expr::SuperMember(..)
            | Expr::Yield { arg: None, .. }
            | Expr::NewTarget(_)
            | Expr::ImportMeta(_) => {}
        }
    }

    fn expressions(&mut self, all: &'a [Expr<'a>]) {
        for e in all {
            self.expression(e);
        }
    }
}

/// `e` as V8 writes it in a message; `None` if that is too long.
fn written(e: &Expr<'_>) -> Option<String> {
    let mut text = Text(String::new());
    text.expression(e)?;
    Some(text.0)
}

/// A value known from the source.
enum Known {
    Number(f64),
    Bool(bool),
    Text(Vec<u16>),
}

fn known(e: &Expr<'_>) -> Option<Known> {
    crate::stack::check(0).ok()?;
    Some(match e {
        Expr::Paren(e, _) => known(e)?,
        Expr::Number(n, _) => Known::Number(*n),
        Expr::Bool(b, _) => Known::Bool(*b),
        Expr::String(units, _) if units.len() <= LONGEST => Known::Text(units.to_vec()),
        Expr::Unary(op, e, _) => match (op, known(e)?) {
            (UnaryOp::Minus, Known::Number(n)) => Known::Number(-n),
            (UnaryOp::Plus, Known::Number(n)) => Known::Number(n),
            (UnaryOp::Not, Known::Bool(b)) => Known::Bool(!b),
            (UnaryOp::Not, Known::Number(n)) => Known::Bool(n == 0.0 || n.is_nan()),
            _ => return None,
        },
        Expr::Binary(op, a, b, _) => match (op, known(a)?, known(b)?) {
            (BinaryOp::Add, Known::Text(mut a), Known::Text(b)) => {
                a.extend(b);
                Known::Text(a)
            }
            (op, Known::Number(a), Known::Number(b)) => Known::Number(match op {
                BinaryOp::Add => a + b,
                BinaryOp::Sub => a - b,
                BinaryOp::Mul => a * b,
                BinaryOp::Div => a / b,
                BinaryOp::Mod => a % b,
                _ => return None,
            }),
            _ => return None,
        },
        _ => return None,
    })
}

const fn binary_text(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
        BinaryOp::Exp => "**",
        BinaryOp::Shl => "<<",
        BinaryOp::Shr => ">>",
        BinaryOp::UShr => ">>>",
        BinaryOp::BitAnd => "&",
        BinaryOp::BitOr => "|",
        BinaryOp::BitXor => "^",
        BinaryOp::Eq | BinaryOp::NotEq => "==",
        BinaryOp::StrictEq | BinaryOp::StrictNotEq => "===",
        BinaryOp::Lt => "<",
        BinaryOp::Gt => ">",
        BinaryOp::LtEq => "<=",
        BinaryOp::GtEq => ">=",
        BinaryOp::In => "in",
        BinaryOp::InstanceOf => "instanceof",
    }
}

const fn logical_text(op: LogicalOp) -> &'static str {
    match op {
        LogicalOp::And => "&&",
        LogicalOp::Or => "||",
        LogicalOp::Nullish => "??",
    }
}

/// An expression being written. Every step fails once it is too long.
struct Text(String);

impl Text {
    fn put(&mut self, text: &str) -> Option<()> {
        if self.0.len() + text.len() > LONGEST {
            return None;
        }
        self.0.push_str(text);
        Some(())
    }

    fn units(&mut self, units: &[u16]) -> Option<()> {
        if units.len() > LONGEST {
            return None;
        }
        self.put(&String::from_utf16_lossy(units))
    }

    fn number(&mut self, number: f64) -> Option<()> {
        self.put(&crate::number::number_to_string(number))
    }

    /// The left operands of the same operator in a row, then `right`.
    fn chain(
        &mut self,
        left: &Expr<'_>,
        op: &str,
        right: &Expr<'_>,
        same: &dyn Fn(&Expr<'_>) -> bool,
    ) -> Option<()> {
        crate::stack::check(0).ok()?;
        match left.unparen() {
            left @ (Expr::Binary(_, a, b, _) | Expr::Logical(_, a, b, _))
                if same(left) && known(left).is_none() =>
            {
                self.chain(a, op, b, same)?;
            }
            _ => self.expression(left)?,
        }
        self.put(" ")?;
        self.put(op)?;
        self.put(" ")?;
        self.expression(right)
    }

    #[allow(clippy::too_many_lines)] // One arm for each kind of expression.
    fn expression(&mut self, e: &Expr<'_>) -> Option<()> {
        crate::stack::check(0).ok()?;
        match known(e) {
            Some(Known::Number(n)) => return self.number(n),
            Some(Known::Bool(b)) => return self.put(if b { "true" } else { "false" }),
            Some(Known::Text(units)) => {
                self.put("\"")?;
                self.units(&units)?;
                return self.put("\"");
            }
            None => {}
        }
        match e {
            Expr::Ident(name, _) => self.put(name),
            Expr::This(_) => self.put("this"),
            Expr::Null(_) => self.put("null"),
            Expr::Paren(e, _) => self.expression(e),
            Expr::Template { strings, exprs, .. } => {
                if exprs.is_empty() {
                    self.put("\"")?;
                    self.units(strings.cooked.first().copied().flatten()?)?;
                    return self.put("\"");
                }
                for e in *exprs {
                    self.expression(e)?;
                }
                Some(())
            }
            Expr::RegExp { pattern, flags, .. } => {
                for part in ["/", pattern, "/", flags] {
                    self.put(part)?;
                }
                Some(())
            }
            Expr::Array(items, _) => {
                self.put("[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.put(",")?;
                    }
                    match item {
                        None => self.put(VALUE)?,
                        Some(ExprOrSpread { expr, spread: true }) => {
                            self.put("(...")?;
                            self.expression(expr)?;
                            self.put(")")?;
                        }
                        Some(ExprOrSpread { expr, .. }) => self.expression(expr)?,
                    }
                }
                self.put("]")
            }
            Expr::Object(props, _) => {
                self.put("{")?;
                for _ in *props {
                    self.put(VALUE)?;
                }
                self.put("}")
            }
            Expr::Unary(op, e, _) => {
                self.put("(")?;
                self.put(match op {
                    UnaryOp::Minus => "-",
                    UnaryOp::Plus => "+",
                    UnaryOp::Not => "!",
                    UnaryOp::BitNot => "~",
                    UnaryOp::Typeof => "typeof ",
                    UnaryOp::Void => "void ",
                    UnaryOp::Delete => "delete ",
                })?;
                self.expression(e)?;
                self.put(")")
            }
            Expr::Update {
                increment,
                prefix,
                target,
                ..
            } => {
                let op = if *increment { "++" } else { "--" };
                self.put("(")?;
                if *prefix {
                    self.put(op)?;
                }
                self.expression(target)?;
                if !*prefix {
                    self.put(op)?;
                }
                self.put(")")
            }
            Expr::Binary(op, a, b, _) => {
                let is_not = matches!(op, BinaryOp::NotEq | BinaryOp::StrictNotEq);
                self.put(if is_not { "(!(" } else { "(" })?;
                // Comparisons do not go on in a row.
                let goes_on = matches!(
                    op,
                    BinaryOp::Add
                        | BinaryOp::Sub
                        | BinaryOp::Mul
                        | BinaryOp::Div
                        | BinaryOp::Mod
                        | BinaryOp::Shl
                        | BinaryOp::Shr
                        | BinaryOp::UShr
                        | BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                );
                let same = |e: &Expr<'_>| goes_on && matches!(e, Expr::Binary(o, ..) if o == op);
                self.chain(a, binary_text(*op), b, &same)?;
                self.put(if is_not { "))" } else { ")" })
            }
            Expr::Logical(op, a, b, _) => {
                self.put("(")?;
                let same = |e: &Expr<'_>| matches!(e, Expr::Logical(o, ..) if o == op);
                self.chain(a, logical_text(*op), b, &same)?;
                self.put(")")
            }
            Expr::Seq(all, _) => {
                self.put("(")?;
                for (i, e) in all.iter().enumerate() {
                    if i > 0 {
                        self.put(" , ")?;
                    }
                    self.expression(e)?;
                }
                self.put(")")
            }
            Expr::Assign { op, target, .. } => match target {
                Pattern::Ident(name, _) => self.put(name),
                Pattern::Expr(e) => self.expression(e),
                _ if matches!(op, AssignOp::Assign) => self.put(VALUE),
                _ => None,
            },
            Expr::Cond(..) => (0..3).try_for_each(|_| self.put(VALUE)),
            Expr::Call { callee, .. } | Expr::TaggedTemplate { tag: callee, .. } => {
                self.expression(callee)?;
                self.put("(...)")
            }
            Expr::SuperCall(..) => self.put("super(...)"),
            Expr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                self.expression(object)?;
                self.member(prop, *optional)
            }
            Expr::SuperMember(prop, _) => {
                self.put(VALUE)?;
                self.member(prop, false)
            }
            Expr::PrivateIn(name, object, _) => {
                self.put("(#")?;
                self.put(name)?;
                self.put(" in ")?;
                self.expression(object)?;
                self.put(")")
            }
            Expr::NewTarget(_) => self.put(".new.target"),
            Expr::ImportCall(name, ..) => {
                self.put("import(")?;
                self.expression(name)?;
                self.put(")")
            }
            _ => self.put(VALUE),
        }
    }

    fn member(&mut self, prop: &MemberProp<'_>, optional: bool) -> Option<()> {
        if optional {
            self.put("?")?;
        }
        let key = match prop {
            MemberProp::Name(name) => {
                self.put(".")?;
                return self.put(name);
            }
            MemberProp::Private(name) => {
                self.put(if optional { ".[#" } else { "[#" })?;
                self.put(name)?;
                return self.put("]");
            }
            MemberProp::Computed(key) => key.unparen(),
        };
        let text = match key {
            Expr::Template {
                strings, exprs: [], ..
            } => strings.cooked.first().copied().flatten(),
            Expr::String(units, _) => Some(*units),
            _ => None,
        };
        if let Some(text) = text {
            self.put(".")?;
            return self.units(text);
        }
        self.put(if optional { ".[" } else { "[" })?;
        self.expression(key)?;
        self.put("]")
    }
}
