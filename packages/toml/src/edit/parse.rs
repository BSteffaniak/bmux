//! Reading a [`Document`], recording the text around every key, value and header.
//!
//! Whitespace and comments before a key or header become its prefix; those after a value or
//! header up to the end of its line become its suffix. Line breaks between items are implied
//! and written back by the encoder.

use super::{Array, ArrayOfTables, Decor, Document, Formatted, InlineTable, Item, Key, Table, Value};
use crate::decode::{ScalarKind, decode_key, decode_scalar};
use crate::error::{Diagnostic, Diagnostics, Error};
use crate::parser::{Event, EventKind, parse_document, path_too_long};
use crate::span::Span;
use crate::{Datetime, DatetimeParseError};

pub(super) fn document(input: &str) -> Result<Document, Error> {
    let mut diagnostics = Diagnostics::default();
    let events = parse_document(input, &mut diagnostics);
    if let Some(error) = diagnostics.into_error(input) {
        return Err(error);
    }
    let mut diagnostics = Diagnostics::default();
    let mut reader = Reader {
        input,
        events: &events,
        pos: 0,
        diagnostics: &mut diagnostics,
    };
    let document = reader.document();
    match diagnostics.into_error(input) {
        Some(error) => Err(error),
        None => Ok(document),
    }
}

struct Reader<'i, 'e> {
    input: &'i str,
    events: &'e [Event],
    pos: usize,
    diagnostics: &'e mut Diagnostics,
}

struct Header {
    path: Vec<SpannedKey>,
    key: Option<SpannedKey>,
    is_array: bool,
}

/// Spans whose text is not yet attached to anything.
#[derive(Default)]
struct State {
    root: Table,
    current_table: Table,
    current_trailing: Option<Span>,
    current_header: Option<Header>,
    current_position: isize,
}

fn extend(span: &mut Option<Span>, next: Span) {
    let current = span.get_or_insert(next);
    *current = current.append(next);
}

fn duplicate_key(at: Span) -> Diagnostic {
    Diagnostic::new("duplicate key").at(at)
}

fn cannot_extend(type_name: &str, at: Span) -> Diagnostic {
    Diagnostic::new(format!(
        "cannot extend value of type {type_name} with a dotted key"
    ))
    .at(at)
}

/// A key and where its text is, for error positions.
struct SpannedKey {
    key: Key,
    span: Span,
}

