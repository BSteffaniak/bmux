//! Expressions.

use crate::class::{ClassRole, Follows, PrivateUse};
use crate::lexer::{Kind, Token, is_line_end};
use crate::parser::{Parsed, Parser, SuperCall, fail};

/// What an expression turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// An arrow function: no operator can follow.
    Arrow,
    Other,
}

/// How tightly an operator binds, from 1. `as` is with the relational ones.
fn precedence(token: &Token<'_>, no_in: bool) -> Option<u8> {
    Some(match (token.kind, token.text) {
        (Kind::Name, "in") if !no_in => RELATIONAL,
        (Kind::Name, "instanceof") => RELATIONAL,
        (Kind::Name, "as" | "satisfies") if !token.on_new_line => RELATIONAL,
        (Kind::Punctuator, text) => match text {
            "||" | "&&" | "??" => 1,
            "|" | "^" | "&" => 2,
            "==" | "!=" | "===" | "!==" => 3,
            "<" | ">" | "<=" | ">=" => RELATIONAL,
            "<<" | ">>" | ">>>" => 5,
            "+" | "-" => 6,
            "*" | "/" | "%" => 7,
            "**" => 8,
            _ => return None,
        },
        _ => return None,
    })
}

const RELATIONAL: u8 = 4;

fn is_assignment(token: &Token<'_>) -> bool {
    token.kind == Kind::Punctuator
        && matches!(
            token.text,
            "=" | "+="
                | "-="
                | "*="
                | "/="
                | "%="
                | "**="
                | "<<="
                | ">>="
                | ">>>="
                | "&="
                | "|="
                | "^="
                | "&&="
                | "||="
                | "??="
        )
}

/// Whether type arguments can come before `token`. Otherwise their `<` was an operator.
fn can_follow_type_arguments(token: &Token<'_>) -> bool {
    match token.kind {
        Kind::Template | Kind::End => true,
        Kind::Punctuator => match token.text {
            "<" | ">" | "<<" | "+" | "-" => false,
            "[" | "{" | "!" | "~" | "++" | "--" | "@" => token.on_new_line,
            _ => true,
        },
        Kind::Name => {
            token.on_new_line
                || matches!(token.text, "as" | "satisfies")
                || !(token.is_identifier()
                    || matches!(
                        token.text,
                        "class"
                            | "delete"
                            | "false"
                            | "function"
                            | "import"
                            | "new"
                            | "null"
                            | "super"
                            | "this"
                            | "true"
                            | "typeof"
                            | "void"
                    ))
        }
        _ => token.on_new_line,
    }
}

impl<'a> Parser<'a> {
    pub fn expression(&mut self) -> Parsed<()> {
        self.assignment()?;
        while self.eat(",")? {
            self.assignment()?;
        }
        Ok(())
    }

    /// An expression without a comma.
    pub fn assignment(&mut self) -> Parsed<()> {
        loop {
            self.check_depth()?;
            let first = self.token;
            if self.at_word("yield") && self.context.is_generator {
                self.suspends.push(first.start);
                self.bump()?;
                let ends = self.token.kind == Kind::End
                    || self.at_word("in")
                    || self.at_word("of")
                    || (self.token.kind == Kind::Punctuator
                        && matches!(self.token.text, ")" | "]" | "}" | "," | ";" | ":"));
                if self.token.on_new_line || ends {
                    return Ok(());
                }
                self.eat("*")?;
                continue;
            }
            if self.conditional()? == Shape::Arrow || !is_assignment(&self.token) {
                return Ok(());
            }
            let only_name = first.end() == self.previous_end;
            self.bump()?;
            if only_name {
                self.names_class(first);
            }
        }
    }

    /// Gives the class that comes next the name of what it is the value of.
    pub fn names_class(&mut self, name: Token<'a>) {
        if !(self.at("(") || self.at("@") || self.at_word("class")) {
            return;
        }
        let name = match name.kind {
            Kind::Name | Kind::Private => format!("\"{}\"", name.text),
            Kind::String => name.text.to_owned(),
            Kind::Number => format!("({}) + \"\"", name.text),
            _ => return,
        };
        let (mut token, mut lexer) = (self.token, self.lexer);
        while token.is("(") {
            (token, lexer) = lexer.peek();
        }
        if token.is("@") || token.is_word("class") {
            self.class_name = Some((name, token.start));
        }
    }

