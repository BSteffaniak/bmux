//! Imports and exports, and which of them are types.
//!
//! One file does not say whether a name it imports is a type. As `tsc` does, a name that only
//! types use is taken for one.

use std::collections::BTreeSet;

use crate::class::ClassRole;
use crate::lexer::{Kind, Token};
use crate::parser::{Mark, Parsed, Parser, ScopeKind};
use crate::statement::Declaration;

/// A part of an import or export that can be left out.
#[derive(Debug)]
struct Name<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

/// A statement that can be left out.
#[derive(Debug)]
struct Whole {
    start: usize,
    end: usize,
    /// The next statement would go on with the one before.
    semicolon: bool,
}

#[derive(Debug)]
struct Import<'a> {
    whole: Whole,
    names: Vec<Name<'a>>,
    /// Names it says are types.
    types: Vec<(usize, usize)>,
}

/// `import a = b.c`
#[derive(Debug)]
struct Alias<'a> {
    whole: Whole,
    name: &'a str,
    /// The first name of what it stands for, unless that is a `require`.
    target: Option<&'a str>,
}

#[derive(Debug, Default)]
pub struct Modules<'a> {
    imports: Vec<Import<'a>>,
    aliases: Vec<Alias<'a>>,
    exports: Vec<Name<'a>>,
    default_exports: Vec<(&'a str, Whole)>,
    types: BTreeSet<&'a str>,
    /// Values that are declared outside of any block.
    values: BTreeSet<&'a str>,
    /// Those that are declared in one.
    inner_values: BTreeSet<&'a str>,
}

impl<'a> Modules<'a> {
    pub fn declare_type(&mut self, name: &'a str) {
        self.types.insert(name);
    }

    pub fn declare_value(&mut self, name: &'a str, at_top: bool) {
        if at_top {
            self.values.insert(name);
        } else {
            self.inner_values.insert(name);
        }
    }

    pub fn is_type(&self, name: &str) -> bool {
        self.types.contains(name) && !self.values.contains(name)
    }

    /// Whether `import a = b.c` is for a type, where `b` is `target`.
    fn is_alias_of_type(&self, target: Option<&str>) -> bool {
        target.is_some_and(|name| self.is_type(name) && !self.inner_values.contains(name))
    }
}

impl<'a> Parser<'a> {
    fn whole(&self, start: usize) -> Whole {
        Whole {
            start,
            end: self.previous_end,
            semicolon: self.starts_like_an_operator(),
        }
    }

    pub fn import(&mut self, start: usize, mark: &Mark<'a>) -> Parsed<bool> {
        self.is_module |= !self.context.ambient;
        self.bump()?;
        if self.token.kind == Kind::String {
            self.module_name()?;
            return Ok(true);
        }
        let only_types = self.at_word("type") && {
            let (next, lexer) = self.lexer.peek();
            next.is("{")
                || next.is("*")
                || (next.kind == Kind::Name
                    && (next.text != "from" || {
                        let third = lexer.peek().0;
                        third.is_word("from") || third.is("=")
                    }))
        };
        if only_types {
            self.bump()?;
        }
        let mut comma = None;
        let mut names = Vec::new();
        let mut types = Vec::new();
        if self.token.is_identifier() {
            let name = self.bump()?;
            if self.at("=") {
                let target = self.alias_value()?;
                if only_types {
                    self.modules.declare_type(name.text);
                    self.erase_statement(start, mark);
                } else {
                    self.add_alias(start, name.text, target);
                }
                return Ok(!only_types);
            }
            comma = Some(self.token.start);
            self.eat(",")?;
            names.push(self.name_from(name));
        }
        if self.at("*") {
            let star = self.token.start;
            self.bump()?;
            if !self.eat_word("as")? {
                return self.expected("'as'");
            }
            let name = self.identifier()?;
            names.push(Name {
                text: name.text,
                // No comma may stay after the name before it.
                start: comma.unwrap_or(star),
                end: self.previous_end,
            });
        } else if self.eat("{")? {
            while !self.at("}") {
                let start = self.token;
                let is_type = self.eat_type_mark()?;
                let imported = self.module_export_name()?;
                let name = if self.eat_word("as")? {
                    self.identifier()?
                } else {
                    imported
                };
                let more = self.eat(",")?;
                if is_type {
                    self.modules.declare_type(name.text);
                    types.push((start.start, self.previous_end));
                } else {
                    names.push(Name {
                        text: name.text,
                        ..self.name_from(start)
                    });
                }
                if !more {
                    break;
                }
            }
            self.expect("}")?;
        }
        if !self.eat_word("from")? {
            return self.expected("'from'");
        }
        self.module_name()?;
        if only_types {
            for name in &names {
                self.modules.declare_type(name.text);
            }
            self.erase_statement(start, mark);
            return Ok(false);
        }
        if !self.context.ambient {
            for name in &names {
                self.modules.declare_value(name.text, true);
            }
            let whole = self.whole(start);
            self.modules.imports.push(Import {
                whole,
                names,
                types,
            });
        }
        Ok(true)
    }

