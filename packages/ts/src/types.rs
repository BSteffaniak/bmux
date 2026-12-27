//! Types, which are only read to find their ends.

use crate::lexer::{Kind, Token};
use crate::parser::{Parsed, Parser, fail};

/// A type that takes no arguments.
fn is_keyword_type(word: &str) -> bool {
    matches!(
        word,
        "any"
            | "bigint"
            | "boolean"
            | "never"
            | "null"
            | "number"
            | "object"
            | "string"
            | "symbol"
            | "undefined"
            | "unknown"
            | "void"
    )
}

impl<'a> Parser<'a> {
    /// `: T` after a name or pattern, if there is one. Blanks it from `start` or its colon.
    pub fn annotation(&mut self, start: Option<usize>) -> Parsed<bool> {
        let start = start.unwrap_or(self.token.start);
        if !self.eat(":")? {
            return Ok(false);
        }
        self.ty()?;
        self.erase(start);
        Ok(true)
    }

    /// The type of a function's result, also `x is T` and `asserts x is T`.
    pub fn return_type(&mut self) -> Parsed<()> {
        if self.at_word("asserts") {
            let next = self.peek();
            if next.kind == Kind::Name && !next.on_new_line && next.text != "is" {
                self.bump()?;
                self.bump()?;
                if self.at_word("is") && !self.token.on_new_line {
                    self.bump()?;
                    self.ty()?;
                }
                return Ok(());
            }
        }
        if self.token.kind == Kind::Name {
            let next = self.peek();
            if next.is_word("is") && !next.on_new_line {
                self.bump()?;
                self.bump()?;
            }
        }
        self.ty()
    }

    /// `<T, U>` with the values of type parameters. Not blanked.
    pub fn type_arguments(&mut self) -> Parsed<()> {
        let start = self.token.start;
        if self.no_type_arguments.contains(&start) {
            return self.unexpected();
        }
        let result = self.read_type_arguments();
        if result.is_err() {
            // What went wrong is also wrong for those that are open around it.
            self.no_type_arguments.insert(start);
        }
        result
    }

    fn read_type_arguments(&mut self) -> Parsed<()> {
        self.open_angle()?;
        loop {
            self.inside(Self::ty)?;
            if !self.eat(",")? || self.at(">") {
                break;
            }
        }
        self.expect(">")
    }

    /// A `<`, also the first of a `<<`.
    fn open_angle(&mut self) -> Parsed<()> {
        if self.at("<<") {
            self.token.text = "<";
            self.lexer.at = self.token.end();
        }
        self.expect("<")
    }

    pub fn at_open_angle(&self) -> bool {
        self.at("<") || self.at("<<")
    }

    /// `<T extends U = V>` with the names of type parameters. Not blanked.
    pub fn type_parameters(&mut self) -> Parsed<()> {
        self.open_angle()?;
        while !self.at(">") {
            while matches!(self.token.text, "const" | "in" | "out")
                && self.peek().kind == Kind::Name
                && !self.peek().is_word("extends")
            {
                self.bump()?;
            }
            self.identifier()?;
            if self.eat_word("extends")? {
                self.inside(Self::ty)?;
            }
            if self.eat("=")? {
                self.inside(Self::ty)?;
            }
            if !self.eat(",")? {
                break;
            }
        }
        self.expect(">")
    }

    /// Type parameters if there are any, blanked.
    pub fn erase_type_parameters(&mut self) -> Parsed<()> {
        if self.at("<") {
            let start = self.token.start;
            self.type_parameters()?;
            self.erase(start);
        }
        Ok(())
    }

    pub fn ty(&mut self) -> Parsed<()> {
        self.check_depth()?;
        // `a extends b ? c : d extends …` goes on here, not deeper.
        loop {
            if self.at_function_type() {
                return self.function_type();
            }
            self.union()?;
            if !self.at_word("extends") || self.token.on_new_line || self.context.no_condition {
                return Ok(());
            }
            self.bump()?;
            self.bounded_type()?;
            self.expect("?")?;
            self.ty()?;
            self.expect(":")?;
        }
    }

    /// The type after an `extends`, which has no condition of its own.
    pub fn bounded_type(&mut self) -> Parsed<()> {
        let before = std::mem::replace(&mut self.context.no_condition, true);
        self.ty()?;
        self.context.no_condition = before;
        Ok(())
    }

    fn union(&mut self) -> Parsed<()> {
        if self.at("|") || self.at("&") {
            self.bump()?;
        }
        loop {
            if self.at_function_type() {
                return self.function_type();
            }
            self.operand()?;
            if !(self.at("|") || self.at("&")) {
                return Ok(());
            }
            self.bump()?;
        }
    }

    pub fn at_function_type(&mut self) -> bool {
        match self.token.text {
            "(" => self.before_arrow() && self.starts_parameters(),
            "<" | "new" => true,
            "abstract" => self.peek().is_word("new"),
            _ => false,
        }
    }

