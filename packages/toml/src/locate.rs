//! Finds where a value is written in a document.

use std::ops::Range;

use crate::tree::{Node, NodeTable, NodeValue, parse};

/// One step from a document's root to a value in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathPart<'a> {
    /// The entry of a table with this key.
    Key(&'a str),
    /// The item of an array at this position, counted from zero.
    Index(usize),
}

/// The bytes of `input` where the value at `path` is written: its key for a table entry, the
/// item itself for an array item. When the document does not go that deep, the nearest part of
/// the path that it has. `None` when it has none of it, or is not valid TOML.
///
/// ```
/// use bmux_toml::{PathPart, locate};
/// let text = "[general]\nlimit = 3\n";
/// let span = locate(text, &[PathPart::Key("general"), PathPart::Key("limit")]);
/// assert_eq!(&text[span.unwrap()], "limit");
/// ```
#[must_use]
pub fn locate(input: &str, path: &[PathPart<'_>]) -> Option<Range<usize>> {
    let root = parse(input).ok()?;
    let (PathPart::Key(first), rest) = path.split_first()? else {
        return None;
    };
    let (mut found, mut node) = entry(&root, first)?;
    for part in rest {
        let next = match (part, &node.value) {
            (PathPart::Key(key), NodeValue::Table(table)) => entry(table, key),
            (PathPart::Index(index), NodeValue::Array(array)) => array
                .items
                .get(*index)
                .map(|item| (item.span.range(), item)),
            _ => None,
        };
        let Some(next) = next else { break };
        (found, node) = next;
    }
    Some(found)
}

fn entry<'t, 'i>(table: &'t NodeTable<'i>, key: &str) -> Option<(Range<usize>, &'t Node<'i>)> {
    let entry = table.entries.get(key)?;
    Some((entry.key_span.range(), &entry.node))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at<'t>(text: &'t str, path: &[PathPart<'_>]) -> Option<(usize, &'t str)> {
        let span = locate(text, path)?;
        Some((text[..span.start].matches('\n').count() + 1, &text[span]))
    }

    #[test]
    fn finds_keys_items_and_the_nearest_part() {
        use PathPart::{Index, Key};
        let text =
            "a = 1\n[b.c]\n\"d e\" = [1,\n  22]\nf.g = { h = true }\n[[t]]\nx = 1\n[[t]]\nx = 2\n";
        assert_eq!(at(text, &[Key("a")]), Some((1, "a")));
        assert_eq!(
            at(text, &[Key("b"), Key("c"), Key("d e")]),
            Some((3, "\"d e\""))
        );
        assert_eq!(
            at(text, &[Key("b"), Key("c"), Key("d e"), Index(1)]),
            Some((4, "22"))
        );
        assert_eq!(
            at(text, &[Key("b"), Key("c"), Key("f"), Key("g"), Key("h")]),
            Some((5, "h"))
        );
        assert_eq!(at(text, &[Key("t"), Index(1), Key("x")]), Some((9, "x")));
        // `missing` is not there, `c` is.
        assert_eq!(
            at(text, &[Key("b"), Key("c"), Key("missing")]),
            Some((2, "c"))
        );
        assert_eq!(at(text, &[Key("missing")]), None);
        assert_eq!(at(text, &[]), None);
        assert_eq!(at("a = ", &[Key("a")]), None);
    }
}