    fn conditional(&mut self) -> Parsed<Shape> {
        loop {
            if self.binary()? == Shape::Arrow {
                return Ok(Shape::Arrow);
            }
            if !self.at("?") || self.at_optional_mark() {
                return Ok(Shape::Other);
            }
            self.bump()?;
            let before = self.context;
            self.context.no_in = false;
            self.context.colon_ends = true;
            self.assignment()?;
            self.context = before;
            self.expect(":")?;
            if self.at_word("yield") && self.context.is_generator {
                self.assignment()?;
                return Ok(Shape::Other);
            }
        }
    }

    /// Whether the `?` that is next is that of an optional parameter.
    fn at_optional_mark(&self) -> bool {
        let next = self.peek();
        next.kind == Kind::Punctuator && matches!(next.text, ":" | "," | ")" | "=")
    }

    fn binary(&mut self) -> Parsed<Shape> {
        // Where the operand of an `as` would start.
        let mut start = self.token.start;
        // Which of the private uses is an `#a in b` whose `b` this reads.
        let mut contains = None;
        loop {
            let uses = self.private_uses.len();
            let is_private = self.token.kind == Kind::Private;
            if self.unary()? == Shape::Arrow {
                return Ok(Shape::Arrow);
            }
            let operand_end = self.previous_end;
            // The `as` before the operator.
            let mut erased = None;
            let operator = loop {
                if self.at(">") {
                    self.token = self.lexer.joined_angles(self.token);
                }
                let found = precedence(&self.token, self.context.no_in);
                if found.is_none_or(|operator| operator <= RELATIONAL)
                    && let Some(at) = contains.take()
                {
                    let found: &mut PrivateUse<'_> = &mut self.private_uses[at];
                    found.end = operand_end;
                }
                let Some(operator) = found else {
                    return Ok(Shape::Other);
                };
                if !(self.at_word("as") || self.at_word("satisfies")) {
                    break operator;
                }
                let word = self.token.start;
                self.bump()?;
                self.ty()?;
                self.erase(word);
                erased = Some(word);
            };
            if operator > RELATIONAL
                && let Some(word) = erased
            {
                // `a + b as T * c` is `(a + b) * c`.
                self.edits.insert(start, "(");
                self.edits.insert(word, ")");
            }
            if is_private && self.private_uses.len() > uses {
                contains = Some(uses);
            }
            self.bump()?;
            if operator < RELATIONAL {
                start = self.token.start;
            }
        }
    }

    fn unary(&mut self) -> Parsed<Shape> {
        self.check_depth()?;
        loop {
            match (self.token.kind, self.token.text) {
                (Kind::Punctuator, "+" | "-" | "~" | "!" | "++" | "--")
                | (Kind::Name, "typeof" | "void" | "delete") => {}
                (Kind::Name, "new") if !self.peek().is(".") => {
                    self.new_operand = self.peek().start;
                }
                (Kind::Name, "await") if self.at_await() => self.suspends.push(self.token.start),
                (Kind::Punctuator, "<") if self.elements.is_some() => {
                    return self.element_or_arrow();
                }
                (Kind::Punctuator, "<") => return self.assertion_or_arrow(),
                _ => break,
            }
            self.bump()?;
        }
        let operand = self.token.start;
        if self.primary()? == Shape::Arrow {
            return Ok(Shape::Arrow);
        }
        self.postfix(operand)?;
        Ok(Shape::Other)
    }

    /// Whether `await` is an operator here. Outside of async functions it can be a name.
    fn at_await(&self) -> bool {
        let next = self.peek();
        self.context.is_async
            || (!next.on_new_line
                && match next.kind {
                    Kind::Name => {
                        !matches!(next.text, "in" | "of" | "instanceof" | "as" | "satisfies")
                    }
                    Kind::Punctuator => matches!(next.text, "(" | "[" | "{" | "<" | "!"),
                    Kind::End => false,
                    _ => true,
                })
    }

