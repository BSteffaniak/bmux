//! Builds a tree of values that remember where they came from, so a value that does not
//! fit the requested type can point at its text.
//!
//! Table semantics (no table defined twice, dotted keys only extend tables they created,
//! arrays of tables) are checked here.

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::Datetime;
use crate::decode::{ScalarKind, decode_key, decode_scalar};
use crate::error::{Diagnostic, Diagnostics, Error, line_and_column};
use crate::parser::{Event, EventKind, parse_document, path_too_long};
use crate::span::Span;

/// A value and the span of its text.
#[derive(Debug)]
pub(crate) struct Node<'i> {
    pub(crate) span: Span,
    pub(crate) value: NodeValue<'i>,
}

#[derive(Debug)]
pub(crate) enum NodeValue<'i> {
    String(Cow<'i, str>),
    /// Digits without separators or radix prefix.
    Integer {
        digits: Cow<'i, str>,
        radix: u32,
    },
    /// The float's text without separators.
    Float(Cow<'i, str>),
    Boolean(bool),
    Datetime(Datetime),
    Array(NodeArray<'i>),
    Table(NodeTable<'i>),
}

impl NodeValue<'_> {
    pub(crate) const fn type_str(&self) -> &'static str {
        match self {
            Self::String(_) => "string",
            Self::Integer { .. } => "integer",
            Self::Float(_) => "float",
            Self::Boolean(_) => "boolean",
            Self::Datetime(_) => "datetime",
            Self::Array(_) => "array",
            Self::Table(_) => "table",
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct NodeArray<'i> {
    pub(crate) items: Vec<Node<'i>>,
    /// Built from `[[header]]`s.
    of_tables: bool,
}

/// A table entry: the span of the key that defined it, and its value.
#[derive(Debug)]
pub(crate) struct Entry<'i> {
    pub(crate) key_span: Span,
    pub(crate) node: Node<'i>,
}

#[derive(Debug, Default)]
pub(crate) struct NodeTable<'i> {
    pub(crate) entries: BTreeMap<Cow<'i, str>, Entry<'i>>,
    /// Created by a dotted key or header path rather than defined.
    implicit: bool,
    /// Created by a dotted key.
    dotted: bool,
    inline: bool,
}

/// A decoded key and the span of its text.
#[derive(Clone)]
struct Key<'i> {
    span: Span,
    name: Cow<'i, str>,
}

/// Parses a document into a tree whose root spans nothing.
pub(crate) fn parse(input: &str) -> Result<NodeTable<'_>, Error> {
    let mut diagnostics = Diagnostics::default();
    let events = parse_document(input, &mut diagnostics);
    if let Some(error) = diagnostics.into_error(input) {
        return Err(error);
    }
    let mut diagnostics = Diagnostics::default();
    let mut builder = Builder {
        input,
        events: &events,
        pos: 0,
        diagnostics: &mut diagnostics,
    };
    let root = builder.document();
    match diagnostics.into_error(input) {
        Some(error) => Err(error),
        None => Ok(root),
    }
}

/// The one-based line where the item at `path` is written, or where its nearest written
/// ancestor is. Array elements are named by their index. `None` when `input` is not TOML or
/// not even the first key is there.
#[must_use]
pub fn line_of(input: &str, path: &[&str]) -> Option<usize> {
    let root = parse(input).ok()?;
    let (first, rest) = path.split_first()?;
    let entry = root.entries.get(*first)?;
    let mut span = entry.key_span;
    let mut node = &entry.node;
    for segment in rest {
        let child = match &node.value {
            NodeValue::Table(table) => table
                .entries
                .get(*segment)
                .map(|entry| (entry.key_span, &entry.node)),
            NodeValue::Array(array) => segment
                .parse::<usize>()
                .ok()
                .and_then(|index| array.items.get(index))
                .map(|item| (item.span, item)),
            _ => None,
        };
        let Some(child) = child else { break };
        (span, node) = child;
    }
    Some(line_and_column(input.as_bytes(), span.start).0 + 1)
}

