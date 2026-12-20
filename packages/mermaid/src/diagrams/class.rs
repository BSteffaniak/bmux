//! Class diagrams (`classDiagram`): AST, parser, and layout through the layered graph engine.

use std::collections::BTreeMap;

#[cfg(feature = "layout")]
use super::common::resolve_style;
use super::common::{parse_class_def, parse_click, tokens};
#[cfg(feature = "layout")]
use crate::config::Config;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::layout::graph::{Endpoint, GraphCluster, GraphEdge, GraphNode, GraphSpec, layout_graph};
use crate::model::Direction;
#[cfg(feature = "layout")]
use crate::model::Marker;
#[cfg(feature = "layout")]
use crate::model::{LineKind, NodeShape, Role};
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, LineItem, Point, Rect, RectItem, Scene, TextItem};
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::{Label, TextRun};
use crate::text::{decode_entities, label_from_raw, sanitize};

/// Member kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemberKind {
    /// A field.
    #[default]
    Attribute,
    /// A method (has parentheses).
    Method,
}

/// Static / abstract classifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Classifier {
    /// Neither.
    #[default]
    None,
    /// `$`: drawn underlined in Mermaid (bold here).
    Static,
    /// `*`: drawn italic.
    Abstract,
}

/// A class member.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Member {
    /// Display text (generics converted to `<T>`, classifier removed).
    pub text: String,
    /// Field or method.
    pub kind: MemberKind,
    /// `+ - # ~` visibility.
    pub visibility: Option<char>,
    /// Static / abstract.
    pub classifier: Classifier,
}

/// A class.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Class {
    /// Id.
    pub id: String,
    /// Display label (`class A["Label"]`), defaults to the id.
    pub label: Option<String>,
    /// Generic parameter (`class A~T~`), displayed as `A<T>`.
    pub generic: Option<String>,
    /// Annotations (`<<interface>>`).
    pub annotations: Vec<String>,
    /// Members in declaration order.
    pub members: Vec<Member>,
    /// CSS classes.
    pub classes: Vec<String>,
    /// Inline style.
    pub style: Style,
    /// Link from `click` / `link`.
    pub link: Option<String>,
    /// Tooltip.
    pub tooltip: Option<String>,
    /// Enclosing namespace.
    pub namespace: Option<usize>,
    /// First mention.
    pub span: Span,
}

/// A relation end decoration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RelationEnd {
    /// Plain.
    #[default]
    None,
    /// `<|` / `|>`.
    Inheritance,
    /// `*`.
    Composition,
    /// `o`.
    Aggregation,
    /// `<` / `>`.
    Association,
    /// `()`.
    Lollipop,
}

impl RelationEnd {
    #[cfg(feature = "layout")]
    pub(crate) const fn marker(self) -> Marker {
        match self {
            Self::None => Marker::None,
            Self::Inheritance => Marker::Triangle,
            Self::Composition => Marker::Diamond,
            Self::Aggregation => Marker::DiamondOpen,
            Self::Association => Marker::Arrow,
            Self::Lollipop => Marker::Lollipop,
        }
    }
}

/// A relation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Relation {
    /// Left class.
    pub from: String,
    /// Right class.
    pub to: String,
    /// Decoration at the left class.
    pub start: RelationEnd,
    /// Decoration at the right class.
    pub end: RelationEnd,
    /// `..` lines are dotted.
    pub dotted: bool,
    /// Cardinality near the left class.
    pub from_cardinality: Option<String>,
    /// Cardinality near the right class.
    pub to_cardinality: Option<String>,
    /// Label after `:`.
    pub label: Option<String>,
    /// Source span.
    pub span: Span,
}

/// A note.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Note {
    /// The class it is attached to.
    pub target: Option<String>,
    /// Text (may contain `\n` / `<br>`).
    pub text: String,
    /// Source span.
    pub span: Span,
}

/// A namespace.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Namespace {
    /// Name.
    pub name: String,
    /// Enclosing namespace.
    pub parent: Option<usize>,
}

/// A parsed class diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClassDiagram {
    /// Direction.
    pub direction: Direction,
    /// Classes in first-mention order.
    pub classes: Vec<Class>,
    /// Relations.
    pub relations: Vec<Relation>,
    /// Notes.
    pub notes: Vec<Note>,
    /// Namespaces.
    pub namespaces: Vec<Namespace>,
    /// `classDef`s.
    pub class_defs: BTreeMap<String, Style>,
}