    /// `<T>a` or `<T>(a) => b`.
    fn assertion_or_arrow(&mut self) -> Parsed<Shape> {
        let start = self.token;
        let mark = self.mark();
        if self.type_parameters().is_ok() && self.at("(") {
            let end = self.previous_end;
            let open = self.token;
            if self.parentheses(false)? == Shape::Arrow {
                self.erase_arrow_parameters(start.start, end, open);
                return Ok(Shape::Arrow);
            }
            self.postfix(open.start)?;
            self.erase_assertion(start, end, open);
            return Ok(Shape::Other);
        }
        self.go_back(&mark);
        self.bump()?;
        self.ty()?;
        self.expect(">")?;
        let end = self.previous_end;
        let operand = self.token;
        self.unary()?;
        self.erase_assertion(start, end, operand);
        Ok(Shape::Other)
    }

    /// `<a>b</a>`, or `<T,>(a) => b`: without a comma or `extends` it would be an element.
    fn element_or_arrow(&mut self) -> Parsed<Shape> {
        if self.at_generic_arrow() {
            let start = self.token.start;
            self.type_parameters()?;
            let end = self.previous_end;
            let open = self.token;
            if self.parentheses(false)? != Shape::Arrow {
                return self.expected("'=>'");
            }
            self.erase_arrow_parameters(start, end, open);
            return Ok(Shape::Arrow);
        }
        self.element()?;
        self.bump()?;
        let next = self.peek();
        if self.at("<") && (next.kind == Kind::Name || next.is(">")) {
            return fail(
                "elements next to each other need one around them, such as <>...</>",
                self.token.start,
            );
        }
        Ok(Shape::Other)
    }

    fn at_generic_arrow(&self) -> bool {
        let (mut name, mut lexer) = self.lexer.peek();
        if self.is_javascript() {
            return false;
        }
        if name.is_word("const") {
            (name, lexer) = lexer.peek();
        }
        let (next, lexer) = lexer.peek();
        name.is_identifier()
            && (next.is(",")
                || next.is("=")
                || (next.is_word("extends") && {
                    let bound = lexer.peek().0;
                    !(bound.is("=") || bound.is(">") || bound.is("/"))
                }))
    }

    /// Blanks the `<T>` from `start` to `end`, before an operand that ends with the last token.
    fn erase_assertion(&mut self, start: Token<'a>, end: usize, operand: Token<'a>) {
        let splits = self.source[start.start..operand.start].contains(is_line_end);
        if splits || matches!(operand.text, "{" | "function" | "class" | "async") {
            // `return <T>` and `a` on the next line, or `() => <T>{}`.
            self.edits.replace(start.start, start.start + 1, "(");
            self.edits.blank(start.start + 1, end, false);
            self.edits.insert(self.previous_end, ")");
        } else {
            self.edits.blank(start.start, end, false);
        }
    }

    /// Blanks the type parameters of an arrow function. If they take more than one line, its `(`
    /// comes in their place, since what is before may have to be on the same line.
    fn erase_arrow_parameters(&mut self, start: usize, end: usize, open: Token<'a>) {
        if self.source[start..open.start].contains(is_line_end) {
            self.edits.replace(start, start + 1, "(");
            self.edits.blank(start + 1, open.end(), false);
        } else {
            self.edits.blank(start, end, false);
        }
    }

    /// What comes after an operand: members, calls, `!`, type arguments.
    fn postfix(&mut self, operand: usize) -> Parsed<()> {
        loop {
            match (self.token.kind, self.token.text) {
                (Kind::Template, _) => self.template(Self::expression)?,
                (Kind::Punctuator, ".") => {
                    let dot = self.token.start;
                    self.bump()?;
                    self.note_private(operand, dot);
                    self.member_name()?;
                }
                (Kind::Punctuator, "?.") => {
                    let dot = self.token.start;
                    self.bump()?;
                    self.note_private(operand, dot);
                    if matches!(self.token.kind, Kind::Name | Kind::Private) {
                        self.member_name()?;
                    } else if !(self.at("[")
                        || self.at("(")
                        || self.at_open_angle()
                        || self.token.kind == Kind::Template)
                    {
                        return self.unexpected();
                    }
                }
                (Kind::Punctuator, "[") => {
                    self.bump()?;
                    self.inside(Self::expression)?;
                    self.expect("]")?;
                }
                (Kind::Punctuator, "(") => self.arguments()?,
                (Kind::Punctuator, "!") if !self.token.on_new_line => {
                    let start = self.token.start;
                    self.bump()?;
                    self.erase(start);
                }
                (Kind::Punctuator, "<" | "<<") => {
                    if !self.guess_type_arguments() {
                        return Ok(());
                    }
                }
                (Kind::Punctuator, "++" | "--") if !self.token.on_new_line => {
                    self.bump()?;
                }
                _ => return Ok(()),
            }
        }
    }