struct Builder<'i, 'e> {
    input: &'i str,
    events: &'e [Event],
    pos: usize,
    diagnostics: &'e mut Diagnostics,
}

struct Header<'i> {
    path: Vec<Key<'i>>,
    key: Option<Key<'i>>,
    span: Span,
    is_array: bool,
}

#[derive(Default)]
struct State<'i> {
    root: NodeTable<'i>,
    current_table: NodeTable<'i>,
    current_header: Option<Header<'i>>,
}

fn duplicate_key(at: Span) -> Diagnostic {
    Diagnostic::new("duplicate key").at(at)
}

fn cannot_extend(type_str: &str, at: Span) -> Diagnostic {
    Diagnostic::new(format!(
        "cannot extend value of type {type_str} with a dotted key"
    ))
    .at(at)
}

impl<'i> Builder<'i, '_> {
    fn next_event(&mut self) -> Option<Event> {
        let event = self.events.get(self.pos).copied()?;
        self.pos += 1;
        Some(event)
    }

    fn peek_kind(&self, ahead: usize) -> Option<EventKind> {
        self.events.get(self.pos + ahead).map(|event| event.kind)
    }

    fn document(&mut self) -> NodeTable<'i> {
        let mut state = State::default();
        while let Some(event) = self.next_event() {
            match event.kind {
                EventKind::StdTableOpen | EventKind::ArrayTableOpen => {
                    state.finish_table(self.diagnostics);
                    let header = self.table_header(event);
                    state.start_table(header, self.diagnostics);
                }
                EventKind::SimpleKey => {
                    let (path, key) = self.key(event);
                    let Some(key) = key else {
                        break;
                    };
                    let Some(mut separator) = self.next_event() else {
                        break;
                    };
                    if separator.kind == EventKind::Whitespace {
                        let Some(next) = self.next_event() else {
                            break;
                        };
                        separator = next;
                    }
                    if separator.kind != EventKind::KeyValSep {
                        break;
                    }
                    if self.peek_kind(0) == Some(EventKind::Whitespace) {
                        self.pos += 1;
                    }
                    let value = self.value();
                    state.capture_key_value(path, key, value, self.diagnostics);
                }
                _ => {}
            }
        }
        state.finish_table(self.diagnostics);
        state.root
    }

    fn table_header(&mut self, open: Event) -> Header<'i> {
        let mut header = Header {
            path: Vec::new(),
            key: None,
            span: open.span,
            is_array: open.kind == EventKind::ArrayTableOpen,
        };
        while let Some(event) = self.next_event() {
            match event.kind {
                EventKind::ArrayTableClose | EventKind::StdTableClose => {
                    header.span = header.span.append(event.span);
                    break;
                }
                EventKind::SimpleKey => {
                    let (path, key) = self.key(event);
                    header.path = path;
                    header.key = key;
                }
                _ => {}
            }
        }
        header
    }

    /// True when a `.` follows, possibly after whitespace.
    fn more_key(&self) -> bool {
        match self.peek_kind(0) {
            Some(EventKind::KeySep) => true,
            Some(EventKind::Whitespace) => self.peek_kind(1) == Some(EventKind::KeySep),
            _ => false,
        }
    }

    /// A dotted key: the path before the last part, and the last part.
    fn key(&mut self, first: Event) -> (Vec<Key<'i>>, Option<Key<'i>>) {
        let mut path = Vec::new();
        let mut last = None;
        let mut current = Some(first);
        if self.more_key() {
            while let Some(event) = self.next_event() {
                match event.kind {
                    EventKind::SimpleKey => {
                        current = Some(event);
                        if !self.more_key() {
                            break;
                        }
                    }
                    EventKind::KeySep => self.close_key(&mut current, &mut path, &mut last),
                    _ => {}
                }
            }
        }
        self.close_key(&mut current, &mut path, &mut last);
        if path_too_long(path.len()) {
            self.diagnostics.report(Diagnostic::new("recursion limit"));
            return (Vec::new(), None);
        }
        (path, last)
    }

    fn close_key(
        &mut self,
        current: &mut Option<Event>,
        path: &mut Vec<Key<'i>>,
        last: &mut Option<Key<'i>>,
    ) {
        let Some(event) = current.take() else {
            return;
        };
        let name = decode_key(
            &self.input[event.span.range()],
            event.encoding,
            event.span.start,
            self.diagnostics,
        );
        let key = Key {
            span: event.span,
            name,
        };
        if let Some(previous) = last.replace(key) {
            path.push(previous);
        }
    }

    fn value(&mut self) -> Node<'i> {
        if let Some(event) = self.next_event() {
            match event.kind {
                EventKind::InlineTableOpen => return self.inline_table(event),
                EventKind::ArrayOpen => return self.array(event),
                EventKind::Scalar => return self.scalar(event),
                _ => {}
            }
        }
        Node {
            span: Span::default(),
            value: NodeValue::Integer {
                digits: Cow::Borrowed("0"),
                radix: 10,
            },
        }
    }

    fn scalar(&mut self, event: Event) -> Node<'i> {
        let (decoded, kind) = decode_scalar(
            &self.input[event.span.range()],
            event.encoding,
            event.span.start,
            self.diagnostics,
        );
        let value = match kind {
            ScalarKind::String => NodeValue::String(decoded),
            ScalarKind::Boolean(flag) => NodeValue::Boolean(flag),
            ScalarKind::DateTime => NodeValue::Datetime(decoded.parse().unwrap_or_else(
                |error: crate::DatetimeParseError| {
                    self.diagnostics
                        .report(Diagnostic::new(error.to_string()).at(event.span));
                    Datetime::empty()
                },
            )),
            ScalarKind::Float => NodeValue::Float(decoded),
            ScalarKind::Integer(radix) => NodeValue::Integer {
                digits: decoded,
                radix: radix.value(),
            },
        };
        Node {
            span: event.span,
            value,
        }
    }

    fn nested_value(&mut self, event: Event) -> Option<Node<'i>> {
        match event.kind {
            EventKind::InlineTableOpen => Some(self.inline_table(event)),
            EventKind::ArrayOpen => Some(self.array(event)),
            EventKind::Scalar => Some(self.scalar(event)),
            _ => None,
        }
    }

    fn array(&mut self, open: Event) -> Node<'i> {
        let mut array = NodeArray::default();
        let mut close = open.span;
        let mut current = None;
        while let Some(event) = self.next_event() {
            close = event.span;
            match event.kind {
                EventKind::StdTableOpen
                | EventKind::ArrayTableOpen
                | EventKind::InlineTableClose
                | EventKind::SimpleKey
                | EventKind::KeySep
                | EventKind::KeyValSep
                | EventKind::StdTableClose
                | EventKind::ArrayTableClose => break,
                EventKind::InlineTableOpen | EventKind::ArrayOpen | EventKind::Scalar => {
                    current = self.nested_value(event);
                }
                EventKind::ValueSep => array.items.extend(current.take()),
                EventKind::ArrayClose => {
                    array.items.extend(current.take());
                    break;
                }
                EventKind::Error
                | EventKind::Whitespace
                | EventKind::Comment
                | EventKind::Newline => {}
            }
        }
        Node {
            span: open.span.append(close),
            value: NodeValue::Array(array),
        }
    }

    fn inline_table(&mut self, open: Event) -> Node<'i> {
        let mut table = NodeTable {
            inline: true,
            ..NodeTable::default()
        };
        let mut close = open.span;
        let mut current_key = None;
        let mut current_value = None;
        while let Some(event) = self.next_event() {
            close = event.span;
            match event.kind {
                EventKind::StdTableOpen
                | EventKind::ArrayTableOpen
                | EventKind::StdTableClose
                | EventKind::ArrayClose
                | EventKind::ArrayTableClose
                | EventKind::KeySep => break,
                EventKind::SimpleKey => {
                    let (path, key) = self.key(event);
                    if let Some(key) = key {
                        current_key = Some((path, key));
                    }
                }
                EventKind::InlineTableOpen | EventKind::ArrayOpen | EventKind::Scalar => {
                    current_value = self.nested_value(event);
                }
                EventKind::ValueSep | EventKind::InlineTableClose => {
                    if let (Some((path, key)), Some(value)) =
                        (current_key.take(), current_value.take())
                    {
                        insert_inline(&mut table, &path, key, value, self.diagnostics);
                    }
                    if event.kind == EventKind::InlineTableClose {
                        break;
                    }
                }
                EventKind::KeyValSep
                | EventKind::Error
                | EventKind::Whitespace
                | EventKind::Comment
                | EventKind::Newline => {}
            }
        }
        Node {
            span: open.span.append(close),
            value: NodeValue::Table(table),
        }
    }
}

