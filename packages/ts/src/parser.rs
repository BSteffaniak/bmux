//! The parser's state, and what all of its parts use.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::class::PrivateUse;
use crate::constant::Value;
use crate::decorators::{Decorator, DecoratorNames};
use crate::edit::Edits;
use crate::elements::ElementState;
use crate::function::Signature;
use crate::lexer::{Kind, Lexer, Token};
use crate::metadata::NamedType;
use crate::modules::Modules;
use crate::{JavaScript, Options, SyntaxError};

pub type Parsed<T> = Result<T, SyntaxError>;

pub fn fail<T>(message: impl Into<Cow<'static, str>>, offset: usize) -> Parsed<T> {
    Err(SyntaxError::new(message.into(), offset))
}

/// What code means where the parser is.
#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)] // Any of them can go with any other.
pub struct Context {
    /// `in` is not an operator: in the head of a `for`.
    pub no_in: bool,
    /// A `:` may end the expression: before the one of `a ? b : c` or `case a:`.
    pub colon_ends: bool,
    pub is_async: bool,
    pub is_generator: bool,
    /// A type here has no condition: after an `extends`.
    pub no_condition: bool,
    /// In a `declare`: functions have no bodies.
    pub ambient: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    Top,
    Block,
    Namespace,
}

/// The names a block declares.
#[derive(Debug)]
pub struct Scope<'a> {
    pub kind: ScopeKind,
    pub names: BTreeSet<&'a str>,
    /// How many enums there were before it.
    enums: usize,
}

/// An enum that is in scope, and the values of its members where they are known.
#[derive(Debug)]
pub struct KnownEnum<'a> {
    pub name: &'a str,
    pub members: BTreeMap<&'a str, Option<Value>>,
}

/// A call of `super`.
#[derive(Debug, Clone, Copy)]
pub struct SuperCall {
    pub start: usize,
    pub end: usize,
    /// It is a statement of its own.
    pub alone: bool,
}

#[derive(Debug)]
pub struct Parser<'a> {
    pub source: &'a str,
    pub options: &'a Options,
    pub lexer: Lexer<'a>,
    /// The next token.
    pub token: Token<'a>,
    /// Where the token before it ended.
    pub previous_end: usize,
    pub edits: Edits,
    pub context: Context,
    /// The last blank that may end a statement.
    erased_tail: (usize, usize),
    /// Names that are read or written, and where.
    pub references: Vec<(&'a str, usize)>,
    /// Names the last patterns bound.
    pub bound: Vec<&'a str>,
    pub super_calls: Vec<SuperCall>,
    pub scopes: Vec<Scope<'a>>,
    pub enums: Vec<KnownEnum<'a>>,
    /// The namespaces the parser is in.
    pub path: Vec<&'a str>,
    /// What namespaces export, by path and name; whether it can change.
    pub exported: BTreeMap<(Vec<&'a str>, &'a str), bool>,
    pub modules: Modules<'a>,
    /// There was an import or export.
    pub is_module: bool,
    /// What elements become, if the source can have them.
    pub elements: Option<ElementState<'a>>,
    /// Places of a `<` that starts no type arguments, of a `)` that has no type after it, and of a
    /// `{` that is not all of what an element spreads.
    pub no_type_arguments: BTreeSet<usize>,
    /// Places of a `(` in a type, and whether a `=>` comes after its `)`.
    pub function_types: BTreeMap<usize, bool>,
    /// What the names are that decorators need.
    pub names: DecoratorNames,
    /// The decorators that were just read, for the class after them.
    pub class_decorators: Vec<Decorator>,
    /// The name of the next class, if it has none and is the value of something that has one, and where that class starts.
    pub class_name: Option<(String, usize)>,
    /// What `this` is called in the first values of static fields of a class with decorators.
    pub this_name: Option<Rc<str>>,
    /// The same for the next function.
    pub method_this: Option<Rc<str>>,
    /// What to note of the next function.
    pub signature: Option<Signature>,
    /// Uses of private members, if they are of interest.
    pub private_uses: Vec<PrivateUse<'a>>,
    pub notes_private: bool,
    /// Where an `await` or `yield` is that belongs to what is around.
    pub suspends: Vec<usize>,
    /// Where the operand of the last `new` starts.
    pub new_operand: usize,
    /// Types that have a name, for the metadata of decorators.
    pub named_types: BTreeMap<&'a str, NamedType<'a>>,
    /// The names of classes, for the same.
    pub own_classes: BTreeSet<&'a str>,
    /// Bytes that were read again after a wrong guess.
    read_again: usize,
    stack_base: usize,
}

