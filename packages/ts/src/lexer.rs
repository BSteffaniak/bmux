//! Tokens. The parser asks for one at a time, since only it knows whether a `/` starts a regular
//! expression, a `}` goes on with a template, or `>>` closes two type argument lists.

use crate::SyntaxError;
use crate::parser::fail;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    End,
    /// A name or keyword.
    Name,
    /// `#name`.
    Private,
    Number,
    String,
    /// The backtick a template starts with.
    Template,
    Punctuator,
}

#[derive(Debug, Clone, Copy)]
pub struct Token<'a> {
    pub kind: Kind,
    pub text: &'a str,
    pub start: usize,
    /// It is the first on its line.
    pub on_new_line: bool,
}

impl Token<'_> {
    pub const fn end(&self) -> usize {
        self.start + self.text.len()
    }

    pub fn is(&self, punctuator: &str) -> bool {
        self.kind == Kind::Punctuator && self.text == punctuator
    }

    pub fn is_word(&self, word: &str) -> bool {
        self.kind == Kind::Name && self.text == word
    }

    /// A name that is not reserved, so can be a binding's.
    pub fn is_identifier(&self) -> bool {
        self.kind == Kind::Name && !is_reserved(self.text)
    }
}

/// Punctuators, longest first among those that start alike. (`>` is always alone:
/// [`Lexer::joined_angles`].)
const PUNCTUATORS: [&str; 54] = [
    "...", "===", "!==", "**=", "<<=", "&&=", "||=", "??=", "=>", "==", "!=", "++", "--", "+=",
    "-=", "*=", "/=", "%=", "&=", "|=", "^=", "&&", "||", "??", "?.", "**", "<=", "<<", "{", "}",
    "(", ")", "[", "]", ";", ",", ".", "<", ">", "+", "-", "*", "/", "%", "&", "|", "^", "!", "~",
    "?", ":", "=", "@", "#",
];

pub fn is_reserved(word: &str) -> bool {
    matches!(
        word,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "new"
            | "null"
            | "return"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
    )
}

