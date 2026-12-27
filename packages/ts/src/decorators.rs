//! Decorators, which become calls of functions that go before the code.

use std::fmt::Write as _;

use crate::edit::Part;
use crate::parser::{Parsed, Parser, fail};

/// The functions for the decorators of JavaScript. `n` is how many members have any, and `c` what
/// decorates the class.
const STANDARD: &str = include_str!("decorators/standard.js");

/// The functions for those of `experimentalDecorators`.
const LEGACY: &str = include_str!("decorators/legacy.js");

/// `@a`, where its expression is.
#[derive(Debug, Clone, Copy)]
pub struct Decorator {
    pub at: usize,
    pub start: usize,
    pub end: usize,
    member: Option<Callee>,
}

/// What the functions are called in this source.
#[derive(Debug, Default)]
pub struct DecoratorNames {
    prefix: Option<String>,
    /// How many classes have names of their own.
    classes: usize,
    /// Variables that all classes share.
    pub variables: Vec<String>,
    /// Whether the source has names that end as those that `accessor` makes.
    has_storage: Option<bool>,
    pub standard: bool,
    pub legacy: bool,
}

impl DecoratorNames {
    /// What all names start with that decorators need. The source has none that does.
    pub fn prefix(&mut self, source: &str) -> &str {
        self.prefix.get_or_insert_with(|| {
            let mut prefix = "_d".to_owned();
            while source.contains(&prefix) {
                prefix.push('_');
            }
            prefix
        })
    }

    /// The private name for the value of an `accessor`, unless the source has such names.
    pub fn storage(&mut self, source: &str, name: &str) -> Option<String> {
        const END: &str = "_accessor_storage";
        let find = || source.contains(END);
        let is_taken = *self.has_storage.get_or_insert_with(find);
        (!is_taken).then(|| format!("#{name}{END}"))
    }

    /// A prefix that no other class has.
    pub fn next_class(&mut self, source: &str) -> String {
        self.classes += 1;
        let number = self.classes;
        format!("{}{number}", self.prefix(source))
    }

    /// A new variable that all classes can see.
    pub fn variable(&mut self, source: &str) -> String {
        let number = self.variables.len();
        let name = format!("{}v{number}", self.prefix(source));
        self.variables.push(name.clone());
        name
    }
}

/// A decorator that is `a.b` or `(a[b])`, so is called on the `a`.
#[derive(Debug, Clone, Copy)]
struct Callee {
    start: usize,
    /// Where the `.b` starts.
    member: usize,
    end: usize,
}

impl Parser<'_> {
    /// Whether decorators are those of `experimentalDecorators`.
    pub fn has_legacy_decorators(&self) -> bool {
        let options = self.options.decorators.as_ref();
        options.is_some_and(|options| options.legacy)
    }

    /// Reads decorators, if there are any.
    pub fn decorators(&mut self) -> Parsed<Vec<Decorator>> {
        let mut decorators = Vec::new();
        while self.at("@") {
            let at = self.token.start;
            if self.is_javascript() {
                return fail("decorators need a .ts or .tsx file", at);
            }
            if self.options.decorators.is_none() {
                return Err(crate::SyntaxError {
                    has_decorators: true,
                    ..crate::SyntaxError::new("decorators need their settings".into(), at)
                });
            }
            self.bump()?;
            let start = self.token.start;
            let notes = std::mem::replace(&mut self.notes_private, true);
            let callee = self.inside(|parser| parser.decorator(false))?;
            self.notes_private = notes;
            decorators.push(Decorator {
                at,
                start,
                end: self.previous_end,
                member: callee,
            });
        }
        Ok(decorators)
    }

    /// `a.b(c)`, or any expression in parentheses. Outside of those it has no `[a]`, since that
    /// is the name of a member.
    fn decorator(&mut self, in_parentheses: bool) -> Parsed<Option<Callee>> {
        self.check_depth()?;
        let start = self.token.start;
        let mut callee = None;
        let mut is_new = false;
        while self.at_word("new") && !self.peek().is(".") {
            is_new = true;
            self.bump()?;
        }
        if self.at("(") && !self.no_type_arguments.contains(&start) {
            let mark = self.mark();
            self.bump()?;
            match self.decorator(true) {
                Ok(inner) if self.at(")") => {
                    callee = inner;
                    self.bump()?;
                }
                _ => {
                    self.go_back(&mark);
                    // It is not tried once more in what is around it.
                    self.no_type_arguments.insert(start);
                    self.bump()?;
                    self.expression()?;
                    self.expect(")")?;
                }
            }
        } else if self.at("(") {
            self.bump()?;
            self.expression()?;
            self.expect(")")?;
        } else {
            self.primary()?;
        }
        loop {
            if self.at(".") {
                let dot = self.token.start;
                self.bump()?;
                self.note_private(start, dot);
                self.member_name()?;
                callee = (!is_new).then_some(Callee {
                    start,
                    member: dot,
                    end: self.previous_end,
                });
            } else if in_parentheses && self.at("[") {
                let member = self.token.start;
                self.bump()?;
                self.inside(Self::expression)?;
                self.expect("]")?;
                callee = (!is_new).then_some(Callee {
                    start,
                    member,
                    end: self.previous_end,
                });
            } else if self.at("(") {
                self.arguments()?;
                callee = None;
            } else if self.at("!") && !self.token.on_new_line {
                let start = self.token.start;
                self.bump()?;
                self.erase(start);
            } else if !(self.at_open_angle() && self.guess_type_arguments()) {
                return Ok(callee);
            }
        }
    }

    /// The expression of a decorator with what it is called on, as its class sees it.
    pub fn bind_decorator(&mut self, decorator: &Decorator, receiver: &str) {
        if let Some(callee) = decorator.member {
            self.edits.insert(callee.start, format!("({receiver} = "));
            self.edits.insert(callee.member, ")");
            self.edits.insert(callee.end, format!(".bind({receiver})"));
        }
    }

    /// Puts the functions that were used before the first statement.
    pub fn add_decorator_functions(&mut self, at: usize) {
        if !(self.names.standard || self.names.legacy) {
            return;
        }
        let prefix = self.names.prefix(self.source).to_owned();
        let mut text = String::new();
        for (used, name, code) in [
            (self.names.standard, "s", STANDARD),
            (self.names.legacy, "l", LEGACY),
        ] {
            if used {
                let code: Vec<_> = code
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.starts_with("//"))
                    .collect();
                let _ = write!(text, "var {prefix}{name} = {} ", code.join(" "));
            }
        }
        for name in &self.names.variables {
            let _ = write!(text, "var {name}; ");
        }
        self.edits.insert_first(at, text);
    }

    /// Text and parts of the source as they come at one place.
    pub fn put(&mut self, at: usize, parts: Vec<Part>) {
        self.edits.parts(at, parts);
    }
}
