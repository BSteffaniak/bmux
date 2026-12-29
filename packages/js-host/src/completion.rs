//! What the text before the cursor of a prompt could go on with, found without running any of the
//! script's functions: no getter and no trap of a proxy.

use std::collections::BTreeSet;
use std::rc::Rc;

use bmux_js::arena::Arena;
use bmux_js::host::Rooted;
use bmux_js::inspect::Found;
use bmux_js::lexer::{Lexer, Punct, Token, TokenKind};
use bmux_js::unicode::{is_id_continue, is_id_start};
use bmux_js::value::Throw;
use bmux_js::{JsResult, Runtime, Value};

use crate::commonjs;
use crate::host::{Host, State, Stop};

/// Words after which a `/` begins a regular expression.
const BEFORE_VALUES: [&str; 16] = [
    "await",
    "case",
    "delete",
    "do",
    "else",
    "extends",
    "in",
    "instanceof",
    "new",
    "of",
    "return",
    "throw",
    "typeof",
    "void",
    "while",
    "yield",
];

/// Names that a word can go on as.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Completion {
    /// Where in the text the word begins.
    pub start: usize,
    /// The whole names, in order. All are identifiers, so nothing in them can change a terminal.
    pub names: Vec<String>,
}

/// What the host itself put into the global scope to make when it is first asked for. That may be
/// made for a completion: it runs nothing of a script.
#[derive(Default)]
pub struct Own {
    getters: Vec<Rooted>,
    /// Where `process` finds what is only loaded then.
    process: Option<Rooted>,
}

impl Own {
    /// What is there before any script ran.
    fn of(rt: &mut Runtime) -> Self {
        let roots = rt.root_table();
        let global = Value::Object(rt.global_object());
        let mut getters = Vec::new();
        for name in rt.own_names(&global) {
            if let Found::Getter(Some(getter)) = rt.own_property_quietly(&global, &name) {
                getters.push(roots.root(getter));
            }
        }
        let process = match rt.own_property_quietly(&global, "process") {
            Found::Value(process) => rt.prototype_quietly(&process),
            _ => None,
        };
        Self {
            getters,
            process: process.map(|process| roots.root(process)),
        }
    }

    fn has(&self, rt: &Runtime, getter: &Value) -> bool {
        self.getters
            .iter()
            .any(|own| rt.same_value(&own.value(), getter))
    }
}

/// Whose names are wanted.
#[derive(Debug, PartialEq, Eq)]
enum Of {
    /// The global scope's.
    Scope,
    /// Those of the value that such a path leads to: `a.b` is `a`, then `b`.
    Path(Vec<String>),
    /// Those of a string.
    Text,
}

impl Host {
    /// Makes this the host of a prompt. Has to come before any script runs, or [`Self::complete`]
    /// does not know the globals that are only made when a script asks for them.
    pub fn open_prompt(&mut self) {
        let made = self.guarded(|rt, state| {
            commonjs::define_globals(rt, state)?;
            Ok(Own::of(rt))
        });
        self.prompt.own = made.ok().map(Rc::new);
    }

    /// What the last word of `before`, the text in front of the cursor, can go on as: the names of
    /// the global scope, or after a dot the properties of what is before it. That is only looked
    /// up if it is a name, or names with dots between them, and never by calling a getter or a
    /// trap of a proxy.
    pub fn complete(&mut self, before: &str) -> Completion {
        let Some((of, start)) = asked(before) else {
            return Completion::default();
        };
        let word = &before[start..];
        let own = self.prompt.own.clone().unwrap_or_default();
        let found: Result<_, Stop> = self.guarded(|rt, state| {
            match names(
                &mut Walk {
                    rt,
                    state,
                    own: &own,
                },
                &of,
                word,
            ) {
                // Nobody asked for it, so nobody hears of it.
                Err(Throw::Value(_)) => Ok(BTreeSet::new()),
                found => Ok(found?),
            }
        });
        Completion {
            start,
            names: found.unwrap_or_default().into_iter().collect(),
        }
    }
}