impl<'i> Reader<'i, '_> {
    fn text(&self, span: Span) -> String {
        self.input[span.range()].to_owned()
    }

    fn next_event(&mut self) -> Option<Event> {
        let event = self.events.get(self.pos).copied()?;
        self.pos += 1;
        Some(event)
    }

    fn peek_kind(&self, ahead: usize) -> Option<EventKind> {
        self.events.get(self.pos + ahead).map(|event| event.kind)
    }

    fn document(&mut self) -> Document {
        let mut state = State::default();
        while let Some(event) = self.next_event() {
            match event.kind {
                EventKind::StdTableOpen | EventKind::ArrayTableOpen => {
                    state.finish_table(self.diagnostics);
                    let prefix = self.take_trailing(&mut state);
                    let header = self.table_header(event);
                    let suffix = self.rest_of_line();
                    state.start_table(header, Decor::new(prefix, suffix), self.diagnostics);
                }
                EventKind::SimpleKey => {
                    let key_prefix = self.take_trailing(&mut state);
                    let (path, key) = self.key(event);
                    let Some(mut key) = key else {
                        break;
                    };
                    let Some(mut separator) = self.next_event() else {
                        break;
                    };
                    let mut key_suffix = String::new();
                    if separator.kind == EventKind::Whitespace {
                        key_suffix = self.text(separator.span);
                        let Some(next) = self.next_event() else {
                            break;
                        };
                        separator = next;
                    }
                    if separator.kind != EventKind::KeyValSep {
                        break;
                    }
                    key.key.leaf_decor = Decor::new(key_prefix, key_suffix);
                    let value_prefix = if self.peek_kind(0) == Some(EventKind::Whitespace) {
                        let whitespace = self.next_event().expect("peeked");
                        self.text(whitespace.span)
                    } else {
                        String::new()
                    };
                    let mut value = self.value();
                    let value_suffix = self.rest_of_line();
                    *value.decor_mut() = Decor::new(value_prefix, value_suffix);
                    state.capture_key_value(path, key, value, self.diagnostics);
                }
                EventKind::Whitespace | EventKind::Comment | EventKind::Newline => {
                    extend(&mut state.current_trailing, event.span);
                }
                _ => {}
            }
        }
        state.finish_table(self.diagnostics);
        let trailing = self.take_trailing(&mut state);
        Document {
            root: state.root,
            trailing,
        }
    }

    fn take_trailing(&self, state: &mut State) -> String {
        state
            .current_trailing
            .take()
            .map(|span| self.text(span))
            .unwrap_or_default()
    }

    /// Whitespace and a comment up to (not including) the end of the line.
    fn rest_of_line(&mut self) -> String {
        let mut span = None;
        while let Some(event) = self.next_event() {
            match event.kind {
                EventKind::Whitespace | EventKind::Comment => extend(&mut span, event.span),
                EventKind::Newline => break,
                _ => {}
            }
        }
        span.map(|span| self.text(span)).unwrap_or_default()
    }

    fn table_header(&mut self, open: Event) -> Header {
        let mut header = Header {
            path: Vec::new(),
            key: None,
            is_array: open.kind == EventKind::ArrayTableOpen,
        };
        let mut prefix = None;
        let mut suffix = None;
        while let Some(event) = self.next_event() {
            match event.kind {
                EventKind::ArrayTableClose | EventKind::StdTableClose => break,
                EventKind::SimpleKey => {
                    prefix.get_or_insert(event.span.before());
                    let (path, key) = self.key(event);
                    header.path = path;
                    header.key = key;
                    suffix.get_or_insert(event.span.after());
                }
                EventKind::Whitespace => {
                    if header.key.is_some() {
                        suffix = Some(event.span);
                    } else {
                        prefix = Some(event.span);
                    }
                }
                _ => {}
            }
        }
        if let Some(key) = header.key.as_mut() {
            let prefix = prefix.expect("a header has a key");
            let suffix = suffix.expect("a header has a key");
            key.key.leaf_decor = Decor::new(self.text(prefix), self.text(suffix));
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

    /// A dotted key: the parts before the last, and the last part. Whitespace around each
    /// part is recorded as its dotted decor.
    fn key(&mut self, first: Event) -> (Vec<SpannedKey>, Option<SpannedKey>) {
        let mut path = Vec::new();
        let mut last = None;
        let mut part = PartState {
            prefix: None,
            key: Some(first),
            suffix: None,
        };
        if self.more_key() {
            while let Some(event) = self.next_event() {
                match event.kind {
                    EventKind::SimpleKey => {
                        part.key = Some(event);
                        if !self.more_key() {
                            break;
                        }
                    }
                    EventKind::Whitespace => {
                        if part.key.is_some() {
                            part.suffix = Some(event.span);
                        } else {
                            part.prefix = Some(event.span);
                        }
                    }
                    EventKind::KeySep => self.close_key(&mut part, &mut path, &mut last),
                    _ => {}
                }
            }
        }
        self.close_key(&mut part, &mut path, &mut last);
        if path_too_long(path.len()) {
            self.diagnostics.report(Diagnostic::new("recursion limit"));
            return (Vec::new(), None);
        }
        (path, last)
    }

    fn close_key(
        &mut self,
        part: &mut PartState,
        path: &mut Vec<SpannedKey>,
        last: &mut Option<SpannedKey>,
    ) {
        let Some(event) = part.key.take() else {
            return;
        };
        let prefix = part.prefix.take().unwrap_or_else(|| event.span.before());
        let suffix = part.suffix.take().unwrap_or_else(|| event.span.after());
        let repr = self.text(event.span);
        let name = decode_key(
            &self.input[event.span.range()],
            event.encoding,
            event.span.start,
            self.diagnostics,
        );
        let key = SpannedKey {
            key: Key {
                name: name.into_owned(),
                repr: Some(repr),
                leaf_decor: Decor::EMPTY,
                dotted_decor: Decor::new(self.text(prefix), self.text(suffix)),
            },
            span: event.span,
        };
        if let Some(previous) = last.replace(key) {
            path.push(previous);
        }
    }

    fn value(&mut self) -> Value {
        if let Some(event) = self.next_event()
            && let Some(value) = self.nested_value(event)
        {
            return value;
        }
        Value::Integer(Formatted {
            value: 0,
            repr: Some(String::new()),
            decor: Decor::EMPTY,
        })
    }

    fn nested_value(&mut self, event: Event) -> Option<Value> {
        match event.kind {
            EventKind::InlineTableOpen => Some(self.inline_table(event)),
            EventKind::ArrayOpen => Some(self.array(event)),
            EventKind::Scalar => Some(self.scalar(event)),
            _ => None,
        }
    }

    fn scalar(&mut self, event: Event) -> Value {
        let repr = Some(self.text(event.span));
        let (decoded, kind) = decode_scalar(
            &self.input[event.span.range()],
            event.encoding,
            event.span.start,
            self.diagnostics,
        );
        let formatted = |value| Formatted {
            value,
            repr: repr.clone(),
            decor: Decor::EMPTY,
        };
        match kind {
            ScalarKind::String => Value::String(Formatted {
                value: decoded.into_owned(),
                repr,
                decor: Decor::EMPTY,
            }),
            ScalarKind::Boolean(flag) => Value::Boolean(formatted(flag)),
            ScalarKind::DateTime => {
                let datetime = decoded.parse().unwrap_or_else(|error: DatetimeParseError| {
                    self.diagnostics
                        .report(Diagnostic::new(error.to_string()).at(event.span));
                    Datetime::empty()
                });
                Value::Datetime(Formatted {
                    value: datetime,
                    repr,
                    decor: Decor::EMPTY,
                })
            }
            ScalarKind::Float => {
                let value = self.float(&decoded, event.span);
                Value::Float(Formatted {
                    value,
                    repr,
                    decor: Decor::EMPTY,
                })
            }
            ScalarKind::Integer(radix) => {
                let value = i64::from_str_radix(&decoded, radix.value()).unwrap_or_else(|_| {
                    self.diagnostics.report(
                        Diagnostic::new("integer number overflowed").at(event.span),
                    );
                    i64::MAX
                });
                Value::Integer(Formatted {
                    value,
                    repr,
                    decor: Decor::EMPTY,
                })
            }
        }
    }

    fn float(&mut self, decoded: &str, span: Span) -> f64 {
        match decoded.parse::<f64>() {
            Ok(value) => {
                let symbol = decoded
                    .strip_prefix(['+', '-'])
                    .unwrap_or(decoded)
                    .chars()
                    .all(|c| c.is_ascii_alphabetic());
                if value.is_infinite() && !symbol {
                    self.diagnostics.report(
                        Diagnostic::new("floating-point number overflowed").at(span),
                    );
                }
                value
            }
            Err(_) => {
                self.diagnostics
                    .report(Diagnostic::new("invalid float").at(span));
                f64::NAN
            }
        }
    }

    fn array(&mut self, open: Event) -> Value {
        let mut array = Array::default();
        let mut items = Items {
            trailing_start: Some(open.span.end),
            ..Items::default()
        };
        while let Some(event) = self.next_event() {
            match event.kind {
                EventKind::StdTableOpen
                | EventKind::ArrayTableOpen
                | EventKind::InlineTableClose
                | EventKind::SimpleKey
                | EventKind::KeySep
                | EventKind::KeyValSep
                | EventKind::StdTableClose
                | EventKind::ArrayTableClose => break,
                EventKind::Error => {}
                EventKind::InlineTableOpen | EventKind::ArrayOpen | EventKind::Scalar => {
                    let value = self.nested_value(event).expect("a value event");
                    items.trailing_start = None;
                    items.prefix.get_or_insert(event.span.before());
                    items.value = Some(value);
                }
                EventKind::ValueSep => {
                    self.finish_array_value(&mut items, event, &mut array);
                    items.trailing_start = Some(event.span.end);
                }
                EventKind::Whitespace | EventKind::Comment | EventKind::Newline => {
                    let decor = if items.value.is_none() {
                        &mut items.prefix
                    } else {
                        &mut items.suffix
                    };
                    extend(decor, event.span);
                }
                EventKind::ArrayClose => {
                    self.finish_array_value(&mut items, event, &mut array);
                    array.trailing_comma =
                        items.trailing_start.is_some() && !array.values.is_empty();
                    let start = items.trailing_start.unwrap_or(event.span.start);
                    array.trailing = self.text(Span::new(start, event.span.start));
                    break;
                }
            }
        }
        Value::Array(array)
    }

    fn finish_array_value(&self, items: &mut Items, event: Event, array: &mut Array) {
        if let Some(mut value) = items.value.take() {
            let prefix = items.prefix.take().expect("a value sets its prefix");
            let suffix = items.suffix.take().unwrap_or_else(|| event.span.before());
            *value.decor_mut() = Decor::new(self.text(prefix), self.text(suffix));
            array.values.push(value);
        }
    }

    fn inline_table(&mut self, open: Event) -> Value {
        let mut table = InlineTable::default();
        let mut items = Items {
            trailing_start: Some(open.span.end),
            ..Items::default()
        };
        let mut current_key: Option<(Vec<SpannedKey>, SpannedKey)> = None;
        let mut seen_key_val_sep = false;
        while let Some(event) = self.next_event() {
            match event.kind {
                EventKind::StdTableOpen
                | EventKind::ArrayTableOpen
                | EventKind::StdTableClose
                | EventKind::ArrayClose
                | EventKind::ArrayTableClose
                | EventKind::KeySep => break,
                EventKind::Error => {}
                EventKind::SimpleKey => {
                    let (path, key) = self.key(event);
                    items.trailing_start = None;
                    items.prefix.get_or_insert(event.span.before());
                    if let Some(key) = key {
                        current_key = Some((path, key));
                    }
                }
                EventKind::KeyValSep => {
                    seen_key_val_sep = true;
                    if let Some((_, key)) = current_key.as_mut() {
                        let prefix = items.prefix.take().expect("a key sets its prefix");
                        let suffix = items.suffix.take().unwrap_or_else(|| event.span.before());
                        key.key.leaf_decor = Decor::new(self.text(prefix), self.text(suffix));
                    }
                }
                EventKind::InlineTableOpen | EventKind::ArrayOpen | EventKind::Scalar => {
                    let value = self.nested_value(event).expect("a value event");
                    items.prefix.get_or_insert(event.span.before());
                    items.value = Some(value);
                }
                EventKind::ValueSep | EventKind::InlineTableClose => {
                    seen_key_val_sep = false;
                    if let (Some((path, key)), Some(value)) =
                        (current_key.take(), items.value.take())
                    {
                        let prefix = items.prefix.take().expect("a value sets its prefix");
                        let suffix = items.suffix.take().unwrap_or_else(|| event.span.before());
                        let decor = Decor::new(self.text(prefix), self.text(suffix));
                        insert_inline(&mut table, &path, key, value, decor, self.diagnostics);
                    }
                    if event.kind == EventKind::ValueSep {
                        items.trailing_start = Some(event.span.end);
                    } else {
                        table.trailing_comma =
                            items.trailing_start.is_some() && !table.entries.is_empty();
                        let start = items.trailing_start.unwrap_or(event.span.start);
                        table.trailing = self.text(Span::new(start, event.span.start));
                        break;
                    }
                }
                EventKind::Whitespace | EventKind::Comment | EventKind::Newline => {
                    let is_prefix = if seen_key_val_sep {
                        items.value.is_none()
                    } else {
                        current_key.is_none()
                    };
                    let decor = if is_prefix {
                        &mut items.prefix
                    } else {
                        &mut items.suffix
                    };
                    extend(decor, event.span);
                }
            }
        }
        Value::InlineTable(table)
    }
}

/// Text collected around the item being read inside an array or inline table.
#[derive(Default)]
struct Items {
    prefix: Option<Span>,
    value: Option<Value>,
    trailing_start: Option<usize>,
    suffix: Option<Span>,
}

/// Whitespace around the key part being read.
struct PartState {
    prefix: Option<Span>,
    key: Option<Event>,
    suffix: Option<Span>,
}

fn insert_inline(
    table: &mut InlineTable,
    path: &[SpannedKey],
    key: SpannedKey,
    mut value: Value,
    decor: Decor,
    diagnostics: &mut Diagnostics,
) {
    let Some(table) = descend_inline(table, path, diagnostics) else {
        return;
    };
    *value.decor_mut() = decor;
    if table.dotted == path.is_empty() {
        diagnostics.report(duplicate_key(key.span));
        return;
    }
    if table.entries.position(&key.key.name).is_some() {
        diagnostics.report(duplicate_key(key.span));
    } else {
        table.entries.items.push((key.key, Item::Value(value)));
    }
}

/// Walks a dotted key inside an inline table, creating its implicit tables.
fn descend_inline<'t>(
    mut table: &'t mut InlineTable,
    path: &[SpannedKey],
    diagnostics: &mut Diagnostics,
) -> Option<&'t mut InlineTable> {
    for part in path {
        let item = table.entries.entry_with(&part.key, || {
            Item::Value(Value::InlineTable(InlineTable {
                implicit: true,
                dotted: true,
                ..InlineTable::default()
            }))
        });
        match item {
            Item::Value(Value::InlineTable(child)) => {
                if !child.implicit {
                    diagnostics.report(duplicate_key(part.span));
                    return None;
                }
                table = child;
            }
            Item::Value(existing) => {
                diagnostics.report(cannot_extend(existing.type_name(), part.span));
                return None;
            }
            _ => unreachable!("inline tables hold only values"),
        }
    }
    Some(table)
}

