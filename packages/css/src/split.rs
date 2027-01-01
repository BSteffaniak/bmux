//! Where the text of a stylesheet can be cut, so that its parts are parsed at the same time.

use std::ops::Range;

use crate::stylesheet::{Origin, ParseOptions, Stylesheet};

/// A part of a stylesheet's text ([`split_stylesheet`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SheetPart {
    /// The start of the rule that the part before left open (`@layer a {`), or nothing.
    head: Range<usize>,
    text: Range<usize>,
}

/// What a [`SheetPart`] is parsed to ([`Stylesheet::joined`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedPart {
    pub(crate) sheet: Stylesheet,
    /// Whether the first rule has more of what is in the last one before it.
    pub(crate) continues: bool,
}

impl SheetPart {
    /// Parses this part of `text`, which was split.
    #[must_use]
    pub fn parse(&self, text: &str, origin: Origin) -> ParsedPart {
        let parse = |text: &str| Stylesheet::parse(text, origin, &mut ParseOptions::default());
        let (head, part) = (&text[self.head.clone()], &text[self.text.clone()]);
        if head.is_empty() {
            return ParsedPart {
                sheet: parse(part),
                continues: false,
            };
        }
        ParsedPart {
            sheet: parse(&[head, part].concat()),
            // (The rule may not be valid, and then no part has it.)
            continues: !parse(head).rules.is_empty(),
        }
    }
}

/// Cuts `text` between rules into parts of at least `least` bytes (the last may be shorter).
///
/// The rules are top-level ones, and those directly in a top-level `@layer`, `@media`,
/// `@supports` or `@container`, which can be all there is. [`Stylesheet::joined`] makes the
/// sheet of the whole from what the parts are parsed to.
///
/// It is one part if what a rule means depends on those before it (`@import`, `@namespace`),
/// or if where its rules end takes a tokenizer to say.
#[must_use]
pub fn split_stylesheet(text: &str, least: usize) -> Vec<SheetPart> {
    let least = least.max(1);
    let cuts = if text.len() < least.saturating_mul(2) {
        Vec::new()
    } else {
        cuts(text.as_bytes(), least).unwrap_or_default()
    };
    let (mut from, mut head) = (0, 0..0);
    let mut parts = Vec::with_capacity(cuts.len() + 1);
    for cut in cuts {
        parts.push(SheetPart {
            head,
            text: from..cut.at,
        });
        (from, head) = (cut.at, cut.head);
    }
    parts.push(SheetPart {
        head,
        text: from..text.len(),
    });
    parts
}

/// Where a part ends: after a `}`, and before the end of the text.
struct Cut {
    at: usize,
    /// The start of the rule that is open there.
    head: Range<usize>,
}

/// The rule, or what else there is between two, that is being read.
#[derive(Default)]
struct Item {
    /// Its first byte that is neither whitespace nor in a comment.
    first: Option<u8>,
}

impl Item {
    /// Whether it ends with its first block. (A custom property does not.)
    const fn ends_with_block(&self) -> bool {
        !matches!(self.first, Some(b'-' | b'\\'))
    }
}

