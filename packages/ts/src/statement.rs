//! Statements and declarations.

use crate::class::ClassRole;
use crate::lexer::{Kind, Token};
use crate::metadata::NamedType;
use crate::parser::{Mark, Parsed, Parser, ScopeKind};

/// What a declaration left behind.
#[derive(Debug)]
pub enum Declaration<'a> {
    /// Nothing: it was for the type checker.
    Erased,
    /// Names, and whether they can be set to something else.
    Names { names: Vec<&'a str>, change: bool },
}

impl<'a> Declaration<'a> {
    fn fixed(names: impl IntoIterator<Item = &'a str>) -> Self {
        Self::Names {
            names: names.into_iter().collect(),
            change: false,
        }
    }
}

impl<'a> Parser<'a> {
    /// Reads a statement; whether it left any code.
    pub fn statement(&mut self) -> Parsed<bool> {
        self.check_depth()?;
        let start = self.token.start;
        let mark = self.mark();
        match (self.token.kind, self.token.text) {
            (Kind::Punctuator, "{") => {
                self.block()?;
                return Ok(true);
            }
            (Kind::Punctuator, "@") => {
                let decorators = self.decorators()?;
                let start = self.token.start;
                let is_class = match self.token.text {
                    "export" => {
                        let (mut next, mut lexer) = self.lexer.peek();
                        while matches!(next.text, "default" | "abstract") {
                            (next, lexer) = lexer.peek();
                        }
                        next.is_word("class")
                    }
                    "abstract" => self.peek().is_word("class"),
                    word => word == "class",
                };
                if !is_class {
                    return self.expected("a class");
                }
                self.class_decorators = decorators;
                if self.at_word("export") {
                    return self.export(start, &mark);
                }
                self.declaration(start, &mark, false)?;
                return Ok(true);
            }
            (Kind::Punctuator, ";") => {
                self.bump()?;
                return Ok(false);
            }
            (Kind::Name, "export") => return self.export(start, &mark),
            (Kind::Name, "import") if !matches!(self.peek().text, "(" | ".") => {
                return self.import(start, &mark);
            }
            _ => {}
        }
        if let Some(declaration) = self.declaration(start, &mark, false)? {
            return Ok(!matches!(declaration, Declaration::Erased));
        }
        self.plain_statement()?;
        Ok(true)
    }

    /// A statement that has to stay one: the body of an `if` or a loop.
    fn only_statement(&mut self) -> Parsed<()> {
        let start = self.token.start;
        if !self.statement()? {
            self.edits.end_statement_at(start);
        }
        Ok(())
    }

    fn block(&mut self) -> Parsed<()> {
        self.expect("{")?;
        self.push_scope(ScopeKind::Block);
        while !self.at("}") {
            self.statement()?;
        }
        self.pop_scope();
        self.expect("}")
    }

    /// Whether the word that is next is a keyword before a name on its line.
    fn before_name(&self) -> bool {
        let next = self.peek();
        next.is_identifier() && !next.on_new_line
    }

