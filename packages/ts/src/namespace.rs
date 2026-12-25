//! Namespaces, which become functions that fill objects.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::lexer::Kind;
use crate::parser::{Mark, Parsed, Parser, ScopeKind, fail};
use crate::statement::Declaration;

impl<'a> Parser<'a> {
    /// A namespace from its keyword.
    pub fn namespace(
        &mut self,
        start: usize,
        mark: &Mark<'a>,
        exported: bool,
    ) -> Parsed<Declaration<'a>> {
        self.bump()?;
        if self.token.kind == Kind::String {
            // `declare module "a"`
            self.bump()?;
            if self.at("{") {
                self.statement()?;
            } else {
                self.semicolon()?;
            }
            return Ok(Declaration::Erased);
        }
        let depth = self.path.len();
        let scopes = self.scopes.len();
        loop {
            let name = self.identifier()?;
            self.path.push(name.text);
            self.push_scope(ScopeKind::Namespace);
            if !self.eat(".")? {
                break;
            }
        }
        self.expect("{")?;
        let open = self.previous_end;
        let references = self.references.len();
        let before = self.context;
        self.context.is_async = false;
        self.context.is_generator = false;
        let mut left_code = false;
        while !self.at("}") {
            left_code |= self.statement()?;
        }
        self.context = before;
        let earlier = if left_code && !before.ambient {
            self.earlier_names(depth, scopes, references)?
        } else {
            String::new()
        };
        while self.scopes.len() > scopes {
            self.pop_scope();
        }
        let names = self.path.split_off(depth);
        let close = self.token.start;
        self.expect("}")?;
        if !left_code || before.ambient {
            self.modules.declare_type(names[0]);
            self.erase_statement(start, mark);
            return Ok(Declaration::Erased);
        }
        let mut head = String::new();
        let mut ends = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let (declaration, object) = if index == 0 {
                self.object_parts(name, exported)
            } else {
                let outer = names[index - 1];
                let mut path = self.path.clone();
                path.extend(&names[..index]);
                self.exported.insert((path, name), false);
                (
                    format!("let {name};"),
                    format!("{name} = {outer}$ns.{name} || ({outer}$ns.{name} = {{}})"),
                )
            };
            let _ = write!(head, "{declaration}(function ({name}$ns) {{");
            ends.push(format!("}})({object});"));
        }
        self.edits.replace(start, open, head + &earlier);
        ends.reverse();
        self.edits.replace(close, self.previous_end, ends.concat());
        Ok(Declaration::Names {
            names: Vec::new(),
            change: false,
        })
    }

    /// Code that brings in what other blocks of the namespaces from `depth` on export, as far as
    /// it was used since the reference at `references`. The scopes of this block are those from
    /// `scopes` on.
    fn earlier_names(&self, depth: usize, scopes: usize, references: usize) -> Parsed<String> {
        let mut code = String::new();
        let mut seen = BTreeSet::new();
        for (name, at) in &self.references[references..] {
            if !seen.insert(name) {
                continue;
            }
            // The innermost namespace that has the name.
            for (index, scope) in self.scopes[scopes..].iter().enumerate().rev() {
                if scope.names.contains(name) {
                    break;
                }
                let path = &self.path[..=depth + index];
                let namespace = self.path[depth + index];
                match self.exported.get(&(path.to_vec(), *name)) {
                    Some(true) => {
                        return fail(
                            format!(
                                "'{name}' is of another block of the namespace: write '{}.{name}'",
                                path.join(".")
                            ),
                            if *at == usize::MAX {
                                self.token.start
                            } else {
                                *at
                            },
                        );
                    }
                    Some(false) => {
                        let _ = write!(code, "const {name} = {namespace}$ns.{name};");
                        break;
                    }
                    None => {}
                }
            }
        }
        Ok(code)
    }

    /// Makes names that a statement declared members of the namespace around it. The statement
    /// starts with its `export` at `start`.
    pub fn export_from_namespace(&mut self, start: usize, names: &[&'a str], change: bool) {
        let Some(namespace) = self.path.last().copied() else {
            return;
        };
        let mut before = String::new();
        let mut after = String::new();
        for name in names {
            self.exported.insert((self.path.clone(), name), change);
            if change {
                // The variable and the member have to stay the same.
                let _ = write!(
                    before,
                    "Object.defineProperty({namespace}$ns, \"{name}\", {{ get: () => {name}, \
                     set: ($value) => {{ {name} = $value; }}, enumerable: true, \
                     configurable: true }});"
                );
            } else {
                let _ = write!(after, "; {namespace}$ns.{name} = {name};");
            }
        }
        // Enums and namespaces have replaced it themselves.
        if !names.is_empty() {
            let end = start + "export".len();
            if before.is_empty() {
                self.edits.blank(start, end, false);
            } else {
                self.edits.replace(start, end, before);
            }
            self.edits.insert(self.previous_end, after);
        }
    }
}
