//! The names a `CommonJS` module exports, found in its source without running it, as Node finds
//! them for `import { name } from "commonjs-package"`.
//!
//! This is a guess that both compilers and people who write modules by hand rely on, so it must
//! be Node's guess. The rules follow cjs-module-lexer (MIT licensed, © Guy Bedford), whose tokens
//! and patterns Node uses: brackets, strings, templates, comments and regular expressions are told
//! apart, and in between a few forms of assignments to `exports` are recognized.

use std::collections::{BTreeMap, BTreeSet};

/// What a `CommonJS` module seems to export.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exports {
    /// The names assigned to `exports`.
    pub names: BTreeSet<String>,
    /// What it exports all names of, as its `require` calls name them.
    pub from: Vec<String>,
}

/// Finds what `source` exports as a `CommonJS` module. Source that is none (it has an `import`
/// or `export` statement, or brackets that do not match) seems to export nothing.
#[must_use]
pub fn commonjs_exports(source: &str) -> Exports {
    let mut scan = Scan::new(source);
    if scan.run().is_err() {
        return Exports::default();
    }
    scan.found
}

/// The source is no `CommonJS` module.
struct Broken;

/// Whether a form is there. It is `Err` where strings or templates do not end.
type Found = Result<bool, Broken>;

/// Leaves the enclosing function with `Ok(false)` unless the form is there.
macro_rules! need {
    ($found:expr) => {
        if !$found {
            return Ok(false);
        }
    };
}

/// An open bracket.
struct Open {
    /// Where the token before it ends.
    after: Option<usize>,
    /// It is the body of a class.
    class: bool,
    /// It is the `${` of a template.
    template: bool,
}

/// What a `require` call is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    /// Its value may be kept in a variable.
    Import,
    /// All its names are exported.
    Export,
}

struct Scan<'a> {
    source: &'a str,
    text: &'a [u8],
    at: usize,
    open: Vec<Open>,
    /// Where the last token ends.
    last: Option<usize>,
    /// The bracket that closed last.
    closed: Option<Open>,
    last_slash_divides: bool,
    class_follows: bool,
    found: Exports,
    /// What the variables hold that are set to `require` calls.
    required: BTreeMap<&'a str, String>,
    last_required: Option<String>,
}

const fn is_space(byte: u8) -> bool {
    matches!(byte, 9..=13 | b' ')
}

const fn is_punctuator(byte: u8) -> bool {
    matches!(byte, b'!' | b'%' | b'&' | b'('..=b'/' | b':'..=b'?' | b'[' | b']' | b'^' | b'{'..=b'~')
}

const fn comes_before_an_expression(byte: u8) -> bool {
    is_punctuator(byte) && !matches!(byte, b')' | b']' | b'}' | b'/')
}

fn is_name_start(c: char) -> bool {
    c == '$' || c == '_' || c.is_alphabetic()
}

fn is_name_part(c: char) -> bool {
    is_name_start(c) || c.is_alphanumeric() || matches!(c, '\u{200c}' | '\u{200d}')
}

impl<'a> Scan<'a> {
    const fn new(source: &'a str) -> Self {
        Self {
            source,
            text: source.as_bytes(),
            at: 0,
            open: Vec::new(),
            last: None,
            closed: None,
            last_slash_divides: false,
            class_follows: false,
            found: Exports {
                names: BTreeSet::new(),
                from: Vec::new(),
            },
            required: BTreeMap::new(),
            last_required: None,
        }
    }

    /// The byte at `at`; 0 past the end.
    fn byte(&self, at: usize) -> u8 {
        self.text.get(at).copied().unwrap_or(0)
    }

    fn here(&self) -> u8 {
        self.byte(self.at)
    }

    fn is_at(&self, at: usize, word: &str) -> bool {
        self.text
            .get(at..)
            .is_some_and(|text| text.starts_with(word.as_bytes()))
    }

    /// Whether a word may start at `at`, and is not a property.
    fn starts_word(&self, at: usize) -> bool {
        at.checked_sub(1).is_none_or(|before| {
            let byte = self.byte(before);
            is_space(byte) || is_punctuator(byte) && byte != b'.'
        })
    }