    /// What a class extends, with its type arguments, which a `{` comes after.
    pub fn operand_of_extends(&mut self) -> Parsed<()> {
        let operand = self.token.start;
        self.primary()?;
        self.postfix(operand)?;
        if !self.is_javascript() && self.at_open_angle() {
            let start = self.token.start;
            // The guess was that these are none.
            self.no_type_arguments.remove(&start);
            self.type_arguments()?;
            self.erase(start);
        }
        Ok(())
    }

    /// Notes a private member that comes after the `dot` of an operand.
    pub fn note_private(&mut self, operand: usize, dot: usize) {
        if self.notes_private && self.token.kind == Kind::Private {
            self.private_uses.push(PrivateUse {
                name: self.token.text,
                start: operand,
                end: dot,
                follows: if self.new_operand == operand {
                    Follows::New
                } else {
                    Follows::Other
                },
            });
        }
    }

    pub fn member_name(&mut self) -> Parsed<()> {
        if !matches!(self.token.kind, Kind::Name | Kind::Private) {
            return self.expected("a name");
        }
        self.bump()?;
        Ok(())
    }

    /// Blanks type arguments, if that is what the `<` starts.
    pub fn guess_type_arguments(&mut self) -> bool {
        if self.is_javascript() {
            return false;
        }
        let start = self.token.start;
        let mark = self.mark();
        if self.type_arguments().is_ok()
            // `a < b >> c` and `a < b >= c`
            && !self.source[self.previous_end..].starts_with(['>', '='])
            && can_follow_type_arguments(&self.token)
        {
            self.erase(start);
            return true;
        }
        self.go_back(&mark);
        false
    }

    /// `(a, ...b)`
    pub fn arguments(&mut self) -> Parsed<()> {
        self.expect("(")?;
        self.inside(|parser| {
            while !parser.at(")") {
                parser.eat("...")?;
                parser.assignment()?;
                if !parser.eat(",")? {
                    break;
                }
            }
            Ok(())
        })?;
        self.expect(")")
    }

    /// A template, whose values `read` reads.
    pub fn template(&mut self, read: fn(&mut Self) -> Parsed<()>) -> Parsed<()> {
        let start = self.token.start;
        while !self.lexer.template(start)? {
            self.token = self.lexer.next()?;
            self.inside(read)?;
            if !self.at("}") {
                return self.expected("'}'");
            }
        }
        self.previous_end = self.lexer.at;
        self.token = self.lexer.next()?;
        Ok(())
    }

    fn reference(&mut self) -> Parsed<()> {
        self.references.push((self.token.text, self.token.start));
        self.bump()?;
        Ok(())
    }

    pub fn primary(&mut self) -> Parsed<Shape> {
        match self.token.kind {
            Kind::Number | Kind::String => {
                self.bump()?;
            }
            Kind::Private => {
                // `#a in b`
                let name = self.bump()?;
                if self.notes_private && self.at_word("in") {
                    let mut lexer = self.lexer;
                    let operand = lexer.next()?.start;
                    self.private_uses.push(PrivateUse {
                        name: name.text,
                        start: operand,
                        // (`binary` finds it.)
                        end: operand,
                        follows: Follows::In,
                    });
                }
            }
            Kind::Template => self.template(Self::expression)?,
            Kind::End => return self.unexpected(),
            Kind::Name => return self.named(),
            Kind::Punctuator => match self.token.text {
                "(" => return self.parentheses(false),
                "[" => self.array()?,
                "{" => self.object()?,
                "@" => {
                    self.class_decorators = self.decorators()?;
                    if !self.at_word("class") {
                        return self.expected("a class");
                    }
                    self.class(ClassRole::Expression)?;
                }
                "/" | "/=" => {
                    self.lexer.regular_expression(self.token.start)?;
                    self.previous_end = self.lexer.at;
                    self.token = self.lexer.next()?;
                }
                _ => return self.unexpected(),
            },
        }
        Ok(Shape::Other)
    }