    /// The part of the source from `first` to the last token, named by `first`.
    const fn name_from(&self, first: Token<'a>) -> Name<'a> {
        Name {
            text: first.text,
            start: first.start,
            end: self.previous_end,
        }
    }

    /// The string of an import or export, and the end of its statement.
    fn module_name(&mut self) -> Parsed<()> {
        if self.token.kind != Kind::String {
            return self.expected("the name of a module");
        }
        self.bump()?;
        if self.at_word("with") || (self.at_word("assert") && !self.token.on_new_line) {
            self.bump()?;
            if !self.at("{") {
                return self.expected("'{'");
            }
            self.assignment()?;
        }
        self.semicolon()
    }

    /// A name in the braces of an import or export.
    fn module_export_name(&mut self) -> Parsed<Token<'a>> {
        if !matches!(self.token.kind, Kind::Name | Kind::String) {
            return self.expected("a name");
        }
        self.bump()
    }

    /// Reads the `type` of `{ type A }`. It can also be a name, also before an `as`.
    fn eat_type_mark(&mut self) -> Parsed<bool> {
        let (second, lexer) = self.lexer.peek();
        let ends = |token: Token<'a>| token.is(",") || token.is("}");
        let is_mark = self.at_word("type")
            && matches!(second.kind, Kind::Name | Kind::String)
            && (second.text != "as" || {
                let (third, lexer) = lexer.peek();
                ends(third) || (third.is_word("as") && !ends(lexer.peek().0))
            });
        if is_mark {
            self.bump()?;
        }
        Ok(is_mark)
    }

