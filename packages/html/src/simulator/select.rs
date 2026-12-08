//! The simulator's selector subset: compound selectors (`tag`, `*`, `#id`,
//! `.class`, `[attr]`, `[attr=value]`, `[attr~=value]`, `:first-child`,
//! `:last-child`, `:only-child`, `:scope`) joined by descendant
//! and child combinators, in comma-separated lists.

/// One compound selector.
#[derive(Debug, Clone, Default)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<(String, AttrTest)>,
    pseudo: Vec<Pseudo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pseudo {
    FirstChild,
    LastChild,
    OnlyChild,
    Scope,
}

#[derive(Debug, Clone)]
enum AttrTest {
    Present,
    Equals(String),
    Word(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
}

/// A complex selector, rightmost compound last.
#[derive(Debug, Clone)]
struct Complex {
    parts: Vec<(Combinator, Compound)>,
}

/// A parsed selector list.
#[derive(Debug, Clone)]
pub struct SelectorList(Vec<Complex>);

/// What selectors need from an element.
pub trait Element: Copy {
    /// The lower-case tag.
    fn tag(&self) -> &str;
    /// An attribute.
    fn attr(&self, name: &str) -> Option<&str>;
    /// The parent element, if any.
    fn parent(&self) -> Option<Self>;
    /// The element's position among its parent's element children, and
    /// their count.
    fn position(&self) -> (usize, usize);
}

impl SelectorList {
    /// Parse a selector list, or `None` when it uses unsupported syntax.
    pub fn parse(text: &str) -> Option<Self> {
        text.split(',')
            .map(|part| parse_complex(part.trim()))
            .collect::<Option<Vec<_>>>()
            .filter(|list| !list.is_empty())
            .map(Self)
    }

    /// Whether `element` matches any selector in the list.
    pub fn matches<E: Element>(&self, element: E) -> bool {
        self.0
            .iter()
            .any(|complex| matches_at(&complex.parts, element))
    }
}

fn parse_complex(text: &str) -> Option<Complex> {
    if text.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut combinator = Combinator::Descendant;
    let chars = text.chars();
    let mut current = String::new();
    let flush = |current: &mut String, combinator: &mut Combinator, parts: &mut Vec<_>| {
        if current.is_empty() {
            return Some(());
        }
        let compound = parse_compound(current)?;
        parts.push((*combinator, compound));
        current.clear();
        *combinator = Combinator::Descendant;
        Some(())
    };
    let mut in_brackets = false;
    for ch in chars {
        match ch {
            '[' => {
                in_brackets = true;
                current.push(ch);
            }
            ']' => {
                in_brackets = false;
                current.push(ch);
            }
            _ if in_brackets => current.push(ch),
            '>' => {
                flush(&mut current, &mut combinator, &mut parts)?;
                if parts.is_empty() {
                    return None;
                }
                combinator = Combinator::Child;
            }
            ch if ch.is_whitespace() => {
                flush(&mut current, &mut combinator, &mut parts)?;
            }
            '+' | '~' => return None,
            _ => current.push(ch),
        }
    }
    flush(&mut current, &mut combinator, &mut parts)?;
    (!parts.is_empty() && !in_brackets).then_some(Complex { parts })
}

fn parse_compound(text: &str) -> Option<Compound> {
    let mut compound = Compound::default();
    let mut rest = text;
    let name_end = rest.find(['#', '.', '[', ':']).unwrap_or(rest.len());
    let tag = &rest[..name_end];
    if !tag.is_empty() && tag != "*" {
        compound.tag = Some(tag.to_ascii_lowercase());
    }
    rest = &rest[name_end..];
    while let Some(first) = rest.chars().next() {
        match first {
            '#' | '.' => {
                let body = &rest[1..];
                let end = body.find(['#', '.', '[', ':']).unwrap_or(body.len());
                let name = &body[..end];
                if name.is_empty() {
                    return None;
                }
                if first == '#' {
                    compound.id = Some(name.to_string());
                } else {
                    compound.classes.push(name.to_string());
                }
                rest = &body[end..];
            }
            '[' => {
                let end = rest.find(']')?;
                let inner = &rest[1..end];
                let (attribute, check) = if let Some((name, value)) = inner.split_once("~=") {
                    (name.trim(), AttrTest::Word(unquote(value)))
                } else if let Some((name, value)) = inner.split_once('=') {
                    (name.trim(), AttrTest::Equals(unquote(value)))
                } else {
                    (inner.trim(), AttrTest::Present)
                };
                if attribute.is_empty() {
                    return None;
                }
                compound.attrs.push((attribute.to_ascii_lowercase(), check));
                rest = &rest[end + 1..];
            }
            ':' => {
                let body = &rest[1..];
                let end = body.find(['#', '.', '[', ':']).unwrap_or(body.len());
                compound.pseudo.push(match &body[..end] {
                    "first-child" => Pseudo::FirstChild,
                    "last-child" => Pseudo::LastChild,
                    "only-child" => Pseudo::OnlyChild,
                    "scope" => Pseudo::Scope,
                    _ => return None,
                });
                rest = &body[end..];
            }
            _ => return None,
        }
    }
    Some(compound)
}

fn unquote(value: &str) -> String {
    value.trim().trim_matches(['"', '\'']).to_string()
}

fn compound_matches<E: Element>(compound: &Compound, element: E) -> bool {
    compound.tag.as_ref().is_none_or(|tag| tag == element.tag())
        && compound
            .id
            .as_deref()
            .is_none_or(|id| element.attr("id") == Some(id))
        && compound.classes.iter().all(|class| {
            element
                .attr("class")
                .is_some_and(|classes| classes.split_whitespace().any(|c| c == class))
        })
        && compound.pseudo.iter().all(|pseudo| {
            let (index, count) = element.position();
            match pseudo {
                Pseudo::FirstChild => index == 0,
                Pseudo::LastChild => index + 1 == count,
                Pseudo::OnlyChild => count == 1,
                // Queries are scoped by their root; any ancestor stands in.
                Pseudo::Scope => true,
            }
        })
        && compound.attrs.iter().all(|(name, test)| {
            let value = element.attr(name);
            match test {
                AttrTest::Present => value.is_some(),
                AttrTest::Equals(expected) => value == Some(expected.as_str()),
                AttrTest::Word(word) => {
                    value.is_some_and(|value| value.split_whitespace().any(|w| w == word))
                }
            }
        })
}

fn matches_at<E: Element>(parts: &[(Combinator, Compound)], element: E) -> bool {
    let Some(((combinator, last), rest)) = parts.split_last() else {
        return true;
    };
    if !compound_matches(last, element) {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    match combinator {
        Combinator::Child => element
            .parent()
            .is_some_and(|parent| matches_at(rest, parent)),
        Combinator::Descendant => {
            let mut ancestor = element.parent();
            while let Some(at) = ancestor {
                if matches_at(rest, at) {
                    return true;
                }
                ancestor = at.parent();
            }
            false
        }
    }
}