impl ClassDiagram {
    /// A class by id.
    #[must_use]
    pub fn class(&self, id: &str) -> Option<&Class> {
        self.classes.iter().find(|c| c.id == id)
    }
}

/// Convert Mermaid generics (`List~int~`) to angle brackets (`List<int>`).
#[must_use]
pub fn generics(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (index, &ch) in chars.iter().enumerate() {
        if ch == '~' {
            let opening = chars
                .get(index + 1)
                .is_some_and(|c| c.is_alphanumeric() || *c == '_')
                && index > 0
                && chars[index - 1] != '~';
            out.push(if opening { '<' } else { '>' });
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parse a member line (`+int id`, `+getId()$ int`, `someAbstract()*`).
#[must_use]
pub fn parse_member(raw: &str) -> Member {
    let mut text = sanitize(&decode_entities(raw.trim()));
    let mut visibility = None;
    if let Some(first) = text.chars().next()
        && matches!(first, '+' | '-' | '#' | '~')
    {
        visibility = Some(first);
        text = text[1..].trim_start().to_string();
    }
    let kind = if text.contains('(') {
        MemberKind::Method
    } else {
        MemberKind::Attribute
    };
    let mut classifier = Classifier::None;
    // The classifier follows the closing parenthesis (methods) or ends the line (fields).
    let marker_at = match kind {
        MemberKind::Method => text.rfind(')').map(|i| i + 1),
        MemberKind::Attribute => text.len().checked_sub(1),
    };
    if let Some(at) = marker_at
        && let Some(ch) = text[at..].chars().next()
        && (ch == '$' || ch == '*')
    {
        classifier = if ch == '$' {
            Classifier::Static
        } else {
            Classifier::Abstract
        };
        text.replace_range(at..=at, "");
    }
    let text = generics(text.trim());
    let text = match visibility {
        Some(v) => format!("{v}{text}"),
        None => text,
    };
    Member {
        text,
        kind,
        visibility,
        classifier,
    }
}

struct Parser {
    diagram: ClassDiagram,
    index: BTreeMap<String, usize>,
    namespace_stack: Vec<usize>,
}

fn is_id_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '.'
}

/// Parse a class diagram.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &crate::source::Preprocessed) -> ParseResult<ClassDiagram> {
    let src = pre.body.as_str();
    let mut parser = Parser {
        diagram: ClassDiagram::default(),
        index: BTreeMap::new(),
        namespace_stack: Vec::new(),
    };
    let start = crate::parse_util::after_keyword_line(src, pre.keyword_span.end);
    let rest_of_header = src[pre.keyword_span.end..start].trim();
    if !rest_of_header.is_empty() {
        return Err(ParseError::new(
            Span::new(
                pre.keyword_span.end,
                start.saturating_sub(1).max(pre.keyword_span.end),
            ),
            format!("unexpected `{rest_of_header}` after classDiagram"),
        ));
    }
    let lines: Vec<(Span, &str)> = crate::parse_util::lines_from(src, start).collect();
    let mut index = 0;
    while index < lines.len() {
        index = parser.statement(&lines, index)?;
    }
    if let Some(&open) = parser.namespace_stack.last() {
        return Err(ParseError::new(
            Span::new(src.len(), src.len()),
            format!(
                "namespace `{}` is not closed",
                parser.diagram.namespaces[open].name
            ),
        )
        .with_help("close the namespace with }"));
    }
    Ok(parser.diagram)
}

impl Parser {
    fn class_index(&mut self, id: &str, span: Span) -> usize {
        if let Some(&index) = self.index.get(id) {
            return index;
        }
        self.diagram.classes.push(Class {
            id: id.to_string(),
            namespace: self.namespace_stack.last().copied(),
            span,
            ..Class::default()
        });
        let index = self.diagram.classes.len() - 1;
        self.index.insert(id.to_string(), index);
        index
    }

    /// Parse one statement starting at line `index`; returns the next line index.
    #[allow(clippy::too_many_lines)] // One branch per statement keyword.
    fn statement(&mut self, lines: &[(Span, &str)], index: usize) -> ParseResult<usize> {
        let (span, line) = lines[index];
        let line = line.trim_end_matches(';').trim();
        if line == "}" {
            if self.namespace_stack.pop().is_none() {
                return Err(ParseError::new(
                    span,
                    "`}` without an open namespace or class",
                ));
            }
            return Ok(index + 1);
        }
        let (word, rest) = split_word(line);
        match word {
            "direction" => {
                self.diagram.direction = Direction::parse(rest).ok_or_else(|| {
                    ParseError::new(span, format!("unknown direction `{rest}`"))
                        .with_help("use TB, BT, LR or RL")
                })?;
                return Ok(index + 1);
            }
            "namespace" => {
                let name = rest.trim_end_matches('{').trim();
                if name.is_empty() {
                    return Err(ParseError::new(span, "namespace needs a name"));
                }
                self.diagram.namespaces.push(Namespace {
                    name: name.to_string(),
                    parent: self.namespace_stack.last().copied(),
                });
                let opened = self.diagram.namespaces.len() - 1;
                if rest.ends_with('{') {
                    self.namespace_stack.push(opened);
                    return Ok(index + 1);
                }
                // `namespace X` followed by `{` on the next line.
                if lines.get(index + 1).is_some_and(|(_, l)| l.trim() == "{") {
                    self.namespace_stack.push(opened);
                    return Ok(index + 2);
                }
                return Err(ParseError::new(
                    span,
                    "expected `{` after the namespace name",
                ));
            }
            "class" => return self.class_statement(lines, index, rest),
            "classDef" => {
                let (names, style) = parse_class_def(rest)
                    .ok_or_else(|| ParseError::new(span, "classDef needs a class name"))?;
                for name in names {
                    self.diagram
                        .class_defs
                        .entry(name)
                        .or_default()
                        .extend(&style);
                }
                return Ok(index + 1);
            }
            "cssClass" => {
                let parts = tokens(rest);
                let (Some((ids, _)), Some((class, _))) = (parts.first(), parts.get(1)) else {
                    return Err(ParseError::new(
                        span,
                        "expected `cssClass \"ids\" className`",
                    ));
                };
                for id in ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let i = self.class_index(id, span);
                    self.diagram.classes[i].classes.push(class.clone());
                }
                return Ok(index + 1);
            }
            "style" => {
                let (id, style) = split_word(rest);
                if id.is_empty() {
                    return Err(ParseError::new(span, "expected `style <id> <styles>`"));
                }
                let i = self.class_index(id, span);
                self.diagram.classes[i].style.extend(&Style::parse(style));
                return Ok(index + 1);
            }
            "click" | "link" | "callback" => {
                let mut click = parse_click(rest)
                    .ok_or_else(|| ParseError::new(span, format!("expected `{word} <id> ...`")))?;
                if word == "link" && click.link.is_none() {
                    click.link = click.callback.take();
                }
                if word == "link" {
                    // `link A "url" "tooltip"` keeps the URL quoted.
                    let parts = tokens(rest);
                    if let Some((url, true)) = parts.get(1) {
                        click.link = Some(url.clone());
                        click.tooltip = parts.get(2).map(|(t, _)| sanitize(t));
                    }
                }
                let i = self.class_index(&click.id, span);
                let class = &mut self.diagram.classes[i];
                if click.link.is_some() {
                    class.link = click.link;
                }
                if click.tooltip.is_some() {
                    class.tooltip = click.tooltip;
                }
                return Ok(index + 1);
            }
            "note" => {
                let (target, text_part) = rest.strip_prefix("for ").map_or((None, rest), |after| {
                    let (id, text) = split_word(after.trim());
                    (Some(id.to_string()), text)
                });
                let text = text_part.trim();
                if !(text.len() >= 2 && text.starts_with('"') && text.ends_with('"')) {
                    return Err(ParseError::new(span, "note text must be quoted")
                        .with_help("write note for A \"text\""));
                }
                if let Some(target) = &target {
                    self.class_index(target, span);
                }
                self.diagram.notes.push(Note {
                    target,
                    text: text[1..text.len() - 1].to_string(),
                    span,
                });
                return Ok(index + 1);
            }
            _ => {}
        }
        if let Some(inner) = line.strip_prefix("<<") {
            let Some(close) = inner.find(">>") else {
                return Err(ParseError::new(span, "annotation is not closed")
                    .with_help("write <<interface>> ClassName"));
            };
            let annotation = inner[..close].trim().to_string();
            let id = inner[close + 2..].trim();
            if id.is_empty() {
                return Err(ParseError::new(span, "annotation needs a class name"));
            }
            let i = self.class_index(id, span);
            self.diagram.classes[i].annotations.push(annotation);
            return Ok(index + 1);
        }
        self.relation_or_member(span, line)?;
        Ok(index + 1)
    }

    fn class_statement(
        &mut self,
        lines: &[(Span, &str)],
        index: usize,
        rest: &str,
    ) -> ParseResult<usize> {
        let (span, _) = lines[index];
        let mut cursor = crate::parse_util::Cursor::new(rest, 0);
        let id = take_class_id(&mut cursor);
        if id.is_empty() {
            return Err(ParseError::new(span, "expected a class name after `class`"));
        }
        let i = self.class_index(&id, span);
        if cursor.eat("~") {
            let generic = cursor.take_while(|c| c != '~');
            if !cursor.eat("~") {
                return Err(ParseError::new(span, "generic type is not closed")
                    .with_help("write class Name~T~"));
            }
            self.diagram.classes[i].generic = Some(generics(generic));
        }
        cursor.skip_spaces();
        if cursor.eat("[") {
            let text = cursor.take_while(|c| c != ']');
            if !cursor.eat("]") {
                return Err(ParseError::new(span, "class label is not closed")
                    .with_help("write class Name[\"Label\"]"));
            }
            self.diagram.classes[i].label = Some(label_from_raw(text).to_plain());
        }
        cursor.skip_spaces();
        while cursor.eat(":::") {
            let class = cursor.take_while(|c| c.is_alphanumeric() || c == '_' || c == '-');
            self.diagram.classes[i].classes.push(class.to_string());
            cursor.skip_spaces();
        }
        if cursor.eat("{") {
            // Members until `}`; the body may start on this line.
            let mut body: Vec<(Span, String)> = Vec::new();
            let tail = cursor.rest().trim().to_string();
            let mut next = index + 1;
            let mut closed = false;
            if let Some(close) = tail.find('}') {
                body.push((span, tail[..close].to_string()));
                closed = true;
            } else if !tail.is_empty() {
                body.push((span, tail));
            }
            while !closed {
                let Some(&(line_span, line)) = lines.get(next) else {
                    return Err(
                        ParseError::new(span, format!("class `{id}` body is not closed"))
                            .with_help("close the class body with }"),
                    );
                };
                next += 1;
                if let Some(close) = line.find('}') {
                    body.push((line_span, line[..close].to_string()));
                    closed = true;
                } else {
                    body.push((line_span, line.to_string()));
                }
            }
            for (_, member) in body {
                let member = member.trim();
                if member.is_empty() {
                    continue;
                }
                if let Some(inner) = member.strip_prefix("<<") {
                    let annotation = inner.trim_end_matches(">>").trim().to_string();
                    self.diagram.classes[i].annotations.push(annotation);
                } else {
                    self.diagram.classes[i].members.push(parse_member(member));
                }
            }
            return Ok(next);
        }
        let leftover = cursor.rest().trim();
        if !leftover.is_empty() {
            return Err(ParseError::new(
                span,
                format!("unexpected `{leftover}` after class `{id}`"),
            ));
        }
        Ok(index + 1)
    }

    fn relation_or_member(&mut self, span: Span, line: &str) -> ParseResult<()> {
        let mut cursor = crate::parse_util::Cursor::new(line, 0);
        let from = take_class_id(&mut cursor);
        if from.is_empty() {
            return Err(
                ParseError::new(span, format!("unexpected `{line}`")).with_help(
                    "expected a class, a relation such as A <|-- B, or a member such as A : +field",
                ),
            );
        }
        let from_span = span;
        // Generic on a plain mention: `Square~Shape~ : ...`.
        if cursor.eat("~") {
            let generic = cursor.take_while(|c| c != '~');
            cursor.eat("~");
            let i = self.class_index(&from, from_span);
            self.diagram.classes[i].generic = Some(generics(generic));
        }
        cursor.skip_spaces();
        if cursor.starts_with(":::") {
            let i = self.class_index(&from, from_span);
            while cursor.eat(":::") {
                let class = cursor.take_while(|c| c.is_alphanumeric() || c == '_' || c == '-');
                self.diagram.classes[i].classes.push(class.to_string());
            }
            cursor.skip_spaces();
        }
        if cursor.eof() {
            self.class_index(&from, from_span);
            return Ok(());
        }
        if cursor.peek() == Some(':') && !cursor.starts_with("::") {
            cursor.bump();
            let member = cursor.rest().trim();
            let i = self.class_index(&from, from_span);
            if let Some(inner) = member.strip_prefix("<<") {
                self.diagram.classes[i]
                    .annotations
                    .push(inner.trim_end_matches(">>").trim().to_string());
            } else if !member.is_empty() {
                self.diagram.classes[i].members.push(parse_member(member));
            }
            return Ok(());
        }
        let from_card = take_quoted(&mut cursor);
        cursor.skip_spaces();
        let op_start = cursor.pos;
        let Some((start, dotted, end)) = take_relation_op(&mut cursor) else {
            return Err(ParseError::new(
                Span::new(span.start + op_start, span.start + (op_start + 2).min(line.len())),
                format!("unexpected `{}`", cursor.rest().split_whitespace().next().unwrap_or("")),
            )
            .with_help("relations look like A <|-- B, A *-- B, A o-- B, A --> B, A ..> B, A ..|> B, A -- B or A .. B"));
        };
        cursor.skip_spaces();
        let to_card = take_quoted(&mut cursor);
        cursor.skip_spaces();
        let to = take_class_id(&mut cursor);
        if to.is_empty() {
            return Err(ParseError::new(
                span,
                "relation needs a class on both sides",
            ));
        }
        if cursor.eat("~") {
            let generic = cursor.take_while(|c| c != '~');
            cursor.eat("~");
            let i = self.class_index(&to, span);
            self.diagram.classes[i].generic = Some(generics(generic));
        }
        cursor.skip_spaces();
        let label = if cursor.eat(":") {
            Some(cursor.rest().trim().to_string()).filter(|l| !l.is_empty())
        } else if cursor.eof() {
            None
        } else {
            return Err(ParseError::new(
                span,
                format!("unexpected `{}` after relation", cursor.rest().trim()),
            )
            .with_help("add a label with `: text`"));
        };
        self.class_index(&from, span);
        self.class_index(&to, span);
        self.diagram.relations.push(Relation {
            from,
            to,
            start,
            end,
            dotted,
            from_cardinality: from_card,
            to_cardinality: to_card,
            label,
            span,
        });
        Ok(())
    }
}

