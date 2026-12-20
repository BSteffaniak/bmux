//! Entity relationship diagrams (`erDiagram`): AST, parser, and layout through the layered
//! graph engine, with entity attribute tables and crow's-foot markers.

use std::collections::BTreeMap;

#[cfg(feature = "layout")]
use super::common::resolve_style;
use super::common::{parse_class_assign, parse_class_def};
#[cfg(feature = "layout")]
use crate::config::Config;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::layout::graph::{Endpoint, GraphEdge, GraphNode, GraphSpec, layout_graph};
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
use crate::text::{decode_entities, sanitize};

/// One side of a relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Cardinality {
    /// `|o` / `o|`, `zero or one`.
    ZeroOrOne,
    /// `||`, `only one`, `1`.
    #[default]
    ExactlyOne,
    /// `}o` / `o{`, `zero or more`, `zero or many`.
    ZeroOrMore,
    /// `}|` / `|{`, `one or more`, `one or many`, `many(1)`, `1+`.
    OneOrMore,
}

impl Cardinality {
    #[cfg(feature = "layout")]
    pub(crate) const fn marker(self) -> Marker {
        match self {
            Self::ZeroOrOne => Marker::ZeroOrOne,
            Self::ExactlyOne => Marker::ExactlyOne,
            Self::ZeroOrMore => Marker::ZeroOrMore,
            Self::OneOrMore => Marker::OneOrMore,
        }
    }
}

/// An attribute row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attribute {
    /// Type (`string`, `varchar(255)`, generics converted).
    pub kind: String,
    /// Name.
    pub name: String,
    /// `PK`, `FK`, `UK`.
    pub keys: Vec<String>,
    /// Quoted comment.
    pub comment: Option<String>,
}

/// An entity.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entity {
    /// Id.
    pub id: String,
    /// Alias (`p[Person]`) shown instead of the id.
    pub alias: Option<String>,
    /// Attributes.
    pub attributes: Vec<Attribute>,
    /// CSS classes.
    pub classes: Vec<String>,
    /// Inline style.
    pub style: Style,
    /// First mention.
    pub span: Span,
}

/// A relationship.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relationship {
    /// Left entity.
    pub from: String,
    /// Right entity.
    pub to: String,
    /// Cardinality at the left entity.
    pub from_cardinality: Cardinality,
    /// Cardinality at the right entity.
    pub to_cardinality: Cardinality,
    /// `--` (solid) vs `..` (dashed, non-identifying).
    pub identifying: bool,
    /// Label.
    pub label: String,
    /// Source span.
    pub span: Span,
}

/// A parsed ER diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ErDiagram {
    /// Direction.
    pub direction: Direction,
    /// Entities in first-mention order.
    pub entities: Vec<Entity>,
    /// Relationships.
    pub relationships: Vec<Relationship>,
    /// `classDef`s.
    pub class_defs: BTreeMap<String, Style>,
}

impl ErDiagram {
    /// An entity by id.
    #[must_use]
    pub fn entity(&self, id: &str) -> Option<&Entity> {
        self.entities.iter().find(|e| e.id == id)
    }
}

struct Parser {
    diagram: ErDiagram,
    index: BTreeMap<String, usize>,
}

fn is_id_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// Parse an ER diagram.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &crate::source::Preprocessed) -> ParseResult<ErDiagram> {
    let src = pre.body.as_str();
    let start = crate::parse_util::after_keyword_line(src, pre.keyword_span.end);
    let mut parser = Parser {
        diagram: ErDiagram::default(),
        index: BTreeMap::new(),
    };
    let lines: Vec<(Span, &str)> = crate::parse_util::lines_from(src, start).collect();
    let mut index = 0;
    while index < lines.len() {
        index = parser.statement(&lines, index)?;
    }
    Ok(parser.diagram)
}

impl Parser {
    fn entity_index(&mut self, id: &str, span: Span) -> usize {
        if let Some(&index) = self.index.get(id) {
            return index;
        }
        self.diagram.entities.push(Entity {
            id: id.to_string(),
            span,
            ..Entity::default()
        });
        let index = self.diagram.entities.len() - 1;
        self.index.insert(id.to_string(), index);
        index
    }

