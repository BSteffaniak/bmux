//! Classes.

use std::rc::Rc;

use crate::decorators::Decorator;
use crate::function::{Body, ParameterProperty, Signature};
use crate::lexer::{Kind, Token};
use crate::parser::{Context, Mark, Parsed, Parser, SuperCall, fail};

/// Where a class is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassRole {
    /// A statement, maybe with an `export` at `start`.
    Declaration {
        start: Option<usize>,
    },
    /// After the `export default` from `start` to `end`.
    DefaultExport {
        start: usize,
        end: usize,
    },
    Expression,
}

/// `a.#b` or `#b in a`.
#[derive(Debug, Clone, Copy)]
pub struct PrivateUse<'a> {
    pub name: &'a str,
    /// Where the `a` starts.
    pub start: usize,
    /// Where it ends: at the dot.
    pub end: usize,
    pub follows: Follows,
}

/// What the `a` of a [`PrivateUse`] comes after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Follows {
    /// `#b in`
    In,
    New,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    Method,
    Getter,
    Setter,
    Field,
    /// A field with `accessor`.
    Accessor,
    StaticBlock,
}

/// A member that decorators or the kind of fields may change.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // Each stands for a word.
pub struct Member<'a> {
    pub kind: MemberKind,
    /// Where it starts, with its decorators.
    pub start: usize,
    pub decorators: Vec<Decorator>,
    pub is_static: bool,
    pub is_async: bool,
    pub is_generator: bool,
    /// Where `static`, `async`, `get`, `set`, `accessor` and `*` are.
    pub words: Vec<(usize, usize)>,
    pub name: Token<'a>,
    pub name_end: usize,
    pub ty: Option<(usize, usize)>,
    /// Where the `=` is.
    pub equals: Option<usize>,
    /// Where it ends, without a semicolon.
    pub end: usize,
    pub signature: Option<Signature>,
    /// It has no code of its own: `declare a`.
    pub is_declared: bool,
}

/// The constructor with parameters that are properties.
#[derive(Debug)]
pub struct Properties<'a> {
    pub body: Body,
    pub names: Vec<ParameterProperty<'a>>,
    pub super_calls: Vec<SuperCall>,
}

/// A class while it is read.
#[derive(Debug)]
pub struct Class<'a> {
    pub role: ClassRole,
    /// Where its `class` is.
    pub start: usize,
    pub name: Option<Token<'a>>,
    /// The name it gets from what it is the value of, as code.
    pub given_name: Option<String>,
    pub decorators: Vec<Decorator>,
    /// Where its type parameters are.
    pub parameters: Option<(usize, usize)>,
    pub derived: bool,
    /// After its `{`.
    pub open: usize,
    /// Its `}`.
    pub close: usize,
    /// Those that may change.
    pub members: Vec<Member<'a>>,
    pub properties: Option<Properties<'a>>,
    /// The names of its private members, if they are of interest, and whether they are static.
    pub private_names: Vec<(&'a str, bool)>,
    /// The parameters of its constructor, if that has a body.
    pub constructor: Option<Signature>,
    /// How many names were used before it.
    pub references: usize,
    /// What the names start with that it needs, if that is known.
    pub prefix: Option<String>,
}

impl<'a> Member<'a> {
    const fn new(kind: MemberKind, start: usize, name: Token<'a>) -> Self {
        Self {
            kind,
            start,
            decorators: Vec::new(),
            is_static: false,
            is_async: false,
            is_generator: false,
            words: Vec::new(),
            name,
            name_end: start,
            ty: None,
            equals: None,
            end: start,
            signature: None,
            is_declared: false,
        }
    }

    pub const fn is_field(&self) -> bool {
        matches!(self.kind, MemberKind::Field | MemberKind::Accessor)
    }

    pub const fn has_decorators(&self) -> bool {
        !self.decorators.is_empty()
    }
}