fn insert_inline<'i>(
    table: &mut NodeTable<'i>,
    path: &[Key<'i>],
    key: Key<'i>,
    value: Node<'i>,
    diagnostics: &mut Diagnostics,
) {
    let Some(table) = descend_inline(table, path, diagnostics) else {
        return;
    };
    if table.dotted == path.is_empty() {
        diagnostics.report(duplicate_key(key.span));
        return;
    }
    insert_new(table, key, value, diagnostics);
}

fn insert_new<'i>(
    table: &mut NodeTable<'i>,
    key: Key<'i>,
    node: Node<'i>,
    diagnostics: &mut Diagnostics,
) {
    match table.entries.entry(key.name) {
        std::collections::btree_map::Entry::Vacant(vacant) => {
            vacant.insert(Entry {
                key_span: key.span,
                node,
            });
        }
        std::collections::btree_map::Entry::Occupied(_) => {
            diagnostics.report(duplicate_key(key.span));
        }
    }
}

fn implicit_table<'i>(key: &Key<'i>, dotted: bool, inline: bool) -> Entry<'i> {
    Entry {
        key_span: key.span,
        node: Node {
            span: key.span,
            value: NodeValue::Table(NodeTable {
                implicit: true,
                dotted,
                inline,
                ..NodeTable::default()
            }),
        },
    }
}