    /// `NAME`, `"quoted name"`, `NAME[Alias]`, `NAME["Alias"]`, optionally `:::class`.
    fn entity_ref(
        &mut self,
        cursor: &mut crate::parse_util::Cursor<'_>,
        span: Span,
    ) -> ParseResult<usize> {
        cursor.skip_spaces();
        let id = if cursor.eat("\"") {
            let id = cursor.take_while(|c| c != '"').to_string();
            if !cursor.eat("\"") {
                return Err(ParseError::new(span, "unterminated entity name"));
            }
            id
        } else {
            cursor.take_while(is_id_char).to_string()
        };
        if id.is_empty() {
            return Err(ParseError::new(
                span,
                format!("expected an entity name, found `{}`", cursor.rest().trim()),
            )
            .with_help("entity names are letters, digits, `_` and `-`, or a quoted string"));
        }
        let i = self.entity_index(&id, span);
        if cursor.eat("[") {
            let alias = cursor.take_while(|c| c != ']');
            if !cursor.eat("]") {
                return Err(ParseError::new(span, "entity alias is not closed")
                    .with_help("write NAME[Alias]"));
            }
            let alias = alias.trim().trim_matches('"');
            self.diagram.entities[i].alias = Some(sanitize(&decode_entities(alias)));
        }
        while cursor.eat(":::") {
            let class = cursor.take_while(|c| c.is_alphanumeric() || c == '_' || c == '-');
            self.diagram.entities[i].classes.push(class.to_string());
        }
        Ok(i)
    }

    fn statement(&mut self, lines: &[(Span, &str)], index: usize) -> ParseResult<usize> {
        let (span, raw) = lines[index];
        let line = raw.trim_end_matches(';').trim();
        let (word, rest) = split_word(line);
        match word {
            "direction" => {
                self.diagram.direction = Direction::parse(rest).ok_or_else(|| {
                    ParseError::new(span, format!("unknown direction `{rest}`"))
                        .with_help("use TB, BT, LR or RL")
                })?;
                return Ok(index + 1);
            }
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
            "class" => {
                let (ids, classes) = parse_class_assign(rest)
                    .ok_or_else(|| ParseError::new(span, "expected `class <ids> <className>`"))?;
                for id in ids {
                    let i = self.entity_index(&id, span);
                    self.diagram.entities[i]
                        .classes
                        .extend(classes.iter().cloned());
                }
                return Ok(index + 1);
            }
            "style" => {
                let (ids, style) = split_word(rest);
                let style = Style::parse(style);
                for id in ids.split(',').filter(|s| !s.is_empty()) {
                    let i = self.entity_index(id, span);
                    self.diagram.entities[i].style.extend(&style);
                }
                return Ok(index + 1);
            }
            _ => {}
        }
        let mut cursor = crate::parse_util::Cursor::new(line, 0);
        let from = self.entity_ref(&mut cursor, span)?;
        cursor.skip_spaces();
        if cursor.eof() {
            return Ok(index + 1);
        }
        if cursor.eat("{") {
            return self.attributes(lines, index, from, cursor.rest());
        }
        // Relationship: CARD (--|..) CARD ENTITY : label
        let (from_cardinality, identifying, to_cardinality) = take_relationship(&mut cursor)
            .ok_or_else(|| {
                ParseError::new(
                    span,
                    format!(
                        "expected a relationship after `{}`, found `{}`",
                        self.diagram.entities[from].id,
                        cursor.rest().trim()
                    ),
                )
                .with_help("relationships look like CUSTOMER ||--o{ ORDER : places")
            })?;
        let to = self.entity_ref(&mut cursor, span)?;
        cursor.skip_spaces();
        let label = if cursor.eat(":") {
            let text = cursor.rest().trim();
            let text = text
                .strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .unwrap_or(text);
            sanitize(&decode_entities(text))
        } else if cursor.eof() {
            String::new()
        } else {
            return Err(
                ParseError::new(span, format!("unexpected `{}`", cursor.rest().trim()))
                    .with_help("add a label with `: text`"),
            );
        };
        self.diagram.relationships.push(Relationship {
            from: self.diagram.entities[from].id.clone(),
            to: self.diagram.entities[to].id.clone(),
            from_cardinality,
            to_cardinality,
            identifying,
            label,
            span,
        });
        Ok(index + 1)
    }