fn split_word(line: &str) -> (&str, &str) {
    line.find(char::is_whitespace)
        .map_or((line, ""), |at| (&line[..at], line[at..].trim()))
}

fn take_class_id(cursor: &mut crate::parse_util::Cursor<'_>) -> String {
    cursor.skip_spaces();
    if cursor.eat("`") {
        let id = cursor.take_while(|c| c != '`');
        cursor.eat("`");
        return id.to_string();
    }
    let start = cursor.pos;
    loop {
        match cursor.peek() {
            Some(c) if c.is_alphanumeric() || c == '_' => {
                cursor.bump();
            }
            // `-` and `.` only inside an id, never starting a relation (`--`, `..`, `-.`).
            Some('-' | '.')
                if cursor.pos > start
                    && cursor
                        .peek2()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_') =>
            {
                cursor.bump();
            }
            _ => break,
        }
    }
    let _ = is_id_char;
    cursor.src[start..cursor.pos].to_string()
}

fn take_quoted(cursor: &mut crate::parse_util::Cursor<'_>) -> Option<String> {
    cursor.skip_spaces();
    if cursor.eat("\"") {
        let text = cursor.take_while(|c| c != '"');
        cursor.eat("\"");
        return Some(sanitize(&decode_entities(text)));
    }
    None
}

