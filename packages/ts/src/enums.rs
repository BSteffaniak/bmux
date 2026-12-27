//! Enums, which become objects.

use std::collections::BTreeMap;

use crate::constant::{Value, evaluate};
use crate::lexer::Kind;
use crate::parser::{KnownEnum, Parsed, Parser, ScopeKind, fail};
use crate::statement::Declaration;

/// A string's source without the line ends it may have, which mean nothing after a backslash.
fn on_one_line(string: &str) -> String {
    string
        .replace("\\\r\n", "")
        .replace("\\\n", "")
        .replace("\\\r", "")
        .replace("\\\u{2028}", "")
        .replace("\\\u{2029}", "")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

impl<'a> Parser<'a> {
    /// The code before and in the last parentheses of the function that fills an enum or a
    /// namespace: `var A;` and `A || (A = {})`.
    pub fn object_parts(&mut self, name: &'a str, exported: bool) -> (String, String) {
        let kind = self.scope_kind();
        let exists = self.declare(name);
        let declaration = match kind {
            _ if exists => ";".to_owned(),
            ScopeKind::Top if exported => format!("export var {name};"),
            ScopeKind::Top => format!("var {name};"),
            _ => format!("let {name};"),
        };
        let object = match self.path.last() {
            Some(outer) if exported && kind == ScopeKind::Namespace => {
                self.exported.insert((self.path.clone(), name), false);
                format!("{name} = {outer}$ns.{name} || ({outer}$ns.{name} = {{}})")
            }
            _ => format!("{name} || ({name} = {{}})"),
        };
        (declaration, object)
    }

    /// An enum from its `const` or `enum`.
    pub fn enumeration(&mut self, start: usize, exported: bool) -> Parsed<Declaration<'a>> {
        self.eat_word("const")?;
        self.bump()?;
        let name = self.identifier()?.text;
        self.expect("{")?;
        let (declaration, object) = self.object_parts(name, exported);
        self.edits.replace(
            start,
            self.previous_end,
            format!("{declaration}(function ({name}) {{"),
        );
        self.enums.push(KnownEnum {
            name,
            members: BTreeMap::new(),
        });
        let mut next = Some(0.0);
        while !self.at("}") {
            next = match self.enum_member(name, next)? {
                Some(Value::Number(number)) => Some(number + 1.0),
                _ => None,
            };
            let end = self.token;
            if !self.eat(",")? {
                break;
            }
            self.edits.replace(end.start, end.end(), ";");
        }
        self.note_enum(name);
        let close = self.token.start;
        self.expect("}")?;
        self.edits
            .replace(close, self.previous_end, format!("}})({object});"));
        Ok(Declaration::Names {
            names: Vec::new(),
            change: false,
        })
    }

    /// Reads a member of the enum `name` that is `next` if it does not say what it is. Its value,
    /// if that is known.
    fn enum_member(&mut self, name: &'a str, next: Option<f64>) -> Parsed<Option<Value>> {
        let start = self.token.start;
        let in_brackets = self.eat("[")?;
        let member = self.token;
        let (quoted, key) = match member.kind {
            Kind::Name => (format!("\"{}\"", member.text), member.text),
            Kind::String => (
                on_one_line(member.text),
                &member.text[1..member.text.len() - 1],
            ),
            _ => return self.expected("the name of a member"),
        };
        self.bump()?;
        if in_brackets {
            self.expect("]")?;
        }
        let name_end = self.previous_end;
        let value = if self.eat("=")? {
            let from = self.token.start;
            let references = self.references.len();
            self.inside(Self::assignment)?;
            self.qualify_members(name, references);
            evaluate(&self.source[from..self.previous_end], &|of, member| {
                self.enum_value(of.unwrap_or(name), member)
            })
        } else if let Some(next) = next {
            Some(Value::Number(next))
        } else if self.context.ambient {
            None
        } else {
            return fail(
                "the member needs a value: the one before it has no number",
                start,
            );
        };
        let written = if self.previous_end > name_end {
            String::new()
        } else {
            match value {
                Some(Value::Number(number)) if number.is_infinite() => " = Infinity".to_owned(),
                Some(Value::Number(number)) => format!(" = {number}"),
                _ => String::new(),
            }
        };
        let (before, after) = if value == Some(Value::Text) {
            (format!("{name}[{quoted}]"), written)
        } else {
            (
                format!("{name}[{name}[{quoted}]"),
                format!("{written}] = {quoted}"),
            )
        };
        self.edits.replace(start, name_end, before);
        self.edits.insert(self.previous_end, after);
        if let Some(known) = self.enums.last_mut() {
            known.members.insert(key, value);
        }
        Ok(value)
    }

    fn enum_value(&self, name: &str, member: &str) -> Option<Value> {
        let mut all = self.enums.iter().rev().filter(|known| known.name == name);
        *all.find_map(|known| known.members.get(member))?
    }

    /// Writes `A` as `E.A` where it is a member of the enum, in what was read since the reference
    /// at `from`.
    fn qualify_members(&mut self, name: &str, from: usize) {
        let enums = &self.enums;
        let edits = &mut self.edits;
        let is_member = |word: &str| {
            enums
                .iter()
                .any(|known| known.name == name && known.members.contains_key(word))
        };
        let mut index = 0;
        self.references.retain(|(word, at)| {
            index += 1;
            if index <= from || *at == usize::MAX || !is_member(word) {
                return true;
            }
            edits.insert(*at, format!("{name}."));
            false
        });
    }
}