    fn attributes(
        &mut self,
        lines: &[(Span, &str)],
        index: usize,
        entity: usize,
        tail: &str,
    ) -> ParseResult<usize> {
        let (span, _) = lines[index];
        let mut body: Vec<(Span, String)> = Vec::new();
        let mut next = index + 1;
        let mut closed = false;
        if let Some(close) = tail.find('}') {
            body.push((span, tail[..close].to_string()));
            closed = true;
        } else if !tail.trim().is_empty() {
            body.push((span, tail.to_string()));
        }
        while !closed {
            let Some(&(line_span, line)) = lines.get(next) else {
                return Err(ParseError::new(
                    span,
                    format!(
                        "attribute block of `{}` is not closed",
                        self.diagram.entities[entity].id
                    ),
                )
                .with_help("close the attributes with }"));
            };
            next += 1;
            if let Some(close) = line.find('}') {
                body.push((line_span, line[..close].to_string()));
                closed = true;
            } else {
                body.push((line_span, line.to_string()));
            }
        }
        for (line_span, line) in body {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let attribute = parse_attribute(line).ok_or_else(|| {
                ParseError::new(line_span, format!("invalid attribute `{line}`"))
                    .with_help("attributes look like `string name PK \"comment\"`")
            })?;
            self.diagram.entities[entity].attributes.push(attribute);
        }
        Ok(next)
    }
}

fn split_word(line: &str) -> (&str, &str) {
    line.find(char::is_whitespace)
        .map_or((line, ""), |at| (&line[..at], line[at..].trim()))
}

/// Parse `type name [PK, FK] ["comment"]`.
fn parse_attribute(line: &str) -> Option<Attribute> {
    let (main, comment) = match line.find('"') {
        Some(at) => {
            let rest = &line[at + 1..];
            let close = rest.find('"')?;
            (
                &line[..at],
                Some(sanitize(&decode_entities(&rest[..close]))),
            )
        }
        None => (line, None),
    };
    let mut words = main.split_whitespace();
    let kind = words.next()?;
    let name = words.next()?;
    let valid = |s: &str| {
        s.chars()
            .all(|c| c.is_alphanumeric() || "_-()[],~*".contains(c))
    };
    if !valid(kind) || !valid(name) {
        return None;
    }
    let mut keys = Vec::new();
    for word in words {
        for key in word.split(',').map(str::trim).filter(|k| !k.is_empty()) {
            let key = key.to_ascii_uppercase();
            if !matches!(key.as_str(), "PK" | "FK" | "UK") {
                return None;
            }
            keys.push(key);
        }
    }
    Some(Attribute {
        kind: super::class::generics(kind),
        name: name.to_string(),
        keys,
        comment,
    })
}

fn word_cardinality(words: &str) -> Option<Cardinality> {
    Some(match words {
        "zero or one" => Cardinality::ZeroOrOne,
        "zero or more" | "zero or many" | "many(0)" | "0+" => Cardinality::ZeroOrMore,
        "one or more" | "one or many" | "many(1)" | "1+" => Cardinality::OneOrMore,
        "only one" | "1" => Cardinality::ExactlyOne,
        _ => return None,
    })
}

/// Parse the relationship operator, symbolic (`||--o{`) or worded (`one or more to zero or many`).
fn take_relationship(
    cursor: &mut crate::parse_util::Cursor<'_>,
) -> Option<(Cardinality, bool, Cardinality)> {
    let rest = cursor.rest();
    let left = [
        ("|o", Cardinality::ZeroOrOne),
        ("||", Cardinality::ExactlyOne),
        ("}o", Cardinality::ZeroOrMore),
        ("}|", Cardinality::OneOrMore),
    ];
    let right = [
        ("o|", Cardinality::ZeroOrOne),
        ("||", Cardinality::ExactlyOne),
        ("o{", Cardinality::ZeroOrMore),
        ("|{", Cardinality::OneOrMore),
    ];
    for (l, lc) in left {
        if let Some(after) = rest.strip_prefix(l) {
            let (identifying, after) = if let Some(a) = after.strip_prefix("--") {
                (true, a)
            } else {
                (false, after.strip_prefix("..")?)
            };
            for (r, rc) in right {
                if after.starts_with(r) {
                    cursor.pos += l.len() + 2 + r.len();
                    return Some((lc, identifying, rc));
                }
            }
            return None;
        }
    }
    // Worded form: `<card> to|optionally to <card> <entity>`.
    let words: Vec<&str> = rest.split_whitespace().collect();
    for split in 1..words.len() {
        let connector = words[split];
        if connector != "to" && !(connector == "optionally" && words.get(split + 1) == Some(&"to"))
        {
            continue;
        }
        let left_words = words[..split].join(" ");
        let lc = word_cardinality(&left_words)?;
        let skip = if connector == "to" { 1 } else { 2 };
        for take in (1..=3).rev() {
            let start = split + skip;
            if start + take > words.len() {
                continue;
            }
            if let Some(rc) = word_cardinality(&words[start..start + take].join(" ")) {
                // Advance the cursor past the consumed words.
                let mut consumed = 0;
                let mut remaining = rest;
                for _ in 0..start + take {
                    let trimmed = remaining.trim_start();
                    consumed += remaining.len() - trimmed.len();
                    let word_len = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
                    consumed += word_len;
                    remaining = &trimmed[word_len..];
                }
                cursor.pos += consumed;
                return Some((lc, connector == "to", rc));
            }
        }
        return None;
    }
    None
}