fn cuts(text: &[u8], least: usize) -> Option<Vec<Cut>> {
    let mut cuts = Vec::new();
    let mut from = 0;
    let mut open = Vec::new();
    // What is read at the top level, and in the group there.
    let (mut outer, mut inner) = (Item::default(), Item::default());
    // The group, from its `@` to after its `{`.
    let mut group: Option<Range<usize>> = None;
    // Where the last escape outside of strings can end.
    let mut escape_end = 0;
    let mut at = 0;
    while let Some(&byte) = text.get(at) {
        at += 1;
        if byte == b'/' && text.get(at) == Some(&b'*') {
            at = comment_end(text, at + 1)?;
            continue;
        }
        if byte.is_ascii_whitespace() {
            continue;
        }
        let is_first = open.is_empty() && outer.first.is_none();
        match open.len() {
            0 => _ = outer.first.get_or_insert(byte),
            1 if byte != b'}' => _ = inner.first.get_or_insert(byte),
            _ => {}
        }
        match byte {
            b'"' | b'\'' => at = string_end(text, at, byte)?,
            b'\\' => {
                // (Six digits and a whitespace at most.)
                escape_end = at + 7;
                at += 1;
            }
            b'(' => {
                let name = name_before(text, at - 1);
                if name < escape_end {
                    // It may be spelled `\75rl(`.
                    return None;
                }
                if is_unquoted_url(text, name, at) {
                    at = url_end(text, at)?;
                } else {
                    open.push(b')');
                }
            }
            b'[' => open.push(b']'),
            b'{' => {
                if open.is_empty() {
                    inner = Item::default();
                    if let Some(group) = &mut group {
                        group.end = at;
                    }
                }
                open.push(b'}');
            }
            b')' | b']' | b'}' => {
                if open.pop() != Some(byte) {
                    return None;
                }
                if byte != b'}' || open.len() > 1 {
                    continue;
                }
                let head = if open.is_empty() {
                    outer = Item::default();
                    group = None;
                    0..0
                } else if let Some(group) = group.clone().filter(|_| open == *b"}") {
                    if !std::mem::take(&mut inner).ends_with_block() {
                        return None;
                    }
                    group
                } else {
                    continue;
                };
                if at - from >= least && at < text.len() {
                    cuts.push(Cut { at, head });
                    from = at;
                }
            }
            b';' if open.is_empty() && outer.first == Some(b'@') => {
                outer = Item::default();
                group = None;
            }
            b';' if open == *b"}" => inner = Item::default(),
            b'@' if open.is_empty() => {
                let rest = &text[at..];
                let (name, rest) =
                    rest.split_at(rest.iter().take_while(|byte| is_name(**byte)).count());
                let is_one = |names: &[&str]| {
                    (names.iter()).any(|one| name.eq_ignore_ascii_case(one.as_bytes()))
                };
                if is_one(&["import", "namespace"]) || rest.first() == Some(&b'\\') {
                    return None;
                }
                if is_first && is_one(&["layer", "media", "supports", "container"]) {
                    group = Some(at - 1..at);
                }
            }
            _ => {}
        }
    }
    Some(cuts)
}

const fn is_name(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') || byte >= 0x80
}

/// Where the name that ends at `end` starts.
fn name_before(text: &[u8], end: usize) -> usize {
    let name = text[..end].iter().rev().take_while(|byte| is_name(**byte));
    end - name.count()
}

/// Whether the name at `name`, whose parenthesis is open at `at`, starts a URL without quotes.
fn is_unquoted_url(text: &[u8], name: usize, at: usize) -> bool {
    text[name..at].eq_ignore_ascii_case(b"url(")
        && (name == 0 || !matches!(text[name - 1], b'#' | b'@'))
        && !text[at..]
            .iter()
            .find(|byte| !byte.is_ascii_whitespace())
            .is_some_and(|byte| matches!(byte, b'"' | b'\''))
}

/// After the comment whose text starts at `at`.
fn comment_end(text: &[u8], at: usize) -> Option<usize> {
    let length = text.get(at..)?.windows(2).position(|two| two == b"*/")?;
    Some(at + length + 2)
}

/// After the string that starts at `at` and ends with `quote`, if it does before its line.
fn string_end(text: &[u8], mut at: usize, quote: u8) -> Option<usize> {
    loop {
        match *text.get(at)? {
            b'\\' => at += 2,
            b'\n' | b'\r' | 0x0c => return None,
            byte if byte == quote => return Some(at + 1),
            _ => at += 1,
        }
    }
}

