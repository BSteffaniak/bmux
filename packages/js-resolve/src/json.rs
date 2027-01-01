//! Reads JSON, keeping the order of keys: in `exports` it decides.

use std::collections::BTreeMap;
use std::fmt::{self, Display, Write as _};

/// How deeply arrays and objects may nest.
const MAX_DEPTH: usize = 128;

/// A value of JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Json {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// As it is written.
    Number(String),
    /// Without what escapes.
    String(String),
    /// A list.
    Array(Vec<Self>),
    /// Every key is there once, where it was first, with its last value.
    Object(Vec<(String, Self)>),
}

impl Json {
    /// The value of `key`, if this is an object that has it.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        let Self::Object(entries) = self else {
            return None;
        };
        let (_, value) = entries.iter().find(|(name, _)| name == key)?;
        Some(value)
    }

    /// Like [`Self::get`], to change it.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Self> {
        let Self::Object(entries) = self else {
            return None;
        };
        let (_, value) = entries.iter_mut().find(|(name, _)| name == key)?;
        Some(value)
    }
}

impl Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let comma =
            |f: &mut fmt::Formatter<'_>, at| if at > 0 { f.write_char(',') } else { Ok(()) };
        match self {
            Self::Null => f.write_str("null"),
            Self::Bool(value) => write!(f, "{value}"),
            Self::Number(text) => f.write_str(text),
            Self::String(text) => write_string(f, text),
            Self::Array(items) => {
                f.write_char('[')?;
                for (at, item) in items.iter().enumerate() {
                    comma(f, at)?;
                    item.fmt(f)?;
                }
                f.write_char(']')
            }
            Self::Object(entries) => {
                f.write_char('{')?;
                for (at, (key, value)) in entries.iter().enumerate() {
                    comma(f, at)?;
                    write_string(f, key)?;
                    f.write_char(':')?;
                    value.fmt(f)?;
                }
                f.write_char('}')
            }
        }
    }
}

fn write_string(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    f.write_char('"')?;
    for c in text.chars() {
        match c {
            '"' | '\\' => write!(f, "\\{c}")?,
            c if c < ' ' => write!(f, "\\u{:04x}", u32::from(c))?,
            c => f.write_char(c)?,
        }
    }
    f.write_char('"')
}

/// The value `text` holds, or what is wrong and where.
///
/// # Errors
///
/// * It is no JSON, or nests too deeply.
pub fn parse(text: &str) -> Result<Json, String> {
    read(text, false)
}

/// Like [`parse`], for settings that people write: with comments and commas after the last
/// value. Without anything in it, the text is an empty object.
pub fn parse_settings(text: &str) -> Result<Json, String> {
    let mut reader = Reader {
        text,
        at: 0,
        by_hand: true,
    };
    reader.space();
    if reader.peek().is_none() {
        return Ok(Json::Object(Vec::new()));
    }
    read(text, true)
}

fn read(text: &str, by_hand: bool) -> Result<Json, String> {
    let mut reader = Reader {
        text,
        at: 0,
        by_hand,
    };
    let result = reader.value(0).and_then(|value| {
        reader.space();
        match reader.peek() {
            None => Ok(value),
            Some(_) => Err("something follows the value"),
        }
    });
    result.map_err(|message| {
        let before = &text.as_bytes()[..reader.at.min(text.len())];
        let lines = before.split(|b| *b == b'\n').enumerate();
        let (line, start) = lines.last().unwrap_or_default();
        let (line, column) = (line + 1, String::from_utf8_lossy(start).chars().count() + 1);
        format!("{message} at line {line}, column {column}")
    })
}

type Read<T> = Result<T, &'static str>;