fn take_relation_op(
    cursor: &mut crate::parse_util::Cursor<'_>,
) -> Option<(RelationEnd, bool, RelationEnd)> {
    let save = cursor.pos;
    let start = if cursor.eat("<|") {
        RelationEnd::Inheritance
    } else if cursor.eat("()") {
        RelationEnd::Lollipop
    } else if cursor.eat("*") {
        RelationEnd::Composition
    } else if cursor.starts_with("o--") || cursor.starts_with("o..") {
        cursor.bump();
        RelationEnd::Aggregation
    } else if cursor.eat("<") {
        RelationEnd::Association
    } else {
        RelationEnd::None
    };
    let dotted = if cursor.eat("--") {
        false
    } else if cursor.eat("..") {
        true
    } else {
        cursor.pos = save;
        return None;
    };
    let end = if cursor.eat("|>") {
        RelationEnd::Inheritance
    } else if cursor.eat("()") {
        RelationEnd::Lollipop
    } else if cursor.eat("*") {
        RelationEnd::Composition
    } else if cursor.starts_with("o ") || cursor.starts_with("o\"") || cursor.rest() == "o" {
        cursor.bump();
        RelationEnd::Aggregation
    } else if cursor.eat(">") {
        RelationEnd::Association
    } else {
        RelationEnd::None
    };
    Some((start, dotted, end))
}