    /// `(a: T) => U`, `<T>(a: T) => U` or `new () => T`.
    pub fn function_type(&mut self) -> Parsed<()> {
        self.eat_word("abstract")?;
        self.eat_word("new")?;
        if self.at("<") {
            self.type_parameters()?;
        }
        self.type_function_parameters()?;
        self.expect("=>")?;
        // `T extends () => U extends V ? W : X ? …`: the first condition is that of the result.
        self.inside(Self::return_type)
    }

    fn type_function_parameters(&mut self) -> Parsed<()> {
        self.uncounted(Self::read_type_function_parameters)
    }

    fn read_type_function_parameters(&mut self) -> Parsed<()> {
        self.expect("(")?;
        while !self.at(")") {
            self.eat("...")?;
            if !self.eat_word("this")? {
                self.binding()?;
            }
            self.eat("?")?;
            if self.eat(":")? {
                self.ty()?;
            }
            if !self.eat(",")? {
                break;
            }
        }
        self.expect(")")
    }

    /// Whether the `(` that is next can start parameters: `(() => a) =>` does not.
    fn starts_parameters(&mut self) -> bool {
        let (first, lexer) = self.lexer.peek();
        let goes_on = |next: &Token<'_>| matches!(next.text, ")" | "," | ":" | "?" | "=");
        match first.text {
            ")" | "..." => true,
            "{" | "[" => {
                let mark = self.mark();
                let found = self.bump().is_ok() && self.binding().is_ok() && goes_on(&self.token);
                self.go_back(&mark);
                found
            }
            _ => first.kind == Kind::Name && goes_on(&lexer.peek().0),
        }
    }

    /// Whether a `=>` comes after the `)` of the `(` that is next.
    fn before_arrow(&mut self) -> bool {
        let first = self.token.start;
        if let Some(known) = self.function_types.get(&first) {
            return *known;
        }
        // One look at all of it also answers for those in it.
        let mut open = Vec::new();
        let mut closed = None;
        let mut lexer = self.lexer;
        let mut token = Ok(self.token);
        while let Ok(found) = token {
            if let Some(start) = closed.take() {
                self.function_types.insert(start, found.is("=>"));
                if start == first {
                    return found.is("=>");
                }
            }
            let mut in_template = found.kind == Kind::Template;
            match found.text {
                "(" | "{" if found.kind == Kind::Punctuator => open.push(found),
                ")" => match open.pop() {
                    Some(start) if start.is("(") => closed = Some(start.start),
                    _ => break,
                },
                "}" => match open.pop() {
                    Some(start) if start.kind == Kind::Template => in_template = true,
                    Some(start) if start.is("{") => {}
                    _ => break,
                },
                _ if found.kind == Kind::End => break,
                _ => {}
            }
            if in_template {
                match lexer.template(found.start) {
                    Ok(true) => {}
                    Ok(false) => open.push(Token {
                        kind: Kind::Template,
                        ..found
                    }),
                    Err(_) => break,
                }
            }
            token = lexer.next();
        }
        for start in open.iter().filter(|token| token.is("(")) {
            self.function_types.insert(start.start, false);
        }
        self.function_types.insert(first, false);
        false
    }

    /// Whether the word that is next is before a type, not one itself.
    pub fn is_type_operator(&self) -> bool {
        let next = self.peek();
        match next.kind {
            Kind::End => false,
            Kind::Name => !matches!(next.text, "extends" | "is" | "as" | "satisfies"),
            Kind::Punctuator => matches!(next.text, "(" | "[" | "{" | "-" | "<"),
            _ => true,
        }
    }

    pub fn operand(&mut self) -> Parsed<()> {
        self.check_depth()?;
        while matches!(self.token.text, "keyof" | "unique" | "readonly") && self.is_type_operator()
        {
            self.bump()?;
        }
        if self.at_word("infer") && self.is_type_operator() {
            self.bump()?;
            self.identifier()?;
            if self.at_word("extends") {
                // In `infer T extends U ? V : W` the `extends` belongs to the condition, if it can.
                let mark = self.mark();
                self.bump()?;
                self.bounded_type()?;
                if self.at("?") && !self.context.no_condition {
                    self.go_back(&mark);
                }
            }
            return Ok(());
        }
        self.simple_type()?;
        while self.at("[") && !self.token.on_new_line {
            self.bump()?;
            if !self.at("]") {
                self.inside(Self::ty)?;
            }
            self.expect("]")?;
        }
        Ok(())
    }

    pub fn simple_type(&mut self) -> Parsed<()> {
        match self.token.kind {
            Kind::Number | Kind::String => {
                self.bump()?;
                Ok(())
            }
            Kind::Template => self.template(Self::ty),
            Kind::Name => self.named_type(),
            Kind::Punctuator => match self.token.text {
                "(" => {
                    self.bump()?;
                    self.inside(Self::ty)?;
                    self.expect(")")
                }
                "[" => self.inside(Self::tuple),
                "{" => self.inside(Self::type_members),
                "-" => {
                    self.bump()?;
                    if self.token.kind != Kind::Number {
                        return self.expected("a number");
                    }
                    self.bump()?;
                    Ok(())
                }
                _ => self.expected("a type"),
            },
            Kind::Private | Kind::End => self.expected("a type"),
        }
    }