/// What is before the name of a member.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // Each stands for a word.
struct Modifiers {
    /// Where those are that only the type checker reads.
    erased: Vec<(usize, usize)>,
    words: Vec<(usize, usize)>,
    /// What the words make of it. A method may still turn out to be a field.
    kind: MemberKind,
    /// `abstract` or `declare`: there is no member.
    no_member: bool,
    is_static: bool,
    is_async: bool,
    is_generator: bool,
}

/// Whether `next` goes on with a member whose name was before it. Then that was no modifier.
fn follows_name(next: &Token<'_>) -> bool {
    match next.kind {
        Kind::End => true,
        Kind::Punctuator => {
            matches!(
                next.text,
                "(" | "<" | "=" | ";" | "," | "}" | "?" | "!" | ":"
            ) || (next.is("@") && next.on_new_line)
        }
        _ => false,
    }
}

impl<'a> Parser<'a> {
    /// A class from its `class`. Its name, if it has one.
    pub fn class(&mut self, role: ClassRole) -> Parsed<Option<Token<'a>>> {
        let decorators = std::mem::take(&mut self.class_decorators);
        let start = self.token.start;
        let first = decorators.first().map_or(start, |decorator| decorator.at);
        let given = self.class_name.take_if(|(_, at)| *at == first);
        let is_wrapped = !decorators.is_empty() && !self.has_legacy_decorators();
        let mut class = Class {
            role,
            start,
            name: None,
            given_name: given.map(|(name, _)| name),
            prefix: is_wrapped.then(|| self.names.next_class(self.source)),
            decorators,
            parameters: None,
            derived: false,
            open: 0,
            close: 0,
            members: Vec::new(),
            properties: None,
            private_names: Vec::new(),
            constructor: None,
            references: self.references.len(),
        };
        let suspends = self.suspends.len();
        let private_uses = self.private_uses.len();
        let notes_private = std::mem::replace(&mut self.notes_private, is_wrapped);
        self.notes_private |= notes_private;
        self.bump()?;
        let is_clause = self.at_word("implements") && self.peek().kind == Kind::Name;
        let name = if self.token.is_identifier() && !is_clause {
            Some(self.bump()?)
        } else {
            None
        };
        class.name = name;
        let angle = self.token.start;
        self.erase_type_parameters()?;
        if self.previous_end > angle {
            class.parameters = Some((angle, self.previous_end));
        }
        class.derived = self.eat_word("extends")?;
        if class.derived {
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
        class.open = self.previous_end;
        while !self.at("}") {
            if !self.eat(";")? {
                self.member(&mut class)?;
            }
        }
        self.context = before;
        class.close = self.token.start;
        self.expect("}")?;
        self.finish_class(class, suspends, private_uses)?;
        self.notes_private = notes_private;
        Ok(name)
    }

    /// What `this` is called in the first values of the static fields of `class`.
    fn name_of_this(class: &Class<'a>) -> Option<Rc<str>> {
        let prefix = class.prefix.as_ref()?;
        Some(format!("{prefix}t").into())
    }

    fn static_block(&mut self, class: &mut Class<'a>, first: Option<&Decorator>) -> Parsed<()> {
        if let Some(decorator) = first {
            return fail("decorators cannot be on a static block", decorator.at);
        }
        let start = self.bump()?.start;
        let this = std::mem::replace(&mut self.this_name, Self::name_of_this(class));
        let body = self.token;
        self.function_body()?;
        self.this_name = this;
        class.members.push(Member {
            is_static: true,
            name_end: body.end(),
            end: self.previous_end,
            ..Member::new(MemberKind::StaticBlock, start, body)
        });
        Ok(())
    }