    fn named(&mut self) -> Parsed<Shape> {
        match self.token.text {
            "this" => {
                if let Some(name) = &self.this_name {
                    let token = self.token;
                    self.edits.replace(token.start, token.end(), &**name);
                }
                self.bump()?;
            }
            "null" | "true" | "false" => {
                self.bump()?;
            }
            "function" => self.function_expression()?,
            "class" => {
                self.class(ClassRole::Expression)?;
            }
            "super" => {
                let start = self.token.start;
                self.bump()?;
                if self.at("(") {
                    self.arguments()?;
                    self.super_calls.push(SuperCall {
                        start,
                        end: self.previous_end,
                        alone: false,
                    });
                }
            }
            "import" => {
                self.bump()?;
                if self.at("(") {
                    self.arguments()?;
                } else {
                    self.expect(".")?;
                    self.member_name()?;
                }
            }
            "new" => {
                // `new.target`
                self.bump()?;
                self.expect(".")?;
                self.member_name()?;
            }
            "async" => return self.async_or_name(),
            _ => return self.name_or_arrow(false),
        }
        Ok(Shape::Other)
    }

    /// `a` or `a => b`
    fn name_or_arrow(&mut self, is_async: bool) -> Parsed<Shape> {
        if !self.token.is_identifier() {
            return self.unexpected();
        }
        if self.peek().is("=>") {
            self.bump()?;
            self.arrow_body(is_async)?;
            return Ok(Shape::Arrow);
        }
        self.reference()?;
        Ok(Shape::Other)
    }

    fn async_or_name(&mut self) -> Parsed<Shape> {
        let (next, lexer) = self.lexer.peek();
        if next.on_new_line {
            return self.name_or_arrow(false);
        }
        if next.is_word("function") {
            self.function_expression()?;
            return Ok(Shape::Other);
        }
        if next.is_identifier() && lexer.peek().0.is("=>") {
            self.bump()?;
            return self.name_or_arrow(true);
        }
        if next.is("(") {
            self.reference()?;
            return self.parentheses(true);
        }
        if next.is("<") && !self.is_javascript() {
            let mark = self.mark();
            self.bump()?;
            let start = self.token.start;
            if self.type_parameters().is_ok() && self.at("(") {
                let end = self.previous_end;
                let open = self.token;
                if self.parentheses(true)? == Shape::Arrow {
                    self.erase_arrow_parameters(start, end, open);
                    return Ok(Shape::Arrow);
                }
            }
            self.go_back(&mark);
        }
        self.name_or_arrow(false)
    }

    /// `(a)`, `(a: T): U => b`, or after `async` its arguments. Which one is known at the end, so
    /// this reads what any of them can have.
    fn parentheses(&mut self, after_async: bool) -> Parsed<Shape> {
        self.expect("(")?;
        let mut only_parameters = self.at(")");
        self.inside(|parser| {
            while !parser.at(")") {
                let start = parser.token.start;
                if parser.at_word("this") && parser.peek().is(":") {
                    parser.bump()?;
                    parser.bump()?;
                    parser.ty()?;
                    parser.eat(",")?;
                    parser.erase(start);
                    only_parameters = true;
                    continue;
                }
                only_parameters |= parser.eat("...")?;
                let first = parser.token;
                parser.assignment()?;
                let mark = parser.token.start;
                let optional = parser.eat("?")?;
                if optional && !parser.at(":") {
                    parser.erase(mark);
                }
                let typed = parser.annotation(Some(mark))?;
                if optional || typed {
                    only_parameters = true;
                    if parser.eat("=")? {
                        parser.names_class(first);
                        parser.assignment()?;
                    }
                }
                if !parser.eat(",")? {
                    break;
                }
            }
            Ok(())
        })?;
        let close = self.token.start;
        self.expect(")")?;
        only_parameters &= !after_async;
        if self.at(":") && !self.is_javascript() {
            if !self.context.colon_ends || only_parameters {
                self.arrow_with_type(close, after_async)?;
                return Ok(Shape::Arrow);
            }
            if self.no_type_arguments.insert(close) {
                let mark = self.mark();
                if self.arrow_with_type(close, after_async).is_ok() && self.at(":") {
                    self.no_type_arguments.remove(&close);
                    return Ok(Shape::Arrow);
                }
                self.go_back(&mark);
            }
        }
        if self.at("=>") {
            self.arrow_body(after_async)?;
            return Ok(Shape::Arrow);
        }
        if only_parameters {
            return self.expected("'=>'");
        }
        Ok(Shape::Other)
    }