struct Reader<'a> {
    text: &'a str,
    at: usize,
    /// It may have comments and commas before a closing bracket.
    by_hand: bool,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn space(&mut self) {
        loop {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.at += 1;
            }
            if !self.by_hand || self.peek() != Some(b'/') {
                return;
            }
            let rest = &self.text[self.at..];
            self.at += if rest.starts_with("//") {
                rest.find('\n').unwrap_or(rest.len())
            } else if rest.starts_with("/*")
                && let Some(end) = rest[2..].find("*/")
            {
                end + 4
            } else {
                return;
            };
        }
    }

    /// Whether `bracket` comes after a comma, where that is allowed.
    fn ends_after_comma(&mut self, bracket: u8) -> bool {
        self.by_hand && {
            self.space();
            self.eat(bracket)
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn word(&mut self, word: &str, value: Json) -> Read<Json> {
        if self.text.as_bytes()[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(value)
        } else {
            Err("a value is missing")
        }
    }

    fn value(&mut self, depth: usize) -> Read<Json> {
        self.space();
        if depth > MAX_DEPTH {
            return Err("values nest too deeply");
        }
        match self.peek() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string().map(Json::String),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b't') => self.word("true", Json::Bool(true)),
            Some(b'f') => self.word("false", Json::Bool(false)),
            Some(b'n') => self.word("null", Json::Null),
            Some(_) => Err("a value is missing"),
            None => Err("the text ends too early"),
        }
    }

    fn array(&mut self, depth: usize) -> Read<Json> {
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.eat(b']') {
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.space();
            if self.eat(b']') {
                return Ok(Json::Array(items));
            }
            if !self.eat(b',') {
                return Err("',' or ']' is missing");
            }
            if self.ends_after_comma(b']') {
                return Ok(Json::Array(items));
            }
        }
    }

    fn object(&mut self, depth: usize) -> Read<Json> {
        self.at += 1;
        let mut entries: Vec<(String, Json)> = Vec::new();
        let mut places: BTreeMap<String, usize> = BTreeMap::new();
        self.space();
        if self.eat(b'}') {
            return Ok(Json::Object(entries));
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return Err("a key in double quotes is missing");
            }
            let key = self.string()?;
            self.space();
            if !self.eat(b':') {
                return Err("':' is missing");
            }
            let value = self.value(depth + 1)?;
            if let Some(place) = places.get(&key) {
                entries[*place].1 = value;
            } else {
                places.insert(key.clone(), entries.len());
                entries.push((key, value));
            }
            self.space();
            if self.eat(b'}') {
                return Ok(Json::Object(entries));
            }
            if !self.eat(b',') {
                return Err("',' or '}' is missing");
            }
            if self.ends_after_comma(b'}') {
                return Ok(Json::Object(entries));
            }
        }
    }

    fn digits(&mut self) -> Read<()> {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        if self.at == start {
            Err("a digit is missing")
        } else {
            Ok(())
        }
    }

    fn number(&mut self) -> Read<Json> {
        let start = self.at;
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?;
        }
        if self.eat(b'.') {
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            self.digits()?;
        }
        Ok(Json::Number(self.text[start..self.at].to_string()))
    }

    fn string(&mut self) -> Read<String> {
        self.at += 1;
        let mut string = String::new();
        loop {
            let start = self.at;
            while !matches!(self.peek(), None | Some(b'"' | b'\\' | 0..=0x1f)) {
                self.at += 1;
            }
            // Between ASCII characters, so at character boundaries.
            string.push_str(&self.text[start..self.at]);
            match self.peek() {
                None => return Err("a string does not end"),
                Some(b'"') => {
                    self.at += 1;
                    return Ok(string);
                }
                Some(b'\\') => {
                    let c = self.escape()?;
                    string.push(c);
                }
                Some(_) => return Err("a control character is in a string"),
            }
        }
    }

    fn escape(&mut self) -> Read<char> {
        const WRONG: &str = "an escape in a string is none";
        self.at += 1;
        let c = match self.peek().ok_or(WRONG)? {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                self.at += 1;
                let first = self.hex().ok_or(WRONG)?;
                let after = self.at;
                if (0xd800..0xdc00).contains(&first)
                    && self.eat(b'\\')
                    && self.eat(b'u')
                    && let Some(second) = self.hex()
                    && (0xdc00..0xe000).contains(&second)
                {
                    let code = 0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00);
                    return char::from_u32(code).ok_or(WRONG);
                }
                self.at = after;
                // Half of a pair names nothing.
                return Ok(char::from_u32(first).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            _ => return Err(WRONG),
        };
        self.at += 1;
        Ok(c)
    }

    fn hex(&mut self) -> Option<u32> {
        let digits = self.text.as_bytes().get(self.at..self.at + 4)?;
        let mut code = 0;
        for digit in digits {
            code = code * 16 + char::from(*digit).to_digit(16)?;
        }
        self.at += 4;
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::{Json, MAX_DEPTH, parse};

    fn string(text: &str) -> Json {
        Json::String(text.to_string())
    }

    #[test]
    fn values() {
        assert_eq!(parse(" null "), Ok(Json::Null));
        assert_eq!(
            parse("[true,false]"),
            Ok(Json::Array(vec![Json::Bool(true), Json::Bool(false)]))
        );
        for number in ["0", "-0", "12", "1.5", "1e5", "1.5E-07", "-3e+1"] {
            assert_eq!(
                parse(number),
                Ok(Json::Number(number.to_string())),
                "{number}"
            );
        }
        assert_eq!(
            parse(r#""a\n\"\\\/\u00e9\ud83d\ude00\ud83dx""#),
            Ok(string("a\n\"\\/\u{e9}\u{1f600}\u{fffd}x"))
        );
        assert_eq!(parse(r#""\ud83d\u0041""#), Ok(string("\u{fffd}A")));
    }

    #[test]
    fn a_value_is_written_as_it_was() {
        let text = r#"{"b":[1.50,-2e9,null,true],"a\"\\":"\u000aé","c":{},"d":[]}"#;
        assert_eq!(parse(text).unwrap().to_string(), text);
    }

    #[test]
    fn keys_keep_their_order_and_last_value() {
        let Ok(Json::Object(entries)) = parse(r#"{"b": 1, "a": "x", "b": "y"}"#) else {
            panic!("an object");
        };
        assert_eq!(
            entries,
            [
                ("b".to_string(), string("y")),
                ("a".to_string(), string("x"))
            ]
        );
    }

    #[test]
    fn errors_say_where() {
        for (text, error) in [
            ("", "the text ends too early at line 1, column 1"),
            (
                "{\n  \"a\": 1,\n}",
                "a key in double quotes is missing at line 3, column 1",
            ),
            ("{\"\u{e9}\" 1}", "':' is missing at line 1, column 6"),
            ("[1 2]", "',' or ']' is missing at line 1, column 4"),
            ("01", "something follows the value at line 1, column 2"),
            ("1.", "a digit is missing at line 1, column 3"),
            ("\"a", "a string does not end at line 1, column 3"),
            (
                "\"\\u12\u{e9}4\"",
                "an escape in a string is none at line 1, column 4",
            ),
            (
                "\"\t\"",
                "a control character is in a string at line 1, column 2",
            ),
            ("tru", "a value is missing at line 1, column 1"),
        ] {
            assert_eq!(parse(text), Err(error.to_string()), "{text}");
        }
    }

    #[test]
    fn depth_is_bounded() {
        let nested = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
        assert!(parse(&nested(MAX_DEPTH)).is_ok());
        assert!(
            parse(&nested(1 << 20))
                .unwrap_err()
                .starts_with("values nest too deeply")
        );
    }
}