#[cfg(feature = "layout")]
fn run(text: &str, bold: bool, italic: bool) -> Label {
    Label {
        lines: vec![vec![TextRun {
            text: sanitize(text),
            bold,
            italic,
            code: false,
        }]],
    }
}

#[cfg(feature = "layout")]
/// Build the box contents of a class: (size, items relative to the top-left).
#[allow(clippy::too_many_lines)] // Header, compartments and dividers in one pass.
fn class_box(class: &Class, style: &Style, metrics: &Metrics<'_>) -> ((f64, f64), Vec<Item>) {
    let cells = metrics.is_cells();
    let mut header: Vec<Label> = class
        .annotations
        .iter()
        .map(|a| run(&format!("«{}»", sanitize(a)), false, false))
        .collect();
    let mut name = class.label.clone().unwrap_or_else(|| class.id.clone());
    if let Some(generic) = &class.generic {
        name = format!("{name}<{generic}>");
    }
    let abstract_class = class
        .annotations
        .iter()
        .any(|a| a.eq_ignore_ascii_case("abstract"));
    header.push(run(&name, true, abstract_class));
    let member_label = |m: &Member| {
        run(
            &m.text,
            m.classifier == Classifier::Static && !cells,
            m.classifier == Classifier::Abstract,
        )
    };
    let attributes: Vec<Label> = class
        .members
        .iter()
        .filter(|m| m.kind == MemberKind::Attribute)
        .map(member_label)
        .collect();
    let methods: Vec<Label> = class
        .members
        .iter()
        .filter(|m| m.kind == MemberKind::Method)
        .map(member_label)
        .collect();
    let line_h = metrics.line_height();
    let width_of = |labels: &[Label]| {
        labels
            .iter()
            .map(|l| metrics.label_size(l).0)
            .fold(0.0, f64::max)
    };
    let pad_x = metrics.pick(12.0, 1.0);
    let border = metrics.border;
    let content_w = width_of(&header)
        .max(width_of(&attributes))
        .max(width_of(&methods));
    let width = 2.0f64
        .mul_add(pad_x + border, content_w)
        .max(metrics.pick(80.0, 5.0))
        .ceil();
    let section_pad = metrics.pick(6.0, 0.0);
    let mut items = Vec::new();
    let mut y = border + metrics.pick(4.0, 0.0);
    let text_role = Role::Node;
    let text_style = Style {
        props: style
            .props
            .iter()
            .filter(|(k, _)| k.as_str() == "color")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };
    #[allow(clippy::cast_precision_loss)] // Header line counts are small.
    let header_h = header.len() as f64 * line_h;
    for (index, label) in header.into_iter().enumerate() {
        #[allow(clippy::cast_precision_loss)] // Header line counts are small.
        let row = index as f64;
        items.push(Item::Text(TextItem {
            pos: Point::new(width / 2.0, row.mul_add(line_h, y) + line_h / 2.0),
            anchor: Anchor::Middle,
            label,
            role: text_role,
            style: text_style.clone(),
            scale: 1.0,
            bold: false,
            rotate: 0.0,
        }));
    }
    y += header_h + metrics.pick(4.0, 0.0);
    let mut dividers = Vec::new();
    // Mermaid always draws both compartments in pixels; cells skip empty ones to stay compact.
    let sections: Vec<&Vec<Label>> = if cells {
        [&attributes, &methods]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![&attributes, &methods]
    };
    for section in sections {
        dividers.push(y);
        y += if cells { 1.0 } else { section_pad };
        for label in section {
            items.push(Item::Text(TextItem {
                pos: Point::new(border + pad_x, y + line_h / 2.0),
                anchor: Anchor::Start,
                label: label.clone(),
                role: text_role,
                style: text_style.clone(),
                scale: 1.0,
                bold: false,
                rotate: 0.0,
            }));
            y += line_h;
        }
        if !cells {
            y += if section.is_empty() { 2.0 } else { section_pad };
        }
    }
    let height = if cells {
        y + border
    } else {
        y.max(metrics.pick(40.0, 3.0))
    };
    let mut all = vec![Item::Rect(RectItem {
        rect: Rect::new(0.0, 0.0, width, height),
        radius: 0.0,
        role: Role::Node,
        style: style.clone(),
        outline_only: false,
        line: LineKind::Solid,
    })];
    for divider in dividers {
        let right = if cells { width - 1.0 } else { width };
        all.push(Item::Line(LineItem {
            from: Point::new(0.0, divider),
            to: Point::new(right, divider),
            line: LineKind::Solid,
            role: Role::Node,
            style: style.clone(),
        }));
    }
    all.extend(items);
    ((width, height), all)
}