/// Where to go on after a wrong guess.
pub struct Mark<'a> {
    lexer: Lexer<'a>,
    token: Token<'a>,
    previous_end: usize,
    edits: usize,
    context: Context,
    erased_tail: (usize, usize),
    references: usize,
    bound: usize,
    super_calls: usize,
    scopes: usize,
    enums: usize,
    path: usize,
    calls: usize,
    private_uses: usize,
    suspends: usize,
}

impl Mark<'_> {
    /// Where its next token starts.
    pub const fn start(&self) -> usize {
        self.token.start
    }

    pub const fn context(&self) -> Context {
        self.context
    }
}

fn stack_address() -> usize {
    let here = 0_u8;
    std::hint::black_box(&raw const here).addr()
}

impl<'a> Parser<'a> {
    pub fn new(source: &'a str, options: &'a Options) -> Self {
        let lexer = Lexer::new(source);
        Self {
            source,
            options,
            lexer,
            token: Token {
                kind: Kind::End,
                text: "",
                start: lexer.at,
                on_new_line: true,
            },
            previous_end: lexer.at,
            edits: Edits::default(),
            context: Context::default(),
            erased_tail: (usize::MAX, usize::MAX),
            references: Vec::new(),
            bound: Vec::new(),
            super_calls: Vec::new(),
            scopes: Vec::new(),
            enums: Vec::new(),
            path: Vec::new(),
            exported: BTreeMap::new(),
            modules: Modules::default(),
            is_module: false,
            elements: ElementState::new(source, options),
            no_type_arguments: BTreeSet::new(),
            function_types: BTreeMap::new(),
            names: DecoratorNames::default(),
            class_decorators: Vec::new(),
            class_name: None,
            this_name: None,
            method_this: None,
            signature: None,
            private_uses: Vec::new(),
            notes_private: false,
            suspends: Vec::new(),
            new_operand: usize::MAX,
            named_types: BTreeMap::new(),
            own_classes: BTreeSet::new(),
            read_again: 0,
            stack_base: stack_address(),
        }
    }

    pub fn run(mut self) -> Parsed<JavaScript> {
        self.token = self.lexer.next()?;
        self.push_scope(ScopeKind::Top);
        while self.at_directive() {
            self.statement()?;
        }
        let first_statement = self.token.start;
        while self.token.kind != Kind::End {
            self.statement()?;
        }
        self.resolve_types();
        if !self.is_javascript() {
            self.finish_modules();
        } else if let Some(at) = self.edits.first_of_types() {
            return fail("types and other TypeScript need a .ts or .tsx file", at);
        }
        self.add_decorator_functions(first_statement);
        self.import_element_functions(first_statement);
        let mut result = self.edits.apply(self.source);
        result.is_module = self.is_module;
        Ok(result)
    }

    /// Whether a statement like `"use strict"` comes.
    fn at_directive(&self) -> bool {
        if self.token.kind != Kind::String {
            return false;
        }
        let next = self.peek();
        let ends = next.on_new_line
            && match next.kind {
                Kind::Punctuator => {
                    matches!(next.text, "{" | "}" | "@" | "#" | "!" | "~" | "++" | "--")
                }
                Kind::Name => !matches!(next.text, "in" | "instanceof"),
                Kind::Template => false,
                _ => true,
            };
        next.is(";") || next.kind == Kind::End || ends
    }