#[cfg(feature = "layout")]
fn cell_label(text: &str, bold: bool) -> Label {
    Label {
        lines: vec![vec![TextRun {
            text: sanitize(text),
            bold,
            italic: false,
            code: false,
        }]],
    }
}

#[cfg(feature = "layout")]
/// Build an entity table: name header, then rows of type | name | keys | comment.
fn entity_box(entity: &Entity, style: &Style, metrics: &Metrics<'_>) -> ((f64, f64), Vec<Item>) {
    let cells = metrics.is_cells();
    let line_h = metrics.line_height();
    let pad = metrics.pick(10.0, 1.0);
    let border = metrics.border;
    let name = entity.alias.clone().unwrap_or_else(|| entity.id.clone());
    let title = cell_label(&name, true);
    let columns: [Vec<String>; 4] = [
        entity.attributes.iter().map(|a| a.kind.clone()).collect(),
        entity.attributes.iter().map(|a| a.name.clone()).collect(),
        entity.attributes.iter().map(|a| a.keys.join(",")).collect(),
        entity
            .attributes
            .iter()
            .map(|a| a.comment.clone().unwrap_or_default())
            .collect(),
    ];
    let widths: Vec<f64> = columns
        .iter()
        .map(|col| {
            col.iter()
                .map(|t| metrics.text_width(t))
                .fold(0.0, f64::max)
        })
        .collect();
    let gap = metrics.pick(16.0, 2.0);
    let used: Vec<usize> = (0..4).filter(|&i| widths[i] > 0.0).collect();
    #[allow(clippy::cast_precision_loss)] // At most four columns.
    let table_w = gap.mul_add(
        used.len().saturating_sub(1) as f64,
        used.iter().map(|&i| widths[i]).sum::<f64>(),
    );
    let title_w = metrics.label_size(&title).0;
    let width = 2.0f64
        .mul_add(pad + border, table_w.max(title_w))
        .max(metrics.pick(100.0, 6.0))
        .ceil();
    let mut items = Vec::new();
    let header_h = if cells { 1.0 } else { line_h + 12.0 };
    let top = border;
    items.push(Item::Text(TextItem {
        pos: Point::new(width / 2.0, top + header_h / 2.0),
        anchor: Anchor::Middle,
        label: title,
        role: Role::Node,
        scale: 1.0,
        ..TextItem::default()
    }));
    let mut y = top + header_h;
    let mut dividers = Vec::new();
    if !entity.attributes.is_empty() {
        dividers.push(y);
        y += if cells { 1.0 } else { 4.0 };
        let row_h = if cells { 1.0 } else { line_h + 4.0 };
        for (row, _) in entity.attributes.iter().enumerate() {
            let mut x = border + pad;
            for &col in &used {
                items.push(Item::Text(TextItem {
                    pos: Point::new(x, y + row_h / 2.0),
                    anchor: Anchor::Start,
                    label: cell_label(&columns[col][row], false),
                    role: if col == 3 {
                        Role::MutedText
                    } else {
                        Role::Node
                    },
                    scale: 1.0,
                    ..TextItem::default()
                }));
                x += widths[col] + gap;
            }
            y += row_h;
        }
        if !cells {
            y += 4.0;
        }
    }
    let height = y + border;
    let mut all = vec![Item::Rect(RectItem {
        rect: Rect::new(0.0, 0.0, width, height),
        radius: 0.0,
        role: Role::Node,
        style: style.clone(),
        outline_only: false,
        line: LineKind::Solid,
    })];
    for divider in dividers {
        all.push(Item::Line(LineItem {
            from: Point::new(0.0, divider),
            to: Point::new(if cells { width - 1.0 } else { width }, divider),
            line: LineKind::Solid,
            role: Role::Node,
            style: style.clone(),
        }));
    }
    all.extend(items);
    ((width, height), all)
}