/// After the unquoted URL that starts at `at`. (One that is malformed ends there too.)
fn url_end(text: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match *text.get(at)? {
            b'\\' if matches!(text.get(at + 1), Some(b'\n' | b'\r' | 0x0c)) => return None,
            b'\\' => at += 2,
            b')' => return Some(at + 1),
            _ => at += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Stylesheet {
        Stylesheet::parse(text, Origin::Author, &mut ParseOptions::default())
    }

    /// The parts, each after what it is in.
    fn split(text: &str, least: usize) -> Vec<String> {
        let parts = split_stylesheet(text, least);
        let text = |part: &SheetPart| [&text[part.head.clone()], &text[part.text.clone()]].join("");
        parts.iter().map(text).collect()
    }

    #[test]
    fn parts_end_with_rules() {
        let text = "a{}p{d{color:red}e{color:blue}}f{content:'}'}g{}";
        let nested = "p{d{color:red}e{color:blue}}";
        assert_eq!(split(text, 1), ["a{}", nested, "f{content:'}'}", "g{}"]);
        assert_eq!(split(text, 7).len(), 3);
        assert_eq!(split(text, 1000), [text]);
    }

    #[test]
    fn rules_in_a_group_are_parted_too() {
        assert_eq!(
            split("@layer a;@layer b{c{}/*}*/d{};e{}}f{}", 1),
            [
                "@layer a;@layer b{c{}",
                "@layer b{/*}*/d{}",
                "@layer b{;e{}",
                "@layer b{}",
                "f{}"
            ]
        );
        // The block is in the value of the property, and no rule.
        let text = "@layer b{c{}--d:{}e{};f{}}";
        assert_eq!(split(text, 1), [text]);
        let text = "x @layer b{c{}d{}}";
        assert_eq!(split(text, 1), [text]);
    }

    #[test]
    fn what_depends_on_earlier_rules_is_one_part() {
        for text in [
            "a{}@import 'b';c{}",
            "a{}@NAMESPACE b url(c);d{}",
            r"a{}@\69mport 'b';c{}",
            "a{}b{content:'\n}c{}",
            "a{}]b{}",
            r"a{}b{c:\75rl(});d:e}f{}",
        ] {
            assert_eq!(split(text, 1), [text]);
        }
    }

    /// What `sheet` is, but where in the text its custom properties were.
    fn without_places(sheet: &Stylesheet) -> String {
        let text = format!("{sheet:?}");
        let mut pieces = text.split("Span {");
        let first = pieces.next().map(str::to_string);
        let rest = pieces.map(|piece| piece.split_once('}').map_or("", |(_, rest)| rest));
        first.into_iter().chain(rest.map(str::to_string)).collect()
    }

    /// Random pieces of stylesheets, most of them malformed.
    #[test]
    fn the_parts_have_the_rules_of_the_whole() {
        const PIECES: &[&str] = &[
            "a",
            ".b",
            "#c",
            "#url",
            "{",
            "}",
            "{",
            "}",
            "{",
            "}",
            "(",
            ")",
            "[",
            "]",
            ";",
            ":",
            "color:red",
            "width:1px;",
            "\"",
            "'",
            "\"}\"",
            "'{'",
            "\\",
            "\\}",
            "\\75rl(",
            "url(",
            "url( '",
            "URL(}",
            "myurl(",
            "@url(",
            "/*",
            "*/",
            "/*}*/",
            "@media all",
            "@layer x",
            "@layer y;",
            "@font-face",
            "@supports (color:red)",
            "<!--",
            "-->",
            "\n",
            " ",
            "\u{e9}",
            "a{color:red}",
            ".b:is(.c){width:2px}",
            "--x:{}",
            "url(\\)})",
            "url(a b'}')",
            "@layer z{",
            "@media (width>1px){",
            "@container (width>1px){",
            "@layer {",
            "@layer 1{",
        ];
        let mut state = 0x9e37_79b9_u32;
        let mut next = |below: usize| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as usize % below
        };
        let (mut split, mut grouped) = (0, 0);
        for _ in 0..30_000 {
            let mut text = String::new();
            for _ in 0..=next(14) {
                // (Whole rules between, or hardly any text would have two.)
                text += PIECES[next(PIECES.len())];
                if next(3) == 0 {
                    text += "a{color:red}";
                }
            }
            let parts = split_stylesheet(&text, 1 + next(20));
            let mut end = 0;
            for part in &parts {
                assert_eq!(part.text.start, std::mem::replace(&mut end, part.text.end));
                grouped += usize::from(!part.head.is_empty());
            }
            assert_eq!(end, text.len());
            let parsed = parts.iter().map(|part| part.parse(&text, Origin::Author));
            let sheet = Stylesheet::joined(Origin::Author, parsed);
            let whole = parse(&text);
            assert!(
                sheet == whole || without_places(&sheet) == without_places(&whole),
                "{text:?} in {parts:?}: {sheet:?} is not {whole:?}"
            );
            split += usize::from(parts.len() > 1);
        }
        assert!(split > 2_000 && grouped > 1_000, "{split} {grouped}");
    }
}