    fn named_type(&mut self) -> Parsed<()> {
        if self.at_word("typeof") {
            self.bump()?;
        }
        let first = self.token;
        if first.kind != Kind::Name {
            return self.expected("a type");
        }
        let is_type = matches!(
            first.text,
            "const" | "import" | "null" | "this" | "true" | "void"
        );
        if !is_type && first.text != "false" && !first.is_identifier() {
            return self.expected("a type");
        }
        self.bump()?;
        if is_keyword_type(first.text) && !self.at(".") {
            // `a as number < b`
            return Ok(());
        }
        if first.text == "import" {
            self.expect("(")?;
            self.type_argument_values()?;
        }
        while self.eat(".")? {
            if !matches!(self.token.kind, Kind::Name | Kind::Private) {
                return self.expected("a name");
            }
            self.bump()?;
        }
        if self.at_open_angle() && !self.token.on_new_line {
            self.type_arguments()?;
        }
        Ok(())
    }

    /// The rest of `import("x", { with: … })`.
    fn type_argument_values(&mut self) -> Parsed<()> {
        self.ty()?;
        if self.eat(",")? && !self.at(")") {
            self.uncounted(Self::assignment)?;
            self.eat(",")?;
        }
        self.expect(")")
    }

    /// Reads an expression that is part of a type, so is erased.
    fn uncounted(&mut self, read: fn(&mut Self) -> Parsed<()>) -> Parsed<()> {
        let mark = self.mark();
        self.inside(read)?;
        self.forget(&mark);
        Ok(())
    }

    fn tuple(&mut self) -> Parsed<()> {
        self.expect("[")?;
        while !self.at("]") {
            self.eat("...")?;
            if self.token.kind == Kind::Name {
                let (next, lexer) = self.lexer.peek();
                let optional = next.is("?") && lexer.peek().0.is(":");
                if next.is(":") || optional {
                    self.bump()?;
                    self.eat("?")?;
                    self.bump()?;
                }
            }
            self.ty()?;
            self.eat("?")?;
            if !self.eat(",")? {
                break;
            }
        }
        self.expect("]")
    }

    /// The `{ … }` of an interface or an object type.
    pub fn type_members(&mut self) -> Parsed<()> {
        self.expect("{")?;
        while !self.at("}") {
            self.type_member()?;
            if !(self.eat(";")? || self.eat(",")? || self.at("}") || self.token.on_new_line) {
                return self.expected("';'");
            }
        }
        self.expect("}")
    }

    fn type_member(&mut self) -> Parsed<()> {
        if (self.at("+") || self.at("-")) && self.peek().is_word("readonly") {
            self.bump()?;
        }
        if matches!(self.token.text, "readonly" | "get" | "set" | "new") {
            let next = self.peek();
            let call = self.at_word("new") && (next.is("(") || next.is("<"));
            let ends = next.kind == Kind::Punctuator && next.text != "[";
            if call || !(ends || next.kind == Kind::End) {
                self.bump()?;
            }
        }
        if self.at("[") {
            self.bump()?;
            let next = self.peek();
            if self.token.kind == Kind::Name && (next.is_word("in") || next.is(":")) {
                self.bump()?;
                self.bump()?;
                self.ty()?;
                if self.eat_word("as")? {
                    self.ty()?;
                }
            } else {
                self.uncounted(Self::assignment)?;
            }
            self.expect("]")?;
        } else if matches!(self.token.kind, Kind::Name | Kind::String | Kind::Number) {
            self.bump()?;
        } else if !(self.at("(") || self.at("<")) {
            return self.expected("a member of the type");
        }
        if self.at("+") || self.at("-") {
            self.bump()?;
        }
        self.eat("?")?;
        if self.at("<") {
            self.type_parameters()?;
        }
        if self.at("(") {
            self.type_function_parameters()?;
        }
        if self.eat(":")? {
            self.return_type()?;
        }
        Ok(())
    }

    /// `interface A<T> extends B { … }`, from its name.
    pub fn interface(&mut self) -> Parsed<&'a str> {
        let name = self.identifier()?;
        if self.at("<") {
            self.type_parameters()?;
        }
        if self.eat_word("extends")? {
            self.type_list()?;
        }
        self.type_members()?;
        Ok(name.text)
    }

    pub fn type_list(&mut self) -> Parsed<()> {
        loop {
            self.named_type()?;
            if !self.eat(",")? {
                return Ok(());
            }
        }
    }

    /// `type A<T> = …`, from its name.
    pub fn type_alias(&mut self) -> Parsed<&'a str> {
        let name = self.identifier()?;
        if self.at("<") {
            self.type_parameters()?;
        }
        self.expect("=")?;
        self.ty()?;
        if !(self.at(";") || self.at("}") || self.token.on_new_line) && self.token.kind != Kind::End
        {
            return fail("expected ';' after the type", self.token.start);
        }
        self.eat(";")?;
        Ok(name.text)
    }
}