/// Walks a header path or dotted key in the document, creating its implicit tables.
fn descend<'t>(
    mut table: &'t mut Table,
    path: &[SpannedKey],
    dotted: bool,
    diagnostics: &mut Diagnostics,
) -> Option<&'t mut Table> {
    for part in path {
        let item = table.entries.entry_with(&part.key, || {
            Item::Table(Table {
                implicit: true,
                dotted,
                ..Table::default()
            })
        });
        table = match item {
            Item::ArrayOfTables(array) => array.tables.last_mut().expect("never empty"),
            Item::Table(child) => {
                if dotted && child.implicit {
                    child.dotted = true;
                }
                if dotted && !child.implicit {
                    diagnostics.report(duplicate_key(part.span));
                    return None;
                }
                child
            }
            Item::Value(existing) => {
                diagnostics.report(cannot_extend(existing.type_name(), part.span));
                return None;
            }
            Item::None => unreachable!("the reader never stores placeholders"),
        };
    }
    Some(table)
}

impl State {
    fn capture_key_value(
        &mut self,
        path: Vec<SpannedKey>,
        key: SpannedKey,
        value: Value,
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
        if parent.entries.position(&key.key.name).is_some() {
            diagnostics.report(duplicate_key(key.span));
        } else {
            parent.entries.items.push((key.key, Item::Value(value)));
        }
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
        let Some(parent) = descend(&mut self.root, &header.path, false, diagnostics) else {
            return;
        };
        if header.is_array {
            let item = parent
                .entries
                .entry_with(&key.key, || Item::ArrayOfTables(ArrayOfTables::default()));
            match item {
                Item::ArrayOfTables(array) => array.tables.push(table),
                _ => diagnostics.report(duplicate_key(key.span)),
            }
        } else if let Some(index) = parent.entries.position(&key.key.name) {
            parent.entries.items[index].1 = Item::Table(table);
        } else {
            parent.entries.items.push((key.key, Item::Table(table)));
        }
    }

    fn start_table(&mut self, header: Header, decor: Decor, diagnostics: &mut Diagnostics) {
        // Looking the table up now points a duplicate at this header and keeps the children
        // of a table that so far was only implied.
        let parent = if header.is_array {
            None
        } else {
            descend(&mut self.root, &header.path, false, diagnostics)
        };
        if let (Some(parent), Some(key)) = (parent, &header.key)
            && let Some((_, existing)) = parent.entries.remove_entry(&key.key.name)
        {
            match existing {
                Item::Table(table) if table.implicit && !table.dotted => {
                    self.current_table = table;
                }
                existing => {
                    diagnostics.report(duplicate_key(key.span));
                    if let Item::Table(table) = existing {
                        self.current_table = table;
                    }
                }
            }
        }
        self.current_position += 1;
        self.current_table.decor = decor;
        self.current_table.implicit = false;
        self.current_table.dotted = false;
        self.current_table.position = Some(self.current_position);
        self.current_header = Some(header);
    }
}