#[cfg(feature = "layout")]
/// Convert an ER diagram into a graph layout spec.
#[must_use]
pub fn to_graph(diagram: &ErDiagram, config: &Config, metrics: &Metrics<'_>) -> GraphSpec {
    let mut spec = GraphSpec {
        direction: diagram.direction,
        curve: config.curve,
        ..GraphSpec::default()
    };
    let mut node_of: BTreeMap<&str, usize> = BTreeMap::new();
    for entity in &diagram.entities {
        let style = resolve_style(&diagram.class_defs, &entity.classes, &entity.style);
        let (size, extra) = entity_box(entity, &style, metrics);
        node_of.insert(entity.id.as_str(), spec.nodes.len());
        spec.nodes.push(GraphNode {
            id: entity.id.clone(),
            shape: NodeShape::Text,
            size: Some(size),
            role: Role::Node,
            style,
            classes: entity.classes.clone(),
            extra,
            show_label: false,
            ..GraphNode::default()
        });
    }
    for (index, relationship) in diagram.relationships.iter().enumerate() {
        let (Some(&from), Some(&to)) = (
            node_of.get(relationship.from.as_str()),
            node_of.get(relationship.to.as_str()),
        ) else {
            continue;
        };
        let mut edge = GraphEdge::new(
            format!("rel{index}"),
            Endpoint::Node(from),
            Endpoint::Node(to),
        );
        edge.start = relationship.from_cardinality.marker();
        edge.end = relationship.to_cardinality.marker();
        edge.line = if relationship.identifying {
            LineKind::Solid
        } else {
            LineKind::Dotted
        };
        if !relationship.label.is_empty() {
            edge.label = Some(Label::plain(&relationship.label));
        }
        edge.curve = Some(config.curve);
        spec.edges.push(edge);
    }
    spec
}

#[cfg(feature = "layout")]
/// Lay out an ER diagram.
#[must_use]
pub fn layout(diagram: &ErDiagram, config: &Config, metrics: &Metrics<'_>) -> Scene {
    layout_graph(&to_graph(diagram, config, metrics), metrics)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(diagram: &ErDiagram) -> usize {
    diagram.entities.len()
        + diagram.relationships.len()
        + diagram
            .entities
            .iter()
            .map(|e| e.attributes.len())
            .sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn diagram(source: &str) -> ErDiagram {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    #[test]
    fn relationships_and_attributes() {
        let d = diagram(
            "erDiagram\n  CUSTOMER ||--o{ ORDER : places\n  ORDER ||--|{ LINE-ITEM : contains\n  CUSTOMER }|..|{ DELIVERY-ADDRESS : \"uses\"\n  CAR {\n    string registrationNumber PK\n    string make\n    int ownerId FK, UK \"the owner\"\n  }\n  p[Person] |o--o| CAR : drives",
        );
        assert_eq!(d.relationships[0].from_cardinality, Cardinality::ExactlyOne);
        assert_eq!(d.relationships[0].to_cardinality, Cardinality::ZeroOrMore);
        assert_eq!(d.relationships[1].to_cardinality, Cardinality::OneOrMore);
        assert!(!d.relationships[2].identifying);
        assert_eq!(d.relationships[2].label, "uses");
        let car = d.entity("CAR").unwrap();
        assert_eq!(car.attributes.len(), 3);
        assert_eq!(car.attributes[0].keys, vec!["PK"]);
        assert_eq!(car.attributes[2].keys, vec!["FK", "UK"]);
        assert_eq!(car.attributes[2].comment.as_deref(), Some("the owner"));
        assert_eq!(d.entity("p").unwrap().alias.as_deref(), Some("Person"));
        assert_eq!(d.relationships[3].from_cardinality, Cardinality::ZeroOrOne);
    }

    #[test]
    fn worded_cardinalities() {
        let d = diagram(
            "erDiagram\n  CAR one or more to zero or many DRIVER : uses\n  A only one optionally to zero or one B : x",
        );
        assert_eq!(d.relationships[0].from_cardinality, Cardinality::OneOrMore);
        assert_eq!(d.relationships[0].to_cardinality, Cardinality::ZeroOrMore);
        assert_eq!(d.relationships[0].to, "DRIVER");
        assert!(!d.relationships[1].identifying);
        assert_eq!(d.relationships[1].to_cardinality, Cardinality::ZeroOrOne);
    }

    #[test]
    fn errors() {
        let bad = |s: &str| parse(&preprocess(s).unwrap()).unwrap_err();
        assert!(
            bad("erDiagram\n  A ||--xx B : r\n")
                .message
                .contains("relationship")
        );
        assert!(
            bad("erDiagram\n  A {\n    string\n  }\n")
                .message
                .contains("attribute")
        );
        assert!(
            bad("erDiagram\n  A {\n    string x\n")
                .message
                .contains("not closed")
        );
    }
}