struct Walk<'a> {
    rt: &'a mut Runtime,
    state: &'a Rc<State>,
    own: &'a Own,
}

impl Walk<'_> {
    /// Where the properties of `value` go on.
    fn next(&mut self, value: &Rooted) -> JsResult<Option<Rooted>> {
        let roots = self.rt.root_table();
        let Some(next) = self.rt.prototype_quietly(&value.value()) else {
            return Ok(None);
        };
        let own = self.own.process.as_ref();
        if !own.is_some_and(|own| self.rt.same_value(&own.value(), &next)) {
            return Ok(Some(roots.root(next)));
        }
        // This puts another in its place.
        self.state.builtin(self.rt, "process")?;
        let next = self.rt.prototype_quietly(&value.value());
        Ok(next.map(|next| roots.root(next)))
    }

    /// The value of the property `name`, if that is known without a call.
    fn property(&mut self, value: &Rooted, name: &str) -> JsResult<Option<Rooted>> {
        let roots = self.rt.root_table();
        let mut at = Some(value.clone());
        while let Some(holder) = at {
            match self.rt.own_property_quietly(&holder.value(), name) {
                Found::Value(value) => return Ok(Some(roots.root(value))),
                Found::Getter(Some(getter)) if self.own.has(self.rt, &getter) => {
                    let made = self.rt.call(&getter, &holder.value(), &[])?;
                    return Ok(Some(roots.root(made)));
                }
                Found::Getter(_) => return Ok(None),
                Found::Nothing => at = self.next(&holder)?,
            }
        }
        Ok(None)
    }

    fn global(&self) -> Rooted {
        let global = Value::Object(self.rt.global_object());
        self.rt.root_table().root(global)
    }

    fn variable(&mut self, name: &str) -> JsResult<Option<Rooted>> {
        if name == "this" {
            return Ok(Some(self.global()));
        }
        match self.rt.global_binding_quietly(name) {
            Some(Found::Value(value)) => Ok(Some(self.rt.root_table().root(value))),
            // It is not set yet.
            Some(_) => Ok(None),
            None => {
                let global = self.global();
                self.property(&global, name)
            }
        }
    }
}

fn names(walk: &mut Walk<'_>, of: &Of, word: &str) -> JsResult<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    let mut add = |names: Vec<String>| {
        let fitting = |name: &String| name.starts_with(word) && is_name(name);
        found.extend(names.into_iter().filter(fitting));
    };
    let mut at = match of {
        Of::Scope => {
            add(walk.rt.global_binding_names());
            Some(walk.global())
        }
        Of::Text => {
            let text = walk.rt.string_value("");
            Some(walk.rt.root_table().root(text))
        }
        Of::Path(path) => {
            let mut names = path.iter();
            let mut at = match names.next() {
                Some(name) => walk.variable(name)?,
                None => None,
            };
            for name in names {
                let Some(value) = at else {
                    break;
                };
                at = walk.property(&value, name)?;
            }
            at
        }
    };
    while let Some(holder) = at {
        add(walk.rt.own_names(&holder.value()));
        at = walk.next(&holder)?;
    }
    Ok(found)
}

/// Whether `text` can stand after a dot.
fn is_name(text: &str) -> bool {
    let mut chars = text.chars();
    let is_start = |c: char| matches!(c, '$' | '_') || is_id_start(u32::from(c));
    chars.next().is_some_and(is_start) && chars.all(|c| c == '$' || is_id_continue(u32::from(c)))
}

/// What is asked for at the end of `before`, and where the word begins that is there. Nothing in
/// a string or comment, or after anything that would have to run first.
fn asked(before: &str) -> Option<(Of, usize)> {
    if before.trim().is_empty() {
        return Some((Of::Scope, before.len()));
    }
    let arena = Arena::default();
    let mut tokens = tokens(before, &arena)?;
    let last = tokens.last()?;
    if last.span.end as usize != before.len() {
        return None;
    }
    let start = match last.kind {
        TokenKind::Identifier { escaped: false, .. } => {
            let start = last.span.start as usize;
            tokens.pop();
            start
        }
        _ if is_dot(last) => before.len(),
        _ => return None,
    };
    if !tokens.last().is_some_and(is_dot) {
        return Some((Of::Scope, start));
    }
    let mut path = Vec::new();
    while tokens.last().is_some_and(is_dot) {
        tokens.pop();
        match tokens.pop()?.kind {
            TokenKind::Identifier { name, .. } => path.push(name.to_string()),
            TokenKind::String { .. } if path.is_empty() => return Some((Of::Text, start)),
            _ => return None,
        }
    }
    path.reverse();
    Some((Of::Path(path), start))
}