#[cfg(feature = "layout")]
/// Convert a class diagram into a graph layout spec.
#[must_use]
pub fn to_graph(diagram: &ClassDiagram, config: &Config, metrics: &Metrics<'_>) -> GraphSpec {
    let mut spec = GraphSpec {
        direction: diagram.direction,
        curve: config.curve,
        ..GraphSpec::default()
    };
    for namespace in &diagram.namespaces {
        spec.clusters.push(GraphCluster {
            id: namespace.name.clone(),
            label: Label::plain(&namespace.name),
            parent: namespace.parent,
            role: Role::Cluster,
            ..GraphCluster::default()
        });
    }
    let mut node_of: BTreeMap<&str, usize> = BTreeMap::new();
    for class in &diagram.classes {
        let style = resolve_style(&diagram.class_defs, &class.classes, &class.style);
        let (size, extra) = class_box(class, &style, metrics);
        node_of.insert(class.id.as_str(), spec.nodes.len());
        spec.nodes.push(GraphNode {
            id: class.id.clone(),
            shape: NodeShape::Text,
            label: Label::default(),
            size: Some(size),
            role: Role::Node,
            style,
            classes: class.classes.clone(),
            link: class.link.clone(),
            tooltip: class.tooltip.clone(),
            cluster: class.namespace,
            extra,
            show_label: false,
            beside: None,
        });
    }
    for (index, note) in diagram.notes.iter().enumerate() {
        let label = crate::text::parse_label(&note.text, false);
        let cluster = note
            .target
            .as_deref()
            .and_then(|t| node_of.get(t))
            .and_then(|&n| spec.nodes[n].cluster);
        let note_index = spec.nodes.len();
        spec.nodes.push(GraphNode {
            id: format!("note{index}"),
            shape: NodeShape::Note,
            label,
            role: Role::Note,
            cluster,
            show_label: true,
            ..GraphNode::default()
        });
        if let Some(&target) = note.target.as_deref().and_then(|t| node_of.get(t)) {
            let mut edge = GraphEdge::new(
                format!("note{index}-edge"),
                Endpoint::Node(note_index),
                Endpoint::Node(target),
            );
            edge.line = LineKind::Dotted;
            edge.end = Marker::None;
            spec.edges.push(edge);
        }
    }
    for (index, relation) in diagram.relations.iter().enumerate() {
        let (Some(&from), Some(&to)) = (
            node_of.get(relation.from.as_str()),
            node_of.get(relation.to.as_str()),
        ) else {
            continue;
        };
        let mut edge = GraphEdge::new(
            format!("id_{}_{}_{index}", relation.from, relation.to),
            Endpoint::Node(from),
            Endpoint::Node(to),
        );
        edge.start = relation.start.marker();
        edge.end = relation.end.marker();
        edge.line = if relation.dotted {
            LineKind::Dotted
        } else {
            LineKind::Solid
        };
        edge.label = relation
            .label
            .as_deref()
            .map(|l| crate::text::parse_label(&generics(l), false));
        edge.start_label = relation.from_cardinality.as_deref().map(Label::plain);
        edge.end_label = relation.to_cardinality.as_deref().map(Label::plain);
        spec.edges.push(edge);
    }
    spec
}

