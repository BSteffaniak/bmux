//! What a module imports statically, read from its source before it is compiled, so that a host
//! can load a graph of modules at once.
//!
//! Only the `import` and `export … from` declarations a module starts with are read, which is
//! where they are written and where bundlers put them. A host that misses one loads it when the
//! engine asks for it.

/// The specifiers of the import declarations at the start of the module `source`, in order.
#[must_use]
pub fn static_imports(source: &str) -> Vec<String> {
    let mut reader = Reader {
        source,
        at: usize::from(source.starts_with('\u{feff}')) * '\u{feff}'.len_utf8(),
    };
    let mut found: Vec<String> = Vec::new();
    while let Some(statement) = reader.statement() {
        if !statement.is_empty() && !found.contains(&statement) {
            found.push(statement);
        }
    }
    found
}

struct Reader<'a> {
    source: &'a str,
    at: usize,
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        self.source.get(self.at..).unwrap_or_default()
    }

    fn peek(&self) -> Option<u8> {
        self.source.as_bytes().get(self.at).copied()
    }

    /// Skips white space and comments.
    fn space(&mut self) {
        loop {
            let rest = self.rest();
            let trimmed = rest.trim_start();
            let blank = rest.len() - trimmed.len();
            let comment = if trimmed.starts_with("//") {
                trimmed.find(['\n', '\r', '\u{2028}', '\u{2029}'])
            } else if trimmed.starts_with("/*") {
                trimmed.find("*/").map(|end| end + 2)
            } else {
                self.at += blank;
                return;
            };
            self.at += blank + comment.unwrap_or(trimmed.len());
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        self.space();
        let is_next = self.peek() == Some(byte);
        self.at += usize::from(is_next);
        is_next
    }

    /// The identifier name here (empty when there is none).
    fn word(&mut self) -> &str {
        self.space();
        let start = self.at;
        let length = self
            .rest()
            .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$')))
            .unwrap_or(self.source.len() - start);
        self.at += length;
        &self.source[start..start + length]
    }

    /// The string literal here. One with escapes is skipped, and empty.
    fn string(&mut self) -> Option<String> {
        self.space();
        let quote = self.peek().filter(|byte| matches!(byte, b'"' | b'\''))?;
        let start = self.at + 1;
        let bytes = self.source.as_bytes();
        let mut at = start;
        let mut is_plain = true;
        loop {
            match *bytes.get(at)? {
                byte if byte == quote => break,
                b'\\' => {
                    is_plain = false;
                    at += 2;
                }
                b'\n' => return None,
                _ => at += 1,
            }
        }
        self.at = at + 1;
        let text = if is_plain {
            &self.source[start..at]
        } else {
            ""
        };
        Some(text.to_string())
    }

    /// Reads one declaration: what it imports from, empty when it says no
    /// such thing. `None` at anything else.
    fn statement(&mut self) -> Option<String> {
        self.space();
        if self.eat(b';') {
            return Some(String::new());
        }
        if self.string().is_some() {
            // A directive.
            return Some(String::new());
        }
        match self.word() {
            "import" => {
                self.space();
                if matches!(self.peek(), Some(b'(' | b'.')) {
                    return None;
                }
                if let Some(specifier) = self.string() {
                    self.attributes();
                    return Some(specifier);
                }
                self.clause(true)
            }
            "export" => {
                self.space();
                if !matches!(self.peek(), Some(b'{' | b'*')) {
                    return None;
                }
                self.clause(false)
            }
            _ => None,
        }
    }

    /// The names of a declaration, then its `from` (which an export may do without).
    fn clause(&mut self, is_import: bool) -> Option<String> {
        loop {
            self.space();
            match self.peek()? {
                b'{' => {
                    self.names()?;
                    let end = self.at;
                    if !is_import && self.word() != "from" {
                        self.at = end;
                        return Some(String::new());
                    }
                    self.at = end;
                }
                b'*' | b',' => self.at += 1,
                _ => match self.word() {
                    "" => return None,
                    "from" => {
                        // (`import from from "x"` binds `from`.)
                        if let Some(specifier) = self.string() {
                            self.attributes();
                            return Some(specifier);
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    /// Skips `{ … }` with names and strings.
    fn names(&mut self) -> Option<()> {
        self.at += 1;
        loop {
            self.space();
            match self.peek()? {
                b'}' => {
                    self.at += 1;
                    return Some(());
                }
                b',' | b':' => self.at += 1,
                b'"' | b'\'' => {
                    self.string()?;
                }
                _ => {
                    if self.word().is_empty() {
                        return None;
                    }
                }
            }
        }
    }

    /// Skips `with { … }` (or `assert { … }`).
    fn attributes(&mut self) {
        let start = self.at;
        if matches!(self.word(), "with" | "assert") {
            self.space();
            if self.peek() == Some(b'{') && self.names().is_some() {
                return;
            }
        }
        self.at = start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_leading_declarations_are_read() {
        let source = "\u{feff}/*! x */'use strict';import{a as b,\"c-d\" as e}from\"./a.js\";\
            import f from './b.js'\nimport*as g from\"c\"; // d\n\
            import h,{i}from\"/d.js\";import\"./e.js\";export*from'./f.js';\
            export * as j from \"./g.js\"; export{k as l}from\"./h.js\";export{b};\
            import m from './i.json' with { type: 'json' };import from from\"./j.js\";\
            import{n}from\"./a.js\";const o=1;import\"./late.js\"";
        assert_eq!(
            static_imports(source),
            [
                "./a.js", "./b.js", "c", "/d.js", "./e.js", "./f.js", "./g.js", "./h.js",
                "./i.json", "./j.js"
            ]
        );
    }

    #[test]
    fn other_sources_have_none() {
        for source in [
            "",
            "import",
            "import(\"./a.js\")",
            "import.meta.url",
            "import{a",
            "import{a}from\"./b.js",
            "import a from \"x\\u0020\"",
            "export const a = 1; import './b.js'",
            "export default {}",
            "/* open",
            "importScripts('a')",
            "é",
        ] {
            assert!(static_imports(source).is_empty(), "{source}");
        }
    }
}