    /// Whether the word `word` ends at `end` (its last byte).
    fn ends_word(&self, end: usize, word: &str) -> bool {
        (end + 1)
            .checked_sub(word.len())
            .is_some_and(|start| self.is_at(start, word) && self.starts_word(start))
    }

    // ----- tokens -----

    fn line_comment(&mut self) {
        while !matches!(self.here(), b'\n' | b'\r') && self.at < self.text.len() {
            self.at += 1;
        }
    }

    fn block_comment(&mut self) {
        let start = self.at + 2;
        let end = self.source.get(start..).and_then(|rest| rest.find("*/"));
        self.at = end.map_or(self.text.len(), |end| start + end + 2);
    }

    /// Skips white space and comments; returns the byte after them.
    fn skip(&mut self) -> u8 {
        loop {
            match self.here() {
                b'/' if self.byte(self.at + 1) == b'/' => self.line_comment(),
                b'/' if self.byte(self.at + 1) == b'*' => self.block_comment(),
                byte if is_space(byte) => self.at += 1,
                byte => return byte,
            }
        }
    }

    /// Skips the string that starts here; returns what is between its quotes.
    fn string(&mut self) -> Result<&'a str, Broken> {
        let quote = self.here();
        let start = self.at + 1;
        self.at = start;
        while self.at < self.text.len() {
            match self.here() {
                byte if byte == quote => {
                    self.at += 1;
                    return Ok(&self.source[start..self.at - 1]);
                }
                b'\\' if self.is_at(self.at + 1, "\r\n") => self.at += 3,
                b'\\' => self.at += 2,
                b'\n' | b'\r' => break,
                _ => self.at += 1,
            }
        }
        Err(Broken)
    }

    /// Skips the text of a template up to its end or the next `${`.
    fn template(&mut self) -> Result<(), Broken> {
        while self.at < self.text.len() {
            match self.here() {
                b'`' => {
                    self.at += 1;
                    return Ok(());
                }
                b'$' if self.byte(self.at + 1) == b'{' => {
                    self.at += 2;
                    self.open.push(Open {
                        after: self.last,
                        class: false,
                        template: true,
                    });
                    return Ok(());
                }
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        Err(Broken)
    }

    fn regular_expression(&mut self) -> Result<(), Broken> {
        let mut in_class = false;
        self.at += 1;
        while self.at < self.text.len() {
            match self.here() {
                b'/' if !in_class => {
                    self.at += 1;
                    return Ok(());
                }
                b'[' => in_class = true,
                b']' => in_class = false,
                b'\\' => self.at += 1,
                b'\n' | b'\r' => break,
                _ => {}
            }
            self.at += 1;
        }
        Err(Broken)
    }

    /// Whether a `/` here starts a regular expression.
    fn expects_expression(&self) -> bool {
        let Some(last) = self.last else {
            return true;
        };
        let before = last.checked_sub(1).map_or(0, |at| self.byte(at));
        let closed = self.closed.as_ref();
        let opened_after = closed.and_then(|open| open.after);
        match self.byte(last) {
            b'.' if before.is_ascii_digit() => false,
            byte @ (b'+' | b'-') if before == byte => false,
            b')' => opened_after.is_some_and(|at| {
                ["while", "for", "if"]
                    .iter()
                    .any(|word| self.ends_word(at, word))
            }),
            b'}' => {
                closed.is_some_and(|open| open.class)
                    || opened_after.is_some_and(|at| self.ends_statement(at))
            }
            b'/' => self.last_slash_divides,
            byte if comes_before_an_expression(byte) => true,
            _ => [
                "void",
                "yield",
                "case",
                "delete",
                "else",
                "instanceof",
                "in",
                "return",
                "do",
                "debugger",
                "await",
                "new",
                "throw",
                "typeof",
            ]
            .iter()
            .any(|word| self.ends_word(last, word)),
        }
    }

    /// Whether a `{` after the token that ends at `at` is a block.
    fn ends_statement(&self, at: usize) -> bool {
        match self.byte(at) {
            b'>' => at > 0 && self.byte(at - 1) == b'=',
            b';' | b')' => true,
            _ => ["catch", "finally", "else"]
                .iter()
                .any(|word| self.ends_word(at, word)),
        }
    }

    fn run(&mut self) -> Result<(), Broken> {
        if self.is_at(0, "#!") {
            self.line_comment();
        }
        while self.at < self.text.len() {
            let start = self.at;
            let byte = self.here();
            if is_space(byte) {
                self.at += 1;
                continue;
            }
            if byte == b'/' && matches!(self.byte(start + 1), b'/' | b'*') {
                self.skip();
                continue;
            }
            self.token(byte)?;
            // Every token moves on, also one that is no known form.
            self.at = self.at.max(start + 1);
            self.last = Some(self.at - 1);
        }
        if self.open.is_empty() {
            Ok(())
        } else {
            Err(Broken)
        }
    }

    fn token(&mut self, byte: u8) -> Result<(), Broken> {
        let start = self.at;
        let top = self.open.is_empty();
        match byte {
            b'i' if top && self.is_at(start, "import") && self.starts_word(start) => {
                self.import()?;
            }
            b'r' if top => {
                if self.require(Use::Import)? && self.starts_word(start) {
                    self.keep_required(start);
                }
            }
            b'_' if top => self.helper()?,
            b'e' if self.is_at(start, "export") && self.starts_word(start) => {
                if self.is_at(start, "exports") {
                    self.assignment(false)?;
                } else if top {
                    self.at += "export".len();
                    let end = self.at;
                    let next = self.skip();
                    if self.at != end || is_punctuator(next) {
                        return Err(Broken);
                    }
                }
            }
            b'c' if self.is_at(start, "class")
                && self.starts_word(start)
                && is_space(self.byte(start + 5)) =>
            {
                self.class_follows = true;
            }
            b'm' if self.is_at(start, "module") && self.starts_word(start) => {
                self.at += "module".len();
                if self.eat(".") && self.skip() == b'e' && self.is_at(self.at, "exports") {
                    self.assignment(true)?;
                } else {
                    self.at = start;
                }
            }
            b'O' if self.is_at(start, "Object") && self.starts_word(start) => {
                self.object_method(top)?;
            }
            b'(' | b'{' => {
                let class = byte == b'{' && std::mem::take(&mut self.class_follows);
                self.open.push(Open {
                    after: self.last,
                    class,
                    template: false,
                });
            }
            b')' | b'}' => {
                let open = self.open.pop().ok_or(Broken)?;
                let template = open.template;
                self.closed = Some(open);
                if template {
                    if byte == b')' {
                        return Err(Broken);
                    }
                    self.at += 1;
                    self.template()?;
                }
            }
            b'\'' | b'"' => {
                self.string()?;
            }
            b'/' => {
                self.last_slash_divides = !self.expects_expression();
                if !self.last_slash_divides {
                    self.regular_expression()?;
                }
            }
            b'`' => {
                self.at += 1;
                self.template()?;
            }
            _ => {}
        }
        Ok(())
    }

    // ----- forms -----

    /// Skips white space, comments and `word`, if it follows.
    fn eat(&mut self, word: &str) -> bool {
        self.skip();
        let there = self.is_at(self.at, word);
        if there {
            self.at += word.len();
        }
        there
    }

    fn eat_all(&mut self, words: &[&str]) -> bool {
        words.iter().all(|word| self.eat(word))
    }

    /// Skips a name; `None` if there is none.
    fn name(&mut self) -> Option<&'a str> {
        self.skip();
        let rest = self.source.get(self.at..)?;
        if !rest.starts_with(is_name_start) {
            return None;
        }
        let end = rest.find(|c| !is_name_part(c)).unwrap_or(rest.len());
        self.at += end;
        Some(&rest[..end])
    }

    /// Skips a string; `None` if there is none.
    fn quoted(&mut self) -> Result<Option<&'a str>, Broken> {
        match self.skip() {
            b'\'' | b'"' => self.string().map(Some),
            _ => Ok(None),
        }
    }

    /// `exports` or `module.exports`.
    fn exports(&mut self) -> bool {
        self.skip();
        let start = self.at;
        let there = (!self.eat("module") || self.eat(".")) && self.eat("exports");
        if !there {
            self.at = start;
        }
        there
    }

    fn import(&mut self) -> Result<(), Broken> {
        self.at += "import".len();
        let end = self.at;
        match self.skip() {
            b'(' => {
                self.open.push(Open {
                    after: Some(end - 1),
                    class: false,
                    template: false,
                });
                self.at += 1;
                Ok(())
            }
            b'"' | b'\'' | b'{' | b'*' | b'.' => Err(Broken),
            _ if self.at != end => Err(Broken),
            _ => Ok(()),
        }
    }

    /// `require("name")`.
    fn require(&mut self, purpose: Use) -> Found {
        let start = self.at;
        if self.is_at(start, "require") {
            self.at += "require".len();
            if self.eat("(")
                && let Some(name) = self.quoted()?
                && self.eat(")")
            {
                let name = unescape(name);
                match purpose {
                    Use::Import => self.last_required = name,
                    Use::Export => self.export_all(name),
                }
                return Ok(true);
            }
        }
        self.at = start;
        Ok(false)
    }

    fn export_all(&mut self, from: Option<String>) {
        if let Some(from) = from
            && !self.found.from.contains(&from)
        {
            self.found.from.push(from);
        }
    }

    fn export(&mut self, name: &str) {
        self.found.names.extend(unescape(name));
    }

    /// After `require("name")`, or a call around it, that starts at `start`: remembers the
    /// variable it is the value of.
    fn keep_required(&mut self, start: usize) {
        let before = self.source[..start].trim_end_matches(' ');
        let Some(before) = before.strip_suffix('=') else {
            return;
        };
        let before = before.trim_end_matches(' ');
        let word = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_name_part(*c))
            .last();
        let Some((at, first)) = word else {
            return;
        };
        let keyword = before[..at].trim_end_matches(' ');
        if is_name_start(first)
            && keyword.len() < at
            && ["var", "let", "const"]
                .iter()
                .any(|k| keyword.ends_with(k) && self.starts_word(keyword.len() - k.len()))
            && let Some(name) = self.last_required.clone()
        {
            self.required.entry(&before[at..]).or_insert(name);
        }
    }

    /// The helpers of compilers: `_interopRequireWildcard(require("name"))`,
    /// `__export(require("name"))` and `__exportStar(require("name"), exports)`.
    fn helper(&mut self) -> Result<(), Broken> {
        let start = self.at;
        let whole = self.starts_word(start);
        if !whole && self.byte(start - 1) != b'.' {
            return Ok(());
        }
        let (length, purpose) = if self.is_at(start, "_interopRequireWildcard") {
            (23, Use::Import)
        } else if self.is_at(start, "__exportStar") {
            (12, Use::Export)
        } else if self.is_at(start, "__export") {
            (8, Use::Export)
        } else {
            return Ok(());
        };
        self.at += length;
        let called = self.here() == b'(';
        // Like Node's scanner, this overlooks what follows the name.
        self.at += 1;
        if called {
            self.open.push(Open {
                after: self.last,
                class: false,
                template: false,
            });
            let required = self.require(purpose)?;
            if required && purpose == Use::Import && whole {
                self.keep_required(start);
            } else if !required && purpose == Use::Import {
                self.at += 1;
            }
        }
        Ok(())
    }

    /// After `exports` or, if `whole`, `module.exports`, which may be assigned as a whole.
    fn assignment(&mut self, whole: bool) -> Result<(), Broken> {
        self.at += "exports".len();
        let end = self.at;
        match self.skip() {
            b'.' => {
                self.at += 1;
                if let Some(name) = self.name()
                    && self.skip() == b'='
                {
                    self.export(name);
                    return Ok(());
                }
            }
            b'[' => {
                self.at += 1;
                if let Some(name) = self.quoted()?
                    && self.eat("]")
                    && self.skip() == b'='
                {
                    self.export(name);
                }
            }
            b'=' if whole => {
                self.found.from.clear();
                self.at += 1;
                match self.skip() {
                    b'{' => self.literal()?,
                    b'r' => {
                        self.require(Use::Export)?;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.at = end;
        Ok(())
    }

    /// The names in `{ a, b: c, 'd': e, ...require("name") }`, up to what is not that simple.
    fn literal(&mut self) -> Result<(), Broken> {
        self.at += 1;
        loop {
            if let Some(name) = self.name() {
                if name == "get" && self.name().is_some() && self.skip() == b'(' {
                    return Ok(());
                }
                if !self.eat(":") {
                    self.export(name);
                } else if !self.value(name)? {
                    return Ok(());
                }
            } else {
                match self.skip() {
                    b'.' if self.is_at(self.at, "...") => {
                        self.at += 3;
                        let required = self.here() == b'r' && self.require(Use::Export)?;
                        if !required && (is_space(self.here()) || self.name().is_none()) {
                            return Ok(());
                        }
                    }
                    b'\'' | b'"' => {
                        let name = self.string()?;
                        if !self.eat(":") || !self.value(name)? {
                            return Ok(());
                        }
                    }
                    _ => return Ok(()),
                }
            }
            if !self.eat(",") {
                return Ok(());
            }
        }
    }

    /// The value of the property `name`, which counts if it starts with a variable or is a
    /// `require` call (all of whose names count too). Whether the scan goes on: a comma has to
    /// follow the variable at once.
    fn value(&mut self, name: &str) -> Found {
        self.skip();
        let required = self.require(Use::Export)?;
        if required || self.name().is_some() {
            self.export(name);
        }
        Ok(!required && self.here() == b',')
    }

    fn object_method(&mut self, top: bool) -> Result<(), Broken> {
        self.at += "Object".len();
        let end = self.at;
        if !self.eat(".") {
            self.at = end;
            return Ok(());
        }
        if self.eat("defineProperty") {
            let end = self.at;
            self.definition()?;
            self.at = end;
        } else if top && self.eat("keys") {
            let end = self.at;
            let mut from = None;
            if self.each_key(&mut from)?
                && let Some(from) = from.and_then(|name| self.required.get(name)).cloned()
            {
                self.export_all(Some(from));
            }
            self.at = end;
        } else {
            self.at = end;
        }
        Ok(())
    }

    /// `(exports, "name", { enumerable: true, value: ... })` or the same with a simple getter.
    fn definition(&mut self) -> Found {
        need!(self.eat("(") && self.exports() && self.eat(","));
        let Some(name) = self.quoted()? else {
            return Ok(false);
        };
        need!(self.eat(",") && self.eat("{"));
        if self.skip() == b'e' {
            need!(self.eat_all(&["enumerable", ":", "true", ","]));
        }
        if self.eat("value") {
            need!(self.eat(":"));
            self.export(name);
            return Ok(true);
        }
        need!(self.eat("get"));
        let simple = self.getter(None)?;
        if simple {
            self.export(name);
        }
        Ok(simple)
    }

    /// After `get`: a function that returns a variable or a property of one, and the end of the
    /// descriptor and the call. With `each`, it has to be the property `each.1` of `each.0`.
    fn getter(&mut self, each: Option<(&str, &str)>) -> Found {
        if self.eat(":") {
            need!(self.eat("function"));
            let end = self.at;
            need!(self.name().is_none() || is_space(self.byte(end)) || self.byte(end) == b'/');
        }
        need!(self.eat_all(&["(", ")", "{", "return"]));
        if let Some((object, key)) = each {
            need!(self.eat_all(&[object, "[", key, "]"]));
        } else {
            need!(self.name().is_some());
            if self.eat(".") {
                need!(self.name().is_some());
            } else if self.eat("[") {
                need!(self.quoted()?.is_some() && self.eat("]"));
            }
        }
        self.eat(";");
        need!(self.eat("}"));
        self.eat(",");
        Ok(self.eat_all(&["}", ")"]))
    }

    /// `(from).forEach(function (key) { ... exports[key] = from[key]; })`, as Babel and
    /// `TypeScript` write `export * from`.
    fn each_key(&mut self, from: &mut Option<&'a str>) -> Found {
        need!(self.eat("("));
        let Some(object) = self.name() else {
            return Ok(false);
        };
        need!(self.eat_all(&[")", ".", "forEach", "(", "function", "("]));
        let Some(key) = self.name() else {
            return Ok(false);
        };
        need!(self.eat_all(&[")", "{", "if", "(", key]));
        if self.eat("===") {
            need!(self.either("default") && self.eat_all(&["||", key, "==="]));
            need!(self.either("__esModule") && self.eat_all(&[")", "return"]));
            self.eat(";");
            need!(self.other_exports_stay(object, key));
        } else {
            need!(self.eat("!==") && self.either("default"));
            if self.eat("&&") {
                need!(self.eat("!") && self.has_own(key));
            }
            need!(self.eat(")"));
        }
        if self.exports() {
            need!(self.eat_all(&["[", key, "]", "=", object, "[", key, "]"]));
        } else {
            need!(self.eat_all(&["Object", ".", "defineProperty", "("]) && self.exports());
            need!(self.eat_all(&[",", key, ",", "{", "enumerable", ":", "true", ",", "get"]));
            need!(self.getter(Some((object, key)))?);
        }
        self.eat(";");
        need!(self.eat_all(&["}", ")"]));
        *from = Some(object);
        Ok(true)
    }

    /// `"word"` or `'word'`.
    fn either(&mut self, word: &str) -> bool {
        let quote = self.skip();
        if !matches!(quote, b'"' | b'\'') || !self.is_at(self.at + 1, word) {
            return false;
        }
        self.at += 1 + word.len();
        let there = self.here() == quote;
        self.at += 1;
        there
    }

    /// `Object.prototype.hasOwnProperty.call(names, key)` or `names.hasOwnProperty(key)`.
    fn has_own(&mut self, key: &str) -> bool {
        if self.eat("Object.") {
            self.at -= 1;
            self.object_has_own(key)
        } else {
            self.name().is_some() && self.eat_all(&[".", "hasOwnProperty", "(", key, ")"])
        }
    }

    /// The same after `Object`; `.prototype` may be missing.
    fn object_has_own(&mut self, key: &str) -> bool {
        self.eat(".")
            && (!self.eat("prototype") || self.eat("."))
            && self.eat_all(&["hasOwnProperty", ".", "call", "("])
            && self.name().is_some()
            && self.eat_all(&[",", key, ")"])
    }

    /// `if (Object.prototype.hasOwnProperty.call(names, key)) return;` and
    /// `if (key in exports && exports[key] === from[key]) return;`, each if it is there.
    fn other_exports_stay(&mut self, object: &str, key: &str) -> bool {
        if !self.is_if() {
            return true;
        }
        if !self.eat_all(&["if", "("]) {
            return false;
        }
        let start = self.at;
        if self.eat("Object") {
            if !(self.object_has_own(key) && self.eat_all(&[")", "return"])) {
                return false;
            }
            self.eat(";");
            if !self.is_if() {
                return true;
            }
            if !self.eat_all(&["if", "("]) {
                return false;
            }
        } else {
            self.at = start;
        }
        let there = self.is_at(self.at, key)
            && self.eat_all(&[key, "in "])
            && self.exports()
            && self.eat("&&")
            && self.exports()
            && self.eat_all(&["[", key, "]", "===", object, "[", key, "]", ")", "return"]);
        self.eat(";");
        there
    }

    fn is_if(&mut self) -> bool {
        self.skip();
        self.is_at(self.at, "if")
    }
}

fn hex(chars: &mut impl Iterator<Item = char>, digits: usize) -> Option<u32> {
    (0..digits).try_fold(0, |value, _| Some(value * 16 + chars.next()?.to_digit(16)?))
}

/// What the text between the quotes of a string stands for; `None` if that is no text.
fn unescape(text: &str) -> Option<String> {
    if !text.contains('\\') {
        return Some(text.to_string());
    }
    let mut units = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            units.extend(c.encode_utf16(&mut [0; 2]).iter());
            continue;
        }
        let c = chars.next()?;
        let unit = match c {
            'n' => 0x0a,
            't' => 0x09,
            'r' => 0x0d,
            'b' => 0x08,
            'v' => 0x0b,
            'f' => 0x0c,
            '0' => 0,
            'x' => hex(&mut chars, 2)?,
            'u' if chars.peek() == Some(&'{') => {
                chars.next();
                let mut value = 0u32;
                loop {
                    match chars.next()? {
                        '}' => break,
                        digit => value = value.checked_mul(16)? + digit.to_digit(16)?,
                    }
                }
                let c = char::from_u32(value)?;
                units.extend(c.encode_utf16(&mut [0; 2]).iter());
                continue;
            }
            'u' => hex(&mut chars, 4)?,
            '\r' => {
                chars.next_if_eq(&'\n');
                continue;
            }
            '\n' | '\u{2028}' | '\u{2029}' => continue,
            c => u32::from(c),
        };
        match u16::try_from(unit) {
            Ok(unit) => units.push(unit),
            Err(_) => units.extend(char::from_u32(unit)?.encode_utf16(&mut [0; 2]).iter()),
        }
    }
    String::from_utf16(&units).ok()
}