    /// `= a.b.c`, whose `a` it returns, or `= require("a")`.
    fn alias_value(&mut self) -> Parsed<Option<&'a str>> {
        self.expect("=")?;
        let mut target = None;
        if self.at_word("require") && self.peek().is("(") {
            self.assignment()?;
        } else {
            target = Some(self.identifier()?.text);
            while self.eat(".")? {
                if self.token.kind != Kind::Name {
                    return self.expected("a name");
                }
                self.bump()?;
            }
        }
        self.semicolon()?;
        Ok(target)
    }

    fn add_alias(&mut self, start: usize, name: &'a str, target: Option<&'a str>) {
        if self.context.ambient {
            return;
        }
        self.modules.declare_value(name, self.scopes.len() == 1);
        let whole = self.whole(start);
        self.modules.aliases.push(Alias {
            whole,
            name,
            target,
        });
    }

    /// `import a = b` after an `export`.
    fn exported_alias(&mut self, whole_start: usize, mark: &Mark<'a>) -> Parsed<Declaration<'a>> {
        let start = self.token;
        self.bump()?;
        let name = self.identifier()?.text;
        let target = self.alias_value()?;
        if self.modules.is_alias_of_type(target) {
            self.modules.declare_type(name);
            self.erase_statement(whole_start, mark);
            return Ok(Declaration::Erased);
        }
        if let Some(target) = target {
            self.references.push((target, usize::MAX));
        }
        self.edits.replace(start.start, start.end(), "const");
        self.declare(name);
        Ok(Declaration::Names {
            names: vec![name],
            change: false,
        })
    }

    /// Reads an export; whether it left any code.
    pub fn export(&mut self, start: usize, mark: &Mark<'a>) -> Parsed<bool> {
        self.is_module |= self.scope_kind() == ScopeKind::Top && !self.context.ambient;
        self.bump()?;
        if self.at("@") && self.class_decorators.is_empty() {
            self.class_decorators = self.decorators()?;
            let is_abstract = self.at_word("abstract") && self.peek().is_word("class");
            if !(is_abstract || self.at_word("class")) {
                return self.expected("a class");
            }
        }
        let next = self.peek();
        let declaration = if self.at_word("import") && next.kind == Kind::Name {
            if next.text == "type" && self.lexer.peek().1.peek().0.is_identifier() {
                return self.import(start, mark);
            }
            Some(self.exported_alias(start, mark)?)
        } else {
            self.declaration(start, mark, true)?
        };
        if let Some(declaration) = declaration {
            let Declaration::Names { names, change } = declaration else {
                return Ok(false);
            };
            if self.scope_kind() == ScopeKind::Namespace && !self.context.ambient {
                self.export_from_namespace(start, &names, change);
            }
            return Ok(true);
        }
        if self.scope_kind() == ScopeKind::Namespace && !self.context.ambient {
            return self.expected("a declaration");
        }
        if self.at("{") {
            if self.export_list()? {
                // All of it was types.
                self.erase_statement(start, mark);
                return Ok(false);
            }
            return Ok(true);
        }
        if self.eat("*")? {
            self.export_all()?;
            return Ok(true);
        }
        if self.eat("=")? {
            self.edits
                .replace(start, self.previous_end, "module.exports =");
            self.expression()?;
            self.semicolon()?;
            return Ok(true);
        }
        if self.eat_word("default")? {
            return self.export_default(start, mark);
        }
        if self.at_word("type") && (next.is("{") || next.is("*")) {
            self.bump()?;
            if self.eat("*")? {
                self.export_all()?;
            } else {
                self.export_list()?;
            }
            self.modules.exports.retain(|name| name.start < start);
            self.erase_statement(start, mark);
            return Ok(false);
        }
        if self.at_word("as") && next.is_word("namespace") {
            self.bump()?;
            self.bump()?;
            self.identifier()?;
            self.semicolon()?;
            self.erase_statement(start, mark);
            return Ok(false);
        }
        self.unexpected()
    }

    /// The rest of `export * as a from "b"`.
    fn export_all(&mut self) -> Parsed<()> {
        if self.eat_word("as")? {
            self.module_export_name()?;
        }
        if !self.eat_word("from")? {
            return self.expected("'from'");
        }
        self.module_name()
    }

    /// Reads `{ a, type b } from "c"`; whether it can be left out.
    fn export_list(&mut self) -> Parsed<bool> {
        self.expect("{")?;
        let mut names = Vec::new();
        let mut had_type = false;
        while !self.at("}") {
            let start = self.token.start;
            let is_type = self.eat_type_mark()?;
            let name = self.module_export_name()?;
            if self.eat_word("as")? {
                self.module_export_name()?;
            }
            let more = self.eat(",")?;
            if is_type {
                had_type = true;
                self.erase(start);
            } else {
                names.push(Name {
                    text: name.text,
                    start,
                    end: self.previous_end,
                });
            }
            if !more {
                break;
            }
        }
        self.expect("}")?;
        let only_types = had_type && names.is_empty() && !self.options.keep_unused_imports;
        if self.eat_word("from")? {
            self.module_name()?;
            return Ok(only_types);
        }
        if !self.context.ambient {
            for name in &names {
                self.references.push((name.text, usize::MAX));
            }
            self.modules.exports.extend(names);
        }
        self.semicolon()?;
        Ok(only_types)
    }

    fn export_default(&mut self, start: usize, mark: &Mark<'a>) -> Parsed<bool> {
        let next = self.peek();
        let is_declaration = match self.token.text {
            "interface" => next.is_identifier() && !next.on_new_line,
            "async" => next.is_word("function") && !next.on_new_line,
            "function" => true,
            _ => false,
        };
        let end = self.previous_end;
        if self.at("@") {
            self.class_decorators = self.decorators()?;
            if !(self.at_word("class") || self.at_word("abstract") && self.peek().is_word("class"))
            {
                return self.expected("a class");
            }
        }
        if self.at_word("class") || self.at_word("abstract") && self.peek().is_word("class") {
            let at = self.token.start;
            if self.eat_word("abstract")? {
                self.erase(at);
            }
            if self.peek().is("{") || self.class_decorators.is_empty() {
                let first = self.class_decorators.first();
                let at = first.map_or(self.token.start, |decorator| decorator.at);
                self.class_name = Some(("\"default\"".to_owned(), at));
            }
            self.class_declaration(ClassRole::DefaultExport { start, end })?;
            self.eat(";")?;
            return Ok(true);
        }
        if is_declaration {
            let left = self.declaration(start, mark, true)?;
            return Ok(!matches!(left, Some(Declaration::Erased)));
        }
        let name = self.token;
        self.assignment()?;
        let is_name = name.is_identifier() && name.end() == self.previous_end;
        self.semicolon()?;
        if is_name && !self.context.ambient {
            let whole = self.whole(start);
            self.modules.default_exports.push((name.text, whole));
        }
        Ok(true)
    }

    /// Leaves out imports and exports of types, now that all uses are known.
    pub fn finish_modules(&mut self) {
        let modules = std::mem::take(&mut self.modules);
        for name in &modules.exports {
            if modules.is_type(name.text) {
                self.edits.blank(name.start, name.end, false);
            }
        }
        for (name, whole) in &modules.default_exports {
            if modules.is_type(name) {
                self.edits.blank(whole.start, whole.end, whole.semicolon);
            }
        }
        let keep = self.options.keep_unused_imports;
        let mut used: BTreeSet<&str> = std::mem::take(&mut self.references)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        for alias in modules.aliases.iter().rev() {
            let Whole {
                start,
                end,
                semicolon,
            } = alias.whole;
            let is_type = modules.is_alias_of_type(alias.target);
            if !is_type && (keep || used.contains(alias.name)) {
                used.extend(alias.target);
                self.edits.replace(start, start + "import".len(), "const");
            } else {
                self.edits.blank(start, end, semicolon);
            }
        }
        for import in &modules.imports {
            let Whole {
                start,
                end,
                semicolon,
            } = import.whole;
            let any_used = import.names.iter().any(|name| used.contains(name.text));
            let any_name = !(import.types.is_empty() && import.names.is_empty());
            if !keep && !any_used && any_name {
                self.edits.blank(start, end, semicolon);
                continue;
            }
            for (start, end) in &import.types {
                self.edits.blank(*start, *end, false);
            }
            for name in &import.names {
                if !keep && !used.contains(name.text) {
                    self.edits.blank(name.start, name.end, false);
                }
            }
        }
    }
}
