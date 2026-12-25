//! Classes.

use crate::function::{Body, ParameterProperty};
use crate::lexer::{Kind, Token};
use crate::parser::{Context, Mark, Parsed, Parser, SuperCall, fail};

/// What is before the name of a member.
#[derive(Debug, Default)]
struct Modifiers {
    /// Where those are that only the type checker reads.
    erased: Vec<(usize, usize)>,
    /// `abstract` or `declare`: there is no member.
    no_member: bool,
    is_static: bool,
}

/// Whether `next` goes on with a member whose name was before it. Then that was no modifier.
fn follows_name(next: &Token<'_>) -> bool {
    match next.kind {
        Kind::End => true,
        Kind::Punctuator => matches!(
            next.text,
            "(" | "<" | "=" | ";" | "," | "}" | "?" | "!" | ":"
        ),
        _ => false,
    }
}

impl<'a> Parser<'a> {
    /// A class from its `class`. Its name, if it has one.
    pub fn class(&mut self) -> Parsed<Option<Token<'a>>> {
        self.bump()?;
        let is_clause = self.at_word("implements") && self.peek().kind == Kind::Name;
        let name = if self.token.is_identifier() && !is_clause {
            Some(self.bump()?)
        } else {
            None
        };
        self.erase_type_parameters()?;
        let derived = self.eat_word("extends")?;
        if derived {
            self.inside(Self::operand_of_extends)?;
        }
        if self.at_word("implements") {
            let start = self.token.start;
            self.bump()?;
            self.type_list()?;
            self.erase(start);
        }
        let before = self.context;
        self.context = Context {
            ambient: before.ambient,
            ..Context::default()
        };
        self.expect("{")?;
        let start = self.previous_end;
        while !self.at("}") {
            if !self.eat(";")? {
                self.member(start, derived)?;
            }
        }
        self.context = before;
        self.expect("}")?;
        Ok(name)
    }

    fn member(&mut self, class_start: usize, derived: bool) -> Parsed<()> {
        let start = self.token.start;
        let mark = self.mark();
        if self.at_word("static") && self.peek().is("{") {
            self.bump()?;
            self.function_body()?;
            return Ok(());
        }
        let modifiers = self.modifiers()?;
        if self.at("[") {
            let (next, lexer) = self.lexer.peek();
            if next.kind == Kind::Name && lexer.peek().0.is(":") {
                return self.index_signature(start, &mark);
            }
        }
        let first = self.token;
        let mut is_accessor = false;
        let mut is_async = false;
        if matches!(first.text, "get" | "set") && !follows_name(&self.peek()) {
            is_accessor = true;
            self.bump()?;
        } else if first.is_word("async") {
            let next = self.peek();
            if !next.on_new_line && !follows_name(&next) {
                is_async = true;
                self.bump()?;
            }
        }
        let is_generator = self.eat("*")?;
        let name = self.token;
        self.property_name()?;
        let optional = self.token.start;
        let marked = self.eat("?")? || (!self.token.on_new_line && self.eat("!")?);
        if marked && !self.at(":") {
            self.erase(optional);
        }
        let is_field = !(self.at("(") || self.at("<"));
        let has_member = if is_field {
            if is_accessor || is_async || is_generator {
                return self.expected("'('");
            }
            self.annotation(Some(optional))?;
            if self.eat("=")? {
                self.assignment()?;
            }
            true
        } else {
            let is_constructor = !(modifiers.is_static || is_accessor || is_async || is_generator)
                && matches!(
                    name.text,
                    "constructor" | "'constructor'" | "\"constructor\""
                );
            if is_constructor {
                self.constructor(class_start, derived)?
            } else {
                self.function(is_async, is_generator)?.is_some()
            }
        };
        if is_field || !has_member {
            let ends = self.at("}") || self.token.on_new_line || self.token.kind == Kind::End;
            if !self.eat(";")? && !ends {
                return self.expected("';'");
            }
        }
        if modifiers.no_member || !has_member {
            self.erase_member(start, &mark);
            return Ok(());
        }
        // `get: T` before `a() {}` must not become a getter.
        if !self.at("}") {
            self.end_after_blank();
        }
        // `[a]`, `*a` and `in` would go on with a field that is before the modifiers.
        let goes_on = first.is("[") || first.is("*") || matches!(first.text, "in" | "instanceof");
        for (from, to) in modifiers.erased {
            self.edits.blank(from, to, goes_on && from == start);
        }
        Ok(())
    }

    fn modifiers(&mut self) -> Parsed<Modifiers> {
        let mut modifiers = Modifiers::default();
        loop {
            let word = self.token;
            let next = self.peek();
            let known = matches!(
                word.text,
                "public"
                    | "private"
                    | "protected"
                    | "readonly"
                    | "override"
                    | "abstract"
                    | "declare"
                    | "static"
                    | "accessor"
            );
            if !known || follows_name(&next) || (next.on_new_line && word.text != "static") {
                return Ok(modifiers);
            }
            match word.text {
                "static" => modifiers.is_static = true,
                "accessor" => return fail("accessor fields are not supported", word.start),
                text => {
                    modifiers.no_member |= matches!(text, "abstract" | "declare");
                    modifiers.erased.push((word.start, word.end()));
                }
            }
            self.bump()?;
        }
    }

    /// `[key: string]: T`
    fn index_signature(&mut self, start: usize, mark: &Mark<'a>) -> Parsed<()> {
        self.expect("[")?;
        self.identifier()?;
        self.expect(":")?;
        self.ty()?;
        self.expect("]")?;
        if self.eat(":")? {
            self.ty()?;
        }
        self.eat(";")?;
        self.erase_member(start, mark);
        Ok(())
    }

    /// Blanks a member, but for a semicolon that ends the one before.
    fn erase_member(&mut self, start: usize, mark: &Mark<'a>) {
        self.forget(mark);
        self.edits.blank(start, self.previous_end, true);
    }

    /// Whether it had a body.
    fn constructor(&mut self, class_start: usize, derived: bool) -> Parsed<bool> {
        let calls = self.super_calls.len();
        let mut properties = Vec::new();
        let body = self.function_with(false, false, Some(&mut properties))?;
        let calls: Vec<SuperCall> = self.super_calls.drain(calls..).collect();
        if let Some(body) = body
            && !properties.is_empty()
        {
            self.set_properties(
                class_start,
                body,
                &properties,
                if derived { &calls } else { &[] },
            );
        }
        Ok(body.is_some())
    }

    /// Makes the fields of parameter properties, and sets them first thing in the constructor or
    /// after its calls of `super`.
    fn set_properties(
        &mut self,
        class_start: usize,
        body: Body,
        properties: &[ParameterProperty<'a>],
        calls: &[SuperCall],
    ) {
        let list = |separator: &str, text: fn(&str) -> String| {
            let all: Vec<_> = properties
                .iter()
                .map(|property| text(property.name))
                .collect();
            all.join(separator)
        };
        let fields = list(" ", |name| format!("{name};"));
        self.edits.insert(class_start, format!(" {fields}"));
        let set = |name: &str| format!("this.{name} = {name}");
        if calls.is_empty() {
            let ended = self.source[..body.start].ends_with(['{', ';']);
            let before = if ended { " " } else { "; " };
            self.edits
                .insert(body.start, format!("{before}{};", list("; ", set)));
        }
        for call in calls {
            if call.alone {
                self.edits
                    .insert(call.end, format!(", {}", list(", ", set)));
            } else {
                self.edits.insert(call.start, "(");
                self.edits
                    .insert(call.end, format!(", {}, this)", list(", ", set)));
            }
        }
    }
}