pub const fn is_line_end(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

pub const fn is_name_part(c: char) -> bool {
    match c {
        'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '$' => true,
        // Which other characters names may have is left to the engine.
        _ => !c.is_ascii() && !c.is_whitespace() && c != '\u{feff}',
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Lexer<'a> {
    source: &'a str,
    /// Where the next token is looked for.
    pub at: usize,
}

impl<'a> Lexer<'a> {
    /// Starts after a byte order mark and a `#!` line.
    pub fn new(source: &'a str) -> Self {
        let mut at = if source.starts_with('\u{feff}') { 3 } else { 0 };
        if source[at..].starts_with("#!") {
            at += source[at..].find(is_line_end).unwrap_or(source.len() - at);
        }
        Self { source, at }
    }

    fn rest(&self) -> &'a str {
        &self.source[self.at..]
    }

    fn token(&self, kind: Kind, start: usize, on_new_line: bool) -> Token<'a> {
        Token {
            kind,
            text: &self.source[start..self.at],
            start,
            on_new_line,
        }
    }

    pub fn next(&mut self) -> Result<Token<'a>, SyntaxError> {
        let on_new_line = self.skip_blanks()?;
        let start = self.at;
        let rest = self.rest();
        let Some(c) = rest.chars().next() else {
            return Ok(self.token(Kind::End, start, on_new_line));
        };
        let kind = match c {
            '0'..='9' => self.number()?,
            '.' if rest[1..].starts_with(|c: char| c.is_ascii_digit()) => self.number()?,
            '"' | '\'' => {
                self.string(c)?;
                Kind::String
            }
            '`' => {
                self.at += 1;
                Kind::Template
            }
            '#' if rest[1..].starts_with(|c| c == '\\' || is_name_part(c)) => {
                self.at += 1;
                self.name()?;
                Kind::Private
            }
            c if c == '\\' || is_name_part(c) => {
                self.name()?;
                Kind::Name
            }
            _ => {
                let Some(text) = PUNCTUATORS.iter().find(|text| rest.starts_with(**text)) else {
                    return fail(
                        format!("unexpected character '{}'", c.escape_default()),
                        start,
                    );
                };
                // `a?.5:b`
                let number = *text == "?." && rest[2..].starts_with(|c: char| c.is_ascii_digit());
                self.at += if number { 1 } else { text.len() };
                Kind::Punctuator
            }
        };
        Ok(self.token(kind, start, on_new_line))
    }

    /// The next token and the lexer after it. Where there is no token, that is the end.
    pub fn peek(mut self) -> (Token<'a>, Self) {
        let token = self.next().unwrap_or(Token {
            kind: Kind::End,
            text: "",
            start: self.at,
            on_new_line: false,
        });
        (token, self)
    }

    /// `>` with the `>` and `=` right after it, which are an operator outside types.
    pub fn joined_angles(&mut self, first: Token<'a>) -> Token<'a> {
        let rest = &self.source[first.start..];
        if let Some(text) = [">>>=", ">>>", ">>=", ">>", ">="]
            .into_iter()
            .find(|text| rest.starts_with(text))
        {
            self.at = first.start + text.len();
            return self.token(Kind::Punctuator, first.start, first.on_new_line);
        }
        first
    }

    /// Skips white space and comments; whether there was a line end.
    fn skip_blanks(&mut self) -> Result<bool, SyntaxError> {
        let bytes = self.source.as_bytes();
        let mut line_end = false;
        loop {
            match bytes.get(self.at) {
                Some(b' ' | b'\t' | 0x0b | 0x0c) => self.at += 1,
                Some(b'\n' | b'\r') => {
                    line_end = true;
                    self.at += 1;
                }
                Some(b'/') if bytes.get(self.at + 1) == Some(&b'/') => {
                    let rest = self.rest();
                    self.at += rest.find(is_line_end).unwrap_or(rest.len());
                }
                Some(b'/') if bytes.get(self.at + 1) == Some(&b'*') => {
                    let Some(length) = self.rest()[2..].find("*/") else {
                        return Err(SyntaxError {
                            message: "unterminated comment".into(),
                            offset: self.at,
                            unfinished: true,
                            too_deep: false,
                            has_decorators: false,
                        });
                    };
                    line_end |= self.rest()[..length + 2].contains(is_line_end);
                    self.at += length + 4;
                }
                Some(byte) if !byte.is_ascii() => {
                    let c = self.rest().chars().next().unwrap_or_default();
                    if !c.is_whitespace() && c != '\u{feff}' {
                        return Ok(line_end);
                    }
                    line_end |= is_line_end(c);
                    self.at += c.len_utf8();
                }
                _ => return Ok(line_end),
            }
        }
    }

    fn name(&mut self) -> Result<(), SyntaxError> {
        loop {
            let rest = self.rest();
            self.at += rest.find(|c| !is_name_part(c)).unwrap_or(rest.len());
            if !self.rest().starts_with('\\') {
                return Ok(());
            }
            // `\u0061` or `\u{61}`
            let escape = &self.rest()[1..];
            let length = if escape.starts_with("u{") {
                escape.find('}').map(|end| end + 1)
            } else {
                (escape.starts_with('u') && escape.is_char_boundary(5.min(escape.len())))
                    .then_some(5.min(escape.len()))
            };
            let Some(length) = length else {
                return fail("invalid escape in a name", self.at);
            };
            self.at += 1 + length;
        }
    }

    /// The name in an element that `first` starts, which can have `-` in it.
    pub fn element_name(&mut self, first: Token<'a>) -> Token<'a> {
        let rest = &self.source[first.start..];
        let length = rest.find(|c| c != '-' && !is_name_part(c));
        self.at = first.start + length.unwrap_or(rest.len());
        self.token(Kind::Name, first.start, first.on_new_line)
    }

    /// The string of an attribute, if one comes: it goes to the next quote of its kind.
    pub fn element_string(&mut self) -> Result<Option<Token<'a>>, SyntaxError> {
        let on_new_line = self.skip_blanks()?;
        let start = self.at;
        let Some(quote @ ('"' | '\'')) = self.rest().chars().next() else {
            return Ok(None);
        };
        let Some(length) = self.rest()[1..].find(quote) else {
            return Err(SyntaxError {
                message: "unterminated string".into(),
                offset: start,
                unfinished: true,
                too_deep: false,
                has_decorators: false,
            });
        };
        self.at += length + 2;
        Ok(Some(self.token(Kind::String, start, on_new_line)))
    }

    /// The text of an element up to a `<` or `{`, or the end of the source.
    pub fn element_text(&mut self) -> Result<&'a str, SyntaxError> {
        let rest = self.rest();
        let length = rest.find(['<', '{', '>', '}']).unwrap_or(rest.len());
        self.at += length;
        match rest[length..].chars().next() {
            Some(c @ ('>' | '}')) => fail(
                format!("unexpected '{c}' in the text of an element: write {{'{c}'}}"),
                self.at,
            ),
            _ => Ok(&rest[..length]),
        }
    }

    pub fn is_at(&self, text: &str) -> bool {
        self.rest().starts_with(text)
    }

    fn number(&mut self) -> Result<Kind, SyntaxError> {
        let bytes = self.source.as_bytes();
        let start = self.at;
        let radix = bytes[start] == b'0'
            && matches!(
                bytes.get(start + 1),
                Some(b'x' | b'X' | b'o' | b'O' | b'b' | b'B')
            );
        while let Some(byte) = bytes.get(self.at) {
            let exponent = !radix
                && matches!(byte, b'+' | b'-')
                && self.at > start
                && matches!(bytes[self.at - 1], b'e' | b'E');
            // `1..toString()`: the second point is not the number's.
            let point = *byte == b'.' && !radix && !bytes[start..self.at].contains(&b'.');
            let exponent_seen = bytes[start..self.at]
                .iter()
                .any(|b| matches!(b, b'e' | b'E'));
            if byte.is_ascii_alphanumeric()
                || *byte == b'_'
                || exponent
                || (point && !exponent_seen)
            {
                self.at += 1;
            } else {
                break;
            }
            if self.at - start > MAX_NUMBER {
                return fail("a number is too long", start);
            }
        }
        Ok(Kind::Number)
    }

    fn string(&mut self, quote: char) -> Result<(), SyntaxError> {
        let start = self.at;
        self.at += 1;
        loop {
            let rest = self.rest();
            let Some(length) = rest.find([quote, '\\', '\n', '\r']) else {
                break;
            };
            self.at += length + 1;
            match rest.as_bytes()[length] {
                b'\\' => self.escaped(),
                b'\n' | b'\r' => break,
                _ => return Ok(()),
            }
        }
        fail("unterminated string", start)
    }

    /// Skips the character after a backslash.
    fn escaped(&mut self) {
        let rest = self.rest();
        self.at += if rest.starts_with("\r\n") {
            2
        } else {
            rest.chars().next().map_or(0, char::len_utf8)
        };
    }

    /// Reads on in a template from [`Self::at`]; whether it ends here rather than at a `${`.
    pub fn template(&mut self, start: usize) -> Result<bool, SyntaxError> {
        loop {
            let rest = self.rest();
            let Some(length) = rest.find(['`', '\\', '$']) else {
                return Err(SyntaxError {
                    message: "unterminated template".into(),
                    offset: start,
                    unfinished: true,
                    too_deep: false,
                    has_decorators: false,
                });
            };
            self.at += length + 1;
            match rest.as_bytes()[length] {
                b'`' => return Ok(true),
                b'\\' => self.escaped(),
                _ if self.rest().starts_with('{') => {
                    self.at += 1;
                    return Ok(false);
                }
                _ => {}
            }
        }
    }

    /// Reads the regular expression that starts at `start`.
    pub fn regular_expression(&mut self, start: usize) -> Result<(), SyntaxError> {
        self.at = start + 1;
        let mut in_class = false;
        loop {
            let c = self.rest().chars().next();
            self.at += c.map_or(0, char::len_utf8);
            match c {
                Some('/') if !in_class => break,
                Some('[') => in_class = true,
                Some(']') => in_class = false,
                Some('\\') if !self.rest().starts_with(is_line_end) => self.escaped(),
                Some(c) if !is_line_end(c) && c != '\\' => {}
                _ => return fail("unterminated regular expression", start),
            }
        }
        let rest = self.rest();
        self.at += rest.find(|c| !is_name_part(c)).unwrap_or(rest.len());
        Ok(())
    }
}

/// Most characters of a number: each looks back at the others.
const MAX_NUMBER: usize = 4096;