    /// `: T => a` after the `)` at `close`.
    fn arrow_with_type(&mut self, close: usize, is_async: bool) -> Parsed<()> {
        let start = self.token.start;
        self.expect(":")?;
        self.return_type()?;
        let end = self.previous_end;
        if !self.at("=>") {
            return self.expected("'=>'");
        }
        if self.source[close..end].contains(is_line_end) {
            // The `)` and the `=>` have to be on one line.
            let last = self.source[..end].char_indices().next_back();
            let last = last.map_or(start, |(at, _)| at);
            self.edits.blank(close, last, false);
            self.edits.replace(last, end, ")");
        } else {
            self.edits.blank(start, end, false);
        }
        self.arrow_body(is_async)
    }

    fn arrow_body(&mut self, is_async: bool) -> Parsed<()> {
        self.expect("=>")?;
        let before = self.context;
        self.context.is_async = is_async;
        self.context.is_generator = false;
        let suspends = self.suspends.len();
        if self.at("{") {
            self.function_body()?;
        } else {
            self.assignment()?;
        }
        self.suspends.truncate(suspends);
        self.context = before;
        Ok(())
    }

    fn array(&mut self) -> Parsed<()> {
        self.expect("[")?;
        self.inside(|parser| {
            while !parser.at("]") {
                if parser.eat(",")? {
                    continue;
                }
                parser.eat("...")?;
                parser.assignment()?;
                if !parser.at("]") && !parser.at(",") {
                    return parser.expected("']'");
                }
            }
            Ok(())
        })?;
        self.expect("]")
    }

    fn object(&mut self) -> Parsed<()> {
        self.expect("{")?;
        self.inside(|parser| {
            while !parser.at("}") {
                parser.property()?;
                if !parser.eat(",")? {
                    break;
                }
            }
            Ok(())
        })?;
        self.expect("}")
    }

    /// A member of an object.
    pub fn property(&mut self) -> Parsed<()> {
        if self.eat("...")? {
            return self.assignment();
        }
        let mut is_async = false;
        while matches!(self.token.text, "async" | "get" | "set") {
            let next = self.peek();
            let is_name = next.kind == Kind::Punctuator && !matches!(next.text, "[" | "*");
            if is_name || next.kind == Kind::End {
                break;
            }
            is_async |= self.at_word("async");
            self.bump()?;
        }
        let is_generator = self.eat("*")?;
        let name = self.token;
        self.property_name()?;
        if self.at("(") || self.at("<") {
            self.function(is_async, is_generator)?;
            return Ok(());
        }
        if self.eat(":")? {
            self.names_class(name);
            return self.assignment();
        }
        if !name.is_identifier() {
            return self.expected("':'");
        }
        self.references.push((name.text, usize::MAX));
        // As in the pattern `{ a = 1 }`.
        if self.eat("=")? {
            self.names_class(name);
            self.assignment()?;
        }
        Ok(())
    }

    /// The name of a member of an object or a class.
    pub fn property_name(&mut self) -> Parsed<()> {
        if self.eat("[")? {
            self.inside(Self::assignment)?;
            return self.expect("]");
        }
        if matches!(
            self.token.kind,
            Kind::Punctuator | Kind::Template | Kind::End
        ) {
            if self.at("@") {
                return self.unexpected();
            }
            return self.expected("the name of a member");
        }
        self.bump()?;
        Ok(())
    }
}