    /// The source is JavaScript, though with elements.
    pub fn is_javascript(&self) -> bool {
        let elements = self.options.elements.as_ref();
        elements.is_some_and(|elements| elements.javascript)
    }

    /// Every part that can be in itself starts with this.
    pub fn check_depth(&self) -> Parsed<()> {
        let deep = stack_address().abs_diff(self.stack_base) > self.options.stack_bytes;
        // Guesses are remembered where they could repeat, so this is far from any real source.
        let slow = self.read_again > (self.source.len() + 1024) * 64;
        if deep || slow {
            return Err(SyntaxError {
                too_deep: true,
                ..SyntaxError::new("the source nests too deeply".into(), self.token.start)
            });
        }
        Ok(())
    }

    // Tokens.

    /// Goes on to the next token.
    pub fn bump(&mut self) -> Parsed<Token<'a>> {
        self.previous_end = self.token.end();
        let next = self.lexer.next()?;
        Ok(std::mem::replace(&mut self.token, next))
    }

    /// The token after the next one. A `/` is always an operator here.
    pub fn peek(&self) -> Token<'a> {
        self.lexer.peek().0
    }

    pub fn at(&self, punctuator: &str) -> bool {
        self.token.is(punctuator)
    }

    pub fn at_word(&self, word: &str) -> bool {
        self.token.is_word(word)
    }

    pub fn eat(&mut self, punctuator: &str) -> Parsed<bool> {
        let found = self.at(punctuator);
        if found {
            self.bump()?;
        }
        Ok(found)
    }

    pub fn eat_word(&mut self, word: &str) -> Parsed<bool> {
        let found = self.at_word(word);
        if found {
            self.bump()?;
        }
        Ok(found)
    }

    pub fn expect(&mut self, punctuator: &'static str) -> Parsed<()> {
        if self.eat(punctuator)? {
            return Ok(());
        }
        self.expected(&format!("'{punctuator}'"))
    }

    pub fn expected<T>(&self, what: &str) -> Parsed<T> {
        if self.at("@") {
            return self.unexpected();
        }
        let found = self.found();
        self.unexpected_with(format!("expected {what} but found {found}"))
    }

    pub fn unexpected<T>(&self) -> Parsed<T> {
        if self.at("@") {
            return fail("unexpected decorator", self.token.start);
        }
        self.unexpected_with(format!("unexpected {}", self.found()))
    }

    fn unexpected_with<T>(&self, message: String) -> Parsed<T> {
        Err(SyntaxError {
            unfinished: self.token.kind == Kind::End,
            ..SyntaxError::new(message.into(), self.token.start)
        })
    }

    fn found(&self) -> String {
        match self.token.kind {
            Kind::End => "the end of the source".to_owned(),
            Kind::String => "a string".to_owned(),
            Kind::Template => "a template".to_owned(),
            _ if self.token.text.len() > 40 => "a long name or number".to_owned(),
            _ => format!("'{}'", self.token.text),
        }
    }

    /// The name of something that is declared.
    pub fn identifier(&mut self) -> Parsed<Token<'a>> {
        if self.token.is_identifier() {
            self.bump()
        } else {
            self.expected("a name")
        }
    }

    // Guesses.

    pub const fn mark(&self) -> Mark<'a> {
        Mark {
            lexer: self.lexer,
            token: self.token,
            previous_end: self.previous_end,
            edits: self.edits.len(),
            context: self.context,
            erased_tail: self.erased_tail,
            references: self.references.len(),
            bound: self.bound.len(),
            super_calls: self.super_calls.len(),
            private_uses: self.private_uses.len(),
            suspends: self.suspends.len(),
            scopes: self.scopes.len(),
            enums: self.enums.len(),
            path: self.path.len(),
            calls: match &self.elements {
                Some(elements) => elements.calls.len(),
                None => 0,
            },
        }
    }

    pub fn go_back(&mut self, mark: &Mark<'a>) {
        self.read_again += self.lexer.at.saturating_sub(mark.lexer.at);
        self.lexer = mark.lexer;
        self.token = mark.token;
        self.previous_end = mark.previous_end;
        self.context = mark.context;
        self.erased_tail = mark.erased_tail;
        self.scopes.truncate(mark.scopes);
        self.enums.truncate(mark.enums);
        self.path.truncate(mark.path);
        self.forget(mark);
    }

    /// Forgets what was found since `mark`.
    pub fn forget(&mut self, mark: &Mark<'a>) {
        self.edits.truncate(mark.edits);
        self.references.truncate(mark.references);
        self.bound.truncate(mark.bound);
        self.super_calls.truncate(mark.super_calls);
        self.private_uses.truncate(mark.private_uses);
        self.suspends.truncate(mark.suspends);
        if let Some(elements) = &mut self.elements {
            elements.calls.truncate(mark.calls);
        }
    }

    // Edits.

    /// Blanks the source from `start` to the last token.
    pub fn erase(&mut self, start: usize) {
        self.edits.remove_from(start);
        self.edits.blank(start, self.previous_end, false);
        self.erased_tail = (start, self.previous_end);
    }

    /// Blanks a statement from `start`, where `mark` was taken, to the last token. What is before
    /// it must not go on with what is after it.
    pub fn erase_statement(&mut self, start: usize, mark: &Mark<'a>) {
        self.forget(mark);
        let semicolon = self.starts_like_an_operator();
        self.edits.blank(start, self.previous_end, semicolon);
    }

    /// Whether the next token starts a statement that would go on with one before it that has no
    /// semicolon.
    pub fn starts_like_an_operator(&self) -> bool {
        self.token.kind == Kind::Template
            || (self.token.kind == Kind::Punctuator
                && matches!(
                    self.token.text,
                    "(" | "[" | "+" | "-" | "/" | "/=" | "*" | "<"
                ))
    }

    /// The semicolon after a statement, which may be left out before a line end.
    pub fn semicolon(&mut self) -> Parsed<()> {
        if self.eat(";")? {
            return Ok(());
        }
        if !(self.token.on_new_line || self.at("}") || self.token.kind == Kind::End) {
            return self.unexpected();
        }
        if self.starts_like_an_operator() {
            self.end_after_blank();
        }
        Ok(())
    }

    /// Ends the statement with a semicolon if it ends with a type: `a as T` and `(b)` on the next
    /// line are two statements, `a` and `(b)` are not.
    pub fn end_after_blank(&mut self) {
        let (start, end) = self.erased_tail;
        if end == self.previous_end {
            self.edits.end_statement_at(start);
        }
    }

    // Scopes.

    pub fn push_scope(&mut self, kind: ScopeKind) {
        self.scopes.push(Scope {
            kind,
            names: BTreeSet::new(),
            enums: self.enums.len(),
        });
    }

    pub fn pop_scope(&mut self) {
        if let Some(scope) = self.scopes.pop() {
            self.enums.truncate(scope.enums);
        }
    }

    pub fn scope_kind(&self) -> ScopeKind {
        self.scopes
            .last()
            .map_or(ScopeKind::Top, |scope| scope.kind)
    }

    /// Notes a name that is declared; whether the block already had it.
    pub fn declare(&mut self, name: &'a str) -> bool {
        if self.context.ambient {
            return false;
        }
        self.modules.declare_value(name, self.scopes.len() == 1);
        self.scopes
            .last_mut()
            .is_some_and(|scope| !scope.names.insert(name))
    }

    /// Reads something in brackets of any kind, where the rules around them do not apply.
    pub fn inside<T>(&mut self, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        let before = self.context;
        self.context.no_in = false;
        self.context.colon_ends = false;
        self.context.no_condition = false;
        let result = read(self);
        self.context = before;
        result
    }
}