const fn is_dot(token: &Token<'_>) -> bool {
    matches!(
        token.kind,
        TokenKind::Punct(Punct::Dot | Punct::QuestionDot)
    )
}

/// The tokens of `source`; none if it ends within one.
fn tokens<'a>(source: &'a str, arena: &'a Arena) -> Option<Vec<Token<'a>>> {
    let mut lexer = Lexer::new(source, arena, false);
    let mut tokens: Vec<Token<'a>> = Vec::new();
    // The braces that are open: whether each belongs to a template.
    let mut open = Vec::new();
    loop {
        let mut token = lexer.next_token().ok()?;
        match token.kind {
            TokenKind::Eof => return Some(tokens),
            TokenKind::Punct(Punct::Slash | Punct::SlashEq)
                if !tokens.last().is_some_and(is_operand) =>
            {
                let start = token.span.start;
                token = lexer.rescan_regexp(start, token.newline_before).ok()?;
            }
            TokenKind::Punct(Punct::LBrace) => open.push(false),
            TokenKind::Punct(Punct::RBrace) if open.pop() == Some(true) => {
                let start = token.span.start;
                token = lexer.rescan_template_continuation(start).ok()?;
            }
            _ => {}
        }
        if let TokenKind::Template(part) = token.kind
            && !part.tail
        {
            open.push(true);
        }
        tokens.push(token);
    }
}

/// Whether a value ends with `token`, so that a `/` after it divides.
fn is_operand(token: &Token<'_>) -> bool {
    match &token.kind {
        TokenKind::Identifier { name, .. } => !BEFORE_VALUES.contains(&&**name),
        TokenKind::Template(part) => part.tail,
        TokenKind::Punct(punct) => matches!(
            punct,
            Punct::RParen | Punct::RBracket | Punct::RBrace | Punct::PlusPlus | Punct::MinusMinus
        ),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{Of, asked};

    #[test]
    fn what_is_asked_for_stands_before_the_cursor() {
        let path = |names: &[&str]| Of::Path(names.iter().map(ToString::to_string).collect());
        for (text, of, word) in [
            ("", Of::Scope, ""),
            ("  ", Of::Scope, ""),
            ("cons", Of::Scope, "cons"),
            ("f(a, b", Of::Scope, "b"),
            ("[...lis", Of::Scope, "lis"),
            ("console.", path(&["console"]), ""),
            ("x = a.b?.c.de", path(&["a", "b", "c"]), "de"),
            ("a\n  // why\n  .b", path(&["a"]), "b"),
            ("'a.b'.sl", Of::Text, "sl"),
            ("`${{ a: 1 }}${b.c", path(&["b"]), "c"),
            ("a / b.c", path(&["b"]), "c"),
            ("return /[/'`]/ + b.c", path(&["b"]), "c"),
            ("caf\u{e9}.x", path(&["caf\u{e9}"]), "x"),
        ] {
            let found = asked(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((&found.0, &text[found.1..]), (&of, word), "{text}");
        }
    }

    #[test]
    fn nothing_is_asked_for_where_no_name_can_be_known() {
        for text in [
            "'a.b",
            "`a.b",
            "`${a}b.c",
            "/a.b",
            "// a.b",
            "/* a.b",
            "f().a",
            "a[0].b",
            "(a).b",
            "/x/.a",
            "1.",
            "a ",
            "a. ",
            "a.b()",
            "a.#b",
            ".a",
            "a.\\u0061",
        ] {
            assert_eq!(asked(text), None, "{text}");
        }
    }
}