    /// Reads a declaration, if one is next. `start` is where its statement starts, which has an
    /// `export` before it if it is `exported`.
    pub fn declaration(
        &mut self,
        start: usize,
        mark: &Mark<'a>,
        exported: bool,
    ) -> Parsed<Option<Declaration<'a>>> {
        if self.token.kind != Kind::Name {
            return Ok(None);
        }
        let next = self.peek();
        let first = start;
        let same_line = !next.on_new_line;
        Ok(Some(match self.token.text {
            "interface" if self.before_name() => {
                self.bump()?;
                let name = self.interface()?;
                self.modules.declare_type(name);
                self.note_type(name, NamedType::Object);
                self.erase_statement(start, mark);
                Declaration::Erased
            }
            "type" if self.before_name() => {
                self.bump()?;
                let name_start = self.token.start;
                let name = self.type_alias()?;
                self.modules.declare_type(name);
                self.note_type(name, NamedType::Alias(name_start, self.previous_end));
                self.erase_statement(start, mark);
                Declaration::Erased
            }
            "declare" if same_line && self.is_before_declaration(&next) => {
                self.bump()?;
                self.context.ambient = true;
                let inner = self.mark();
                if self.at_word("import") {
                    self.import(start, &inner)?;
                } else if self.declaration(start, &inner, false)?.is_none() {
                    return self.unexpected();
                }
                self.context = mark.context();
                self.erase_statement(start, mark);
                Declaration::Erased
            }
            "global" if self.context.ambient && next.is("{") => {
                self.bump()?;
                self.block()?;
                Declaration::Erased
            }
            "namespace" | "module"
                if self.before_name()
                    || (self.context.ambient && next.kind == Kind::String && same_line) =>
            {
                self.namespace(start, mark, exported)?
            }
            "enum" => self.enumeration(start, exported)?,
            "const" if next.is_word("enum") => self.enumeration(start, exported)?,
            "abstract" if next.is_word("class") && same_line => {
                let start = self.token.start;
                self.bump()?;
                self.erase(start);
                self.class_declaration(ClassRole::Declaration {
                    start: exported.then_some(first),
                })?
            }
            "class" => self.class_declaration(ClassRole::Declaration {
                start: exported.then_some(first),
            })?,
            "function" => self.function_declaration(start, mark)?,
            "async" if next.is_word("function") && same_line => {
                self.function_declaration(start, mark)?
            }
            _ if self.at_variables() => {
                let change = matches!(self.token.text, "let" | "var");
                let names = self.variables()?;
                self.semicolon()?;
                Declaration::Names { names, change }
            }
            _ => return Ok(None),
        }))
    }

    /// Whether `next` can come after `declare`.
    fn is_before_declaration(&self, next: &Token<'a>) -> bool {
        next.kind == Kind::Name
            && (self.context.ambient
                || matches!(
                    next.text,
                    "abstract"
                        | "async"
                        | "class"
                        | "const"
                        | "enum"
                        | "function"
                        | "global"
                        | "import"
                        | "interface"
                        | "let"
                        | "module"
                        | "namespace"
                        | "type"
                        | "using"
                        | "var"
                ))
    }

    pub fn class_declaration(&mut self, role: ClassRole) -> Parsed<Declaration<'a>> {
        let name = self.class(role)?;
        if let Some(name) = name {
            self.own_classes.insert(name.text);
            self.declare(name.text);
        }
        Ok(Declaration::fixed(name.map(|name| name.text)))
    }

    fn function_declaration(&mut self, start: usize, mark: &Mark<'a>) -> Parsed<Declaration<'a>> {
        let is_async = self.eat_word("async")?;
        self.bump()?;
        let is_generator = self.eat("*")?;
        let name = if self.token.is_identifier() {
            Some(self.bump()?.text)
        } else {
            None
        };
        if self.function(is_async, is_generator)?.is_none() {
            // An overload, or a `declare`d one.
            self.semicolon()?;

            self.erase_statement(start, mark);
            return Ok(Declaration::Erased);
        }
        if let Some(name) = name {
            self.declare(name);
        }
        Ok(Declaration::fixed(name))
    }

    fn at_variables(&self) -> bool {
        let next = self.peek();
        match self.token.text {
            "const" | "var" => true,
            "let" => next.is_identifier() || matches!(next.text, "[" | "{" | "yield" | "await"),
            "using" => next.is_identifier() && !next.on_new_line && next.text != "of",
            "await" => {
                next.is_word("using") && !next.on_new_line && {
                    let after = self.lexer.peek().1;
                    let after = after.peek().0;
                    after.is_identifier() && !after.on_new_line
                }
            }
            _ => false,
        }
    }

    /// `let a: T = b, c`, whose names it returns.
    fn variables(&mut self) -> Parsed<Vec<&'a str>> {
        self.eat_word("await")?;
        self.bump()?;
        let bound = self.bound.len();
        loop {
            let name = self.token;
            self.binding()?;
            let mark = self.token.start;
            if self.eat("!")? && !self.at(":") {
                return self.expected("':'");
            }
            self.annotation(Some(mark))?;
            if self.eat("=")? {
                self.names_class(name);
                self.assignment()?;
            }
            if !self.eat(",")? {
                break;
            }
        }
        let names: Vec<_> = self.bound.drain(bound..).collect();
        for name in &names {
            self.declare(name);
        }
        Ok(names)
    }

    fn plain_statement(&mut self) -> Parsed<()> {
        if self.token.kind != Kind::Name {
            return self.expression_statement();
        }
        match self.token.text {
            "if" => {
                self.bump()?;
                self.condition()?;
                self.only_statement()?;
                if self.eat_word("else")? {
                    self.only_statement()?;
                }
            }
            "for" => self.for_statement()?,
            "while" | "with" => {
                self.bump()?;
                self.condition()?;
                self.only_statement()?;
            }
            "do" => {
                self.bump()?;
                self.only_statement()?;
                if !self.eat_word("while")? {
                    return self.expected("'while'");
                }
                self.condition()?;
                self.eat(";")?;
            }
            "switch" => self.switch()?,
            "try" => self.try_statement()?,
            "return" | "throw" => {
                self.bump()?;
                let ends = self.token.on_new_line
                    || self.at(";")
                    || self.at("}")
                    || self.token.kind == Kind::End;
                if !ends {
                    self.expression()?;
                }
                self.semicolon()?;
            }
            "break" | "continue" => {
                self.bump()?;
                if self.token.kind == Kind::Name && !self.token.on_new_line {
                    self.bump()?;
                }
                self.semicolon()?;
            }
            "debugger" => {
                self.bump()?;
                self.semicolon()?;
            }
            _ if self.token.is_identifier() && self.peek().is(":") => {
                self.bump()?;
                self.bump()?;
                self.only_statement()?;
            }
            _ => self.expression_statement()?,
        }
        Ok(())
    }

    fn expression_statement(&mut self) -> Parsed<()> {
        let start = self.token.start;
        self.expression()?;
        if let Some(call) = self.super_calls.last_mut() {
            call.alone |= call.start == start && call.end == self.previous_end;
        }
        self.semicolon()
    }

    /// `(a)`
    fn condition(&mut self) -> Parsed<()> {
        self.expect("(")?;
        self.inside(Self::expression)?;
        self.expect(")")
    }

    fn for_statement(&mut self) -> Parsed<()> {
        self.bump()?;
        self.eat_word("await")?;
        self.expect("(")?;
        self.push_scope(ScopeKind::Block);
        let before = self.context;
        self.context.no_in = true;
        if self.at_variables() {
            self.variables()?;
        } else if !self.at(";") {
            self.expression()?;
        }
        self.context = before;
        if self.eat_word("of")? {
            self.inside(Self::assignment)?;
        } else if self.eat_word("in")? {
            self.inside(Self::expression)?;
        } else {
            self.expect(";")?;
            if !self.at(";") {
                self.inside(Self::expression)?;
            }
            self.expect(";")?;
            if !self.at(")") {
                self.inside(Self::expression)?;
            }
        }
        self.expect(")")?;
        self.only_statement()?;
        self.pop_scope();
        Ok(())
    }

    fn switch(&mut self) -> Parsed<()> {
        self.bump()?;
        self.condition()?;
        self.expect("{")?;
        self.push_scope(ScopeKind::Block);
        while !self.at("}") {
            if self.eat_word("case")? {
                let before = self.context;
                self.context.colon_ends = true;
                self.expression()?;
                self.context = before;
            } else if !self.eat_word("default")? {
                return self.expected("'case'");
            }
            self.expect(":")?;
            while !(self.at("}") || self.at_word("case") || self.at_word("default")) {
                self.statement()?;
            }
        }
        self.pop_scope();
        self.expect("}")
    }

    fn try_statement(&mut self) -> Parsed<()> {
        self.bump()?;
        self.block()?;
        if self.eat_word("catch")? {
            if self.eat("(")? {
                let bound = self.bound.len();
                self.binding()?;
                self.bound.truncate(bound);
                self.annotation(None)?;
                self.expect(")")?;
            }
            self.block()?;
        }
        if self.eat_word("finally")? {
            self.block()?;
        }
        Ok(())
    }
}