#[cfg(feature = "layout")]
/// Lay out a class diagram.
#[must_use]
pub fn layout(diagram: &ClassDiagram, config: &Config, metrics: &Metrics<'_>) -> Scene {
    layout_graph(&to_graph(diagram, config, metrics), metrics)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(diagram: &ClassDiagram) -> usize {
    diagram.classes.len()
        + diagram.relations.len()
        + diagram.notes.len()
        + diagram
            .classes
            .iter()
            .map(|c| c.members.len())
            .sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn diagram(source: &str) -> ClassDiagram {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    #[test]
    fn members_relations_and_generics() {
        let d = diagram(
            "classDiagram\n  class Animal~T~ {\n    <<interface>>\n    +int age\n    +isMammal()* bool\n    +count()$ int\n  }\n  Animal <|-- Duck : extends\n  Duck \"1\" *-- \"many\" Egg\n  Duck : +swim()\n  A ..|> B\n  C <|--|> D\n  E ()-- F\n  G o-- H",
        );
        let animal = d.class("Animal").unwrap();
        assert_eq!(animal.generic.as_deref(), Some("T"));
        assert_eq!(animal.annotations, vec!["interface"]);
        assert_eq!(animal.members.len(), 3);
        assert_eq!(animal.members[1].classifier, Classifier::Abstract);
        assert_eq!(animal.members[1].text, "+isMammal() bool");
        assert_eq!(animal.members[2].classifier, Classifier::Static);
        assert_eq!(d.relations[0].start, RelationEnd::Inheritance);
        assert_eq!(d.relations[0].label.as_deref(), Some("extends"));
        assert_eq!(d.relations[1].from_cardinality.as_deref(), Some("1"));
        assert_eq!(d.relations[1].to_cardinality.as_deref(), Some("many"));
        assert_eq!(d.relations[1].start, RelationEnd::Composition);
        assert_eq!(d.class("Duck").unwrap().members[0].kind, MemberKind::Method);
        assert!(d.relations[2].dotted);
        assert_eq!(d.relations[2].end, RelationEnd::Inheritance);
        assert_eq!(
            (d.relations[3].start, d.relations[3].end),
            (RelationEnd::Inheritance, RelationEnd::Inheritance)
        );
        assert_eq!(d.relations[4].start, RelationEnd::Lollipop);
        assert_eq!(d.relations[5].start, RelationEnd::Aggregation);
    }

    #[test]
    fn generics_nest() {
        assert_eq!(generics("List~List~int~~"), "List<List<int>>");
        assert_eq!(generics("Map~K, V~ items"), "Map<K, V> items");
    }

    #[test]
    fn namespaces_notes_and_styles() {
        let d = diagram(
            "classDiagram\n  direction RL\n  namespace Shapes {\n    class Square\n    class Circle\n  }\n  note for Square \"Four sides\"\n  note \"Global\"\n  class Circle:::hot\n  classDef hot fill:#f00\n  style Square fill:#0f0\n  link Square \"https://x.io\" \"tip\"\n  class B[\"Label B\"]",
        );
        assert_eq!(d.direction, Direction::RightLeft);
        assert_eq!(d.class("Square").unwrap().namespace, Some(0));
        assert_eq!(d.notes.len(), 2);
        assert_eq!(d.class("Circle").unwrap().classes, vec!["hot"]);
        assert_eq!(
            d.class("Square").unwrap().link.as_deref(),
            Some("https://x.io")
        );
        assert_eq!(d.class("B").unwrap().label.as_deref(), Some("Label B"));
    }

    #[test]
    fn errors() {
        let bad = |s: &str| parse(&preprocess(s).unwrap()).unwrap_err();
        assert!(
            bad("classDiagram\n  class A {\n  +x\n")
                .message
                .contains("not closed")
        );
        assert!(
            bad("classDiagram\n  A <|~~ B\n")
                .message
                .contains("unexpected")
        );
        assert!(
            bad("classDiagram\n  namespace X {\n  class A\n")
                .message
                .contains("namespace")
        );
    }
}