    /// Reads the words before the name of a method that are none of a field: `async`, `get`.
    fn words_of_method(&mut self, modifiers: &mut Modifiers) -> Parsed<()> {
        let first = self.token;
        let next = self.peek();
        if modifiers.kind == MemberKind::Accessor {
            return Ok(());
        }
        if matches!(first.text, "get" | "set") && !follows_name(&next) {
            modifiers.kind = if first.text == "get" {
                MemberKind::Getter
            } else {
                MemberKind::Setter
            };
        } else if first.is_word("async") && !next.on_new_line && !follows_name(&next) {
            modifiers.is_async = true;
        } else if !first.is("*") {
            return Ok(());
        }
        modifiers.words.push((first.start, first.end()));
        self.bump()?;
        let star = self.token;
        modifiers.is_generator = first.is("*") || self.eat("*")?;
        if modifiers.is_generator && !first.is("*") {
            modifiers.words.push((star.start, star.end()));
        }
        Ok(())
    }

    fn member(&mut self, class: &mut Class<'a>) -> Parsed<()> {
        let first_start = self.token.start;
        let decorators = self.decorators()?;
        let start = self.token.start;
        let mark = self.mark();
        if self.at_word("static") && self.peek().is("{") {
            return self.static_block(class, decorators.first());
        }
        let mut modifiers = self.modifiers()?;
        if self.at("@") {
            return fail(
                "decorators come before all words of a member",
                self.token.start,
            );
        }
        if self.at("[") {
            let (next, lexer) = self.lexer.peek();
            if next.kind == Kind::Name && lexer.peek().0.is(":") {
                if let Some(decorator) = decorators.first() {
                    return fail("decorators need a member after them", decorator.at);
                }
                return self.index_signature(start, &mark);
            }
        }
        let first = self.token;
        self.words_of_method(&mut modifiers)?;
        let name = self.token;
        self.property_name()?;
        if self.notes_private && name.kind == Kind::Private {
            class.private_names.push((name.text, modifiers.is_static));
        }
        let mut member = Member {
            decorators,
            is_static: modifiers.is_static,
            is_async: modifiers.is_async,
            is_generator: modifiers.is_generator,
            words: std::mem::take(&mut modifiers.words),
            name_end: self.previous_end,
            ..Member::new(modifiers.kind, first_start, name)
        };
        let optional = self.token.start;
        let marked = self.eat("?")? || (!self.token.on_new_line && self.eat("!")?);
        if marked && !self.at(":") {
            self.erase(optional);
        }
        let has_member = if self.at("(") || self.at("<") {
            self.method(class, &mut member)?
        } else {
            self.field(class, &mut member, optional)?;
            true
        };
        member.end = self.previous_end;
        if member.is_field() || !has_member {
            let ends = self.at("}") || self.token.on_new_line || self.token.kind == Kind::End;
            if !self.eat(";")? && !ends {
                return self.expected("';'");
            }
        }
        member.is_declared = modifiers.no_member || !has_member;
        let is_declared = member.is_declared;
        self.keep_member(class, member, start)?;
        if is_declared {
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

    /// Goes on after the name of a field. Its type starts at `colon`, or a mark before that.
    fn field(&mut self, class: &Class<'a>, member: &mut Member<'a>, colon: usize) -> Parsed<()> {
        let is_accessor = matches!(member.kind, MemberKind::Getter | MemberKind::Setter);
        if is_accessor || member.is_async || member.is_generator {
            return self.expected("'('");
        }
        if member.kind == MemberKind::Method {
            member.kind = MemberKind::Field;
        }
        if self.annotation(Some(colon))? {
            member.ty = Some((colon, self.previous_end));
        }
        if self.at("=") {
            member.equals = Some(self.token.start);
            self.bump()?;
            self.names_class(member.name);
            let own = Self::name_of_this(class).filter(|_| member.is_static);
            let this = std::mem::replace(&mut self.this_name, own);
            self.assignment()?;
            self.this_name = this;
        }
        Ok(())
    }

    /// Goes on after the name of a method. Whether it has a body.
    fn method(&mut self, class: &mut Class<'a>, member: &mut Member<'a>) -> Parsed<bool> {
        if member.kind == MemberKind::Accessor {
            return self.expected("a field after 'accessor'");
        }
        let name = member.name;
        let is_plain = member.kind == MemberKind::Method
            && !(member.is_static || member.is_async || member.is_generator);
        let is_constructor = is_plain
            && matches!(
                name.text,
                "constructor" | "'constructor'" | "\"constructor\""
            );
        if self.has_legacy_decorators() {
            self.signature = Some(Signature::default());
        }
        if is_constructor {
            if let Some(decorator) = member.decorators.first() {
                return fail("a constructor cannot have decorators", decorator.at);
            }
            return self.constructor(class);
        }
        if member.is_static && name.kind == Kind::Private {
            self.method_this = class.prefix.as_ref().map(|prefix| {
                // It is called on the class itself.
                format!("{prefix}c.seen(this)").into()
            });
        }
        let body = self.function(member.is_async, member.is_generator)?;
        member.signature = self.signature.take();
        Ok(body.is_some())
    }

    /// Keeps a member that decorators or the kind of fields may change.
    fn keep_member(&self, class: &mut Class<'a>, member: Member<'a>, start: usize) -> Parsed<()> {
        let is_legacy = self.has_legacy_decorators();
        let signature = member.signature.as_ref();
        let has_decorators =
            member.has_decorators() || signature.is_some_and(Signature::has_decorators);
        let may_be_declared = is_legacy && member.kind == MemberKind::Field;
        if member.is_declared && has_decorators && !may_be_declared {
            let at = member.decorators.first();
            let at = at.map_or(start, |decorator| decorator.at);
            return fail("decorators need a member that has code", at);
        }
        // The types of getters and setters also count for each other.
        let is_accessor = matches!(member.kind, MemberKind::Getter | MemberKind::Setter);
        let is_field = member.is_field() && !member.is_declared;
        if has_decorators || is_field || (is_accessor && is_legacy) {
            class.members.push(member);
        }
        Ok(())
    }

    fn modifiers(&mut self) -> Parsed<Modifiers> {
        let mut modifiers = Modifiers {
            erased: Vec::new(),
            words: Vec::new(),
            kind: MemberKind::Method,
            no_member: false,
            is_static: false,
            is_async: false,
            is_generator: false,
        };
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
                "static" => {
                    modifiers.is_static = true;
                    modifiers.words.push((word.start, word.end()));
                }
                "accessor" => {
                    modifiers.kind = MemberKind::Accessor;
                    modifiers.words.push((word.start, word.end()));
                }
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
    fn constructor(&mut self, class: &mut Class<'a>) -> Parsed<bool> {
        let calls = self.super_calls.len();
        let mut properties = Vec::new();
        let body = self.function_with(false, false, Some(&mut properties))?;
        let calls: Vec<SuperCall> = self.super_calls.drain(calls..).collect();
        let signature = self.signature.take();
        if let Some(body) = body {
            class.constructor = signature;
            if !properties.is_empty() {
                class.properties = Some(Properties {
                    body,
                    names: properties,
                    super_calls: if class.derived { calls } else { Vec::new() },
                });
            }
        }
        Ok(body.is_some())
    }

    /// Sets parameter properties first thing in the constructor or after its calls of `super`,
    /// and does what is in `then` after that.
    pub fn set_properties(
        &mut self,
        properties: &Properties<'a>,
        before: &[String],
        then: &[String],
    ) {
        let names = properties.names.iter();
        let set = names.map(|property| format!("this.{0} = {0}", property.name));
        let steps = before.iter().cloned().chain(set);
        let steps: Vec<String> = steps.chain(then.iter().cloned()).collect();
        if properties.super_calls.is_empty() {
            let start = properties.body.start;
            let ended = self.source[..start].ends_with(['{', ';']);
            let before = if ended { " " } else { "; " };
            self.edits
                .insert(start, format!("{before}{};", steps.join("; ")));
        }
        let steps = steps.join(", ");
        for call in &properties.super_calls {
            if call.alone {
                self.edits.insert(call.end, format!(", {steps}"));
            } else {
                self.edits.insert(call.start, "(");
                self.edits.insert(call.end, format!(", {steps}, this)"));
            }
        }
    }
}