/// Walks a dotted key inside an inline table, creating its implicit tables.
fn descend_inline<'t, 'i>(
    mut table: &'t mut NodeTable<'i>,
    path: &[Key<'i>],
    diagnostics: &mut Diagnostics,
) -> Option<&'t mut NodeTable<'i>> {
    for key in path {
        let entry = table
            .entries
            .entry(key.name.clone())
            .or_insert_with(|| implicit_table(key, true, true));
        match &mut entry.node.value {
            NodeValue::Table(child) => {
                if !child.implicit {
                    diagnostics.report(duplicate_key(key.span));
                    return None;
                }
                table = child;
            }
            existing => {
                diagnostics.report(cannot_extend(existing.type_str(), key.span));
                return None;
            }
        }
    }
    Some(table)
}

/// Walks a header path or dotted key in the document, creating its implicit tables.
fn descend<'t, 'i>(
    mut table: &'t mut NodeTable<'i>,
    path: &[Key<'i>],
    dotted: bool,
    diagnostics: &mut Diagnostics,
) -> Option<&'t mut NodeTable<'i>> {
    for key in path {
        let entry = table
            .entries
            .entry(key.name.clone())
            .or_insert_with(|| implicit_table(key, dotted, false));
        table = match &mut entry.node.value {
            NodeValue::Array(array) => {
                if !array.of_tables {
                    diagnostics.report(cannot_extend("array", key.span));
                    return None;
                }
                let last = array
                    .items
                    .last_mut()
                    .expect("arrays of tables are never empty");
                match &mut last.value {
                    NodeValue::Table(child) => child,
                    existing => {
                        diagnostics.report(cannot_extend(existing.type_str(), key.span));
                        return None;
                    }
                }
            }
            NodeValue::Table(child) => {
                if child.inline {
                    diagnostics.report(cannot_extend("inline table", key.span));
                    return None;
                }
                if dotted && child.implicit {
                    child.dotted = true;
                }
                if dotted && !child.implicit {
                    diagnostics.report(duplicate_key(key.span));
                    return None;
                }
                child
            }
            existing => {
                diagnostics.report(cannot_extend(existing.type_str(), key.span));
                return None;
            }
        };
    }
    Some(table)
}

impl<'i> State<'i> {
    fn capture_key_value(
        &mut self,
        path: Vec<Key<'i>>,
        key: Key<'i>,
        value: Node<'i>,
        diagnostics: &mut Diagnostics,
    ) {
        let dotted = !path.is_empty();
        let Some(parent) = descend(&mut self.current_table, &path, dotted, diagnostics) else {
            return;
        };
        if dotted && !parent.implicit {
            diagnostics.report(duplicate_key(key.span));
            return;
        }
        insert_new(parent, key, value, diagnostics);
    }

    fn finish_table(&mut self, diagnostics: &mut Diagnostics) {
        let table = std::mem::take(&mut self.current_table);
        let Some(header) = self.current_header.take() else {
            self.root = table;
            return;
        };
        let Some(key) = header.key else {
            return;
        };
        let node = Node {
            span: header.span,
            value: NodeValue::Table(table),
        };
        let Some(parent) = descend(&mut self.root, &header.path, false, diagnostics) else {
            return;
        };
        if header.is_array {
            let key_span = key.span;
            let entry = parent.entries.entry(key.name).or_insert_with(|| Entry {
                key_span,
                node: Node {
                    span: header.span,
                    value: NodeValue::Array(NodeArray {
                        items: Vec::new(),
                        of_tables: true,
                    }),
                },
            });
            match &mut entry.node.value {
                NodeValue::Array(array) if array.of_tables => array.items.push(node),
                _ => diagnostics.report(duplicate_key(key_span)),
            }
        } else {
            parent.entries.insert(
                key.name,
                Entry {
                    key_span: key.span,
                    node,
                },
            );
        }
    }

    fn start_table(&mut self, header: Header<'i>, diagnostics: &mut Diagnostics) {
        // Looking the table up now points a duplicate at this header and keeps the children
        // of a table that so far was only implied.
        let parent = if header.is_array {
            None
        } else {
            descend(&mut self.root, &header.path, false, diagnostics)
        };
        if let (Some(parent), Some(key)) = (parent, &header.key)
            && let Some(existing) = parent.entries.remove(key.name.as_ref())
        {
            match existing.node.value {
                NodeValue::Table(table) if table.implicit && !table.dotted => {
                    self.current_table = table;
                }
                value => {
                    diagnostics.report(duplicate_key(key.span));
                    if let NodeValue::Table(table) = value {
                        self.current_table = table;
                    }
                }
            }
        }
        self.current_table.implicit = false;
        self.current_table.dotted = false;
        self.current_header = Some(header);
    }
}

#[cfg(test)]
mod line_tests {
    use super::line_of;

    #[test]
    fn lines_name_the_key_or_its_nearest_ancestor() {
        let text =
            "# é\n[a]\nb = 1\n\n[a.\"c.d\"]\nlist = [\n  1,\n  2,\n]\n[[t]]\nx = 1\n[[t]]\nx = 2\n";
        for (path, line) in [
            (&["a"][..], Some(2)),
            (&["a", "b"], Some(3)),
            (&["a", "c.d", "list"], Some(6)),
            (&["a", "c.d", "list", "1"], Some(8)),
            (&["a", "c.d", "missing"], Some(5)),
            (&["t", "1", "x"], Some(13)),
            (&["missing"], None),
            (&[], None),
        ] {
            assert_eq!(line_of(text, path), line, "{path:?}");
        }
        assert_eq!(line_of("a = ", &["a"]), None);
    }
}
