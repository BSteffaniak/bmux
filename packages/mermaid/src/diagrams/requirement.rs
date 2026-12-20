//! Requirement diagrams (`requirementDiagram`): AST, parser, and layout through the layered
//! graph engine (SysML-style requirement and element boxes joined by typed relationships).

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
use crate::model::{LineKind, Marker, NodeShape, Role};
use crate::parse_util::{after_keyword_line, lines_from};
#[cfg(feature = "layout")]
use crate::scene::Scene;
use crate::source::Preprocessed;
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::TextRun;
use crate::text::{Label, decode_entities, parse_label, sanitize, unquote};

/// The kind of a requirement block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum RequirementKind {
    /// `requirement`.
    #[default]
    Requirement,
    /// `functionalRequirement`.
    Functional,
    /// `interfaceRequirement`.
    Interface,
    /// `performanceRequirement`.
    Performance,
    /// `physicalRequirement`.
    Physical,
    /// `designConstraint`.
    DesignConstraint,
}

impl RequirementKind {
    /// Parse the block keyword.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "requirement" => Self::Requirement,
            "functionalRequirement" => Self::Functional,
            "interfaceRequirement" => Self::Interface,
            "performanceRequirement" => Self::Performance,
            "physicalRequirement" => Self::Physical,
            "designConstraint" => Self::DesignConstraint,
            _ => return None,
        })
    }

    /// The stereotype shown in the box header.
    #[must_use]
    pub const fn display(self) -> &'static str {
        match self {
            Self::Requirement => "Requirement",
            Self::Functional => "Functional Requirement",
            Self::Interface => "Interface Requirement",
            Self::Performance => "Performance Requirement",
            Self::Physical => "Physical Requirement",
            Self::DesignConstraint => "Design Constraint",
        }
    }
}

/// Requirement risk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    /// `low`.
    Low,
    /// `medium`.
    Medium,
    /// `high`.
    High,
}

impl Risk {
    fn parse(text: &str) -> Option<Self> {
        Some(match text.to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            _ => return None,
        })
    }

    /// Display name.
    #[must_use]
    pub const fn display(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
        }
    }
}

/// Requirement verification method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VerifyMethod {
    /// `analysis`.
    Analysis,
    /// `inspection`.
    Inspection,
    /// `test`.
    Test,
    /// `demonstration`.
    Demonstration,
}

impl VerifyMethod {
    fn parse(text: &str) -> Option<Self> {
        Some(match text.to_ascii_lowercase().as_str() {
            "analysis" => Self::Analysis,
            "inspection" => Self::Inspection,
            "test" => Self::Test,
            "demonstration" => Self::Demonstration,
            _ => return None,
        })
    }

    /// Display name.
    #[must_use]
    pub const fn display(self) -> &'static str {
        match self {
            Self::Analysis => "Analysis",
            Self::Inspection => "Inspection",
            Self::Test => "Test",
            Self::Demonstration => "Demonstration",
        }
    }
}

/// A requirement block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Requirement {
    /// Name (the id used by relationships).
    pub name: String,
    /// Display label (markdown names are formatted).
    pub label: Label,
    /// Block kind.
    pub kind: RequirementKind,
    /// `id:`.
    pub id: Option<String>,
    /// `text:`.
    pub text: Option<String>,
    /// `risk:`.
    pub risk: Option<Risk>,
    /// `verifymethod:`.
    pub verify_method: Option<VerifyMethod>,
    /// Classes from `:::` / `class`.
    pub classes: Vec<String>,
    /// Inline `style`.
    pub style: Style,
    /// Source span of the declaration.
    pub span: Span,
}

/// An element block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Element {
    /// Name (the id used by relationships).
    pub name: String,
    /// Display label.
    pub label: Label,
    /// `type:`.
    pub kind: Option<String>,
    /// `docRef:`.
    pub doc_ref: Option<String>,
    /// Classes from `:::` / `class`.
    pub classes: Vec<String>,
    /// Inline `style`.
    pub style: Style,
    /// Source span of the declaration.
    pub span: Span,
}

/// Relationship types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RelationKind {
    /// `contains`.
    Contains,
    /// `copies`.
    Copies,
    /// `derives`.
    Derives,
    /// `satisfies`.
    Satisfies,
    /// `verifies`.
    Verifies,
    /// `refines`.
    Refines,
    /// `traces`.
    Traces,
}

impl RelationKind {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "contains" => Self::Contains,
            "copies" => Self::Copies,
            "derives" => Self::Derives,
            "satisfies" => Self::Satisfies,
            "verifies" => Self::Verifies,
            "refines" => Self::Refines,
            "traces" => Self::Traces,
            _ => return None,
        })
    }

    /// The keyword.
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::Copies => "copies",
            Self::Derives => "derives",
            Self::Satisfies => "satisfies",
            Self::Verifies => "verifies",
            Self::Refines => "refines",
            Self::Traces => "traces",
        }
    }
}

/// A relationship, normalised so it always reads `source relation target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relationship {
    /// Source name.
    pub source: String,
    /// Target name.
    pub target: String,
    /// Relation.
    pub kind: RelationKind,
    /// Source span.
    pub span: Span,
}

/// A node of the diagram, in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// Index into [`RequirementDiagram::requirements`].
    Requirement(usize),
    /// Index into [`RequirementDiagram::elements`].
    Element(usize),
}

/// A parsed requirement diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequirementDiagram {
    /// Requirement blocks.
    pub requirements: Vec<Requirement>,
    /// Element blocks.
    pub elements: Vec<Element>,
    /// Blocks in declaration order (including names only used by relationships, as
    /// elements).
    pub order: Vec<Block>,
    /// Relationships.
    pub relationships: Vec<Relationship>,
    /// `direction`.
    pub direction: Direction,
    /// `classDef`s.
    pub class_defs: BTreeMap<String, Style>,
}

impl RequirementDiagram {
    fn block(&self, name: &str) -> Option<Block> {
        self.order.iter().copied().find(|block| match *block {
            Block::Requirement(i) => self.requirements[i].name == name,
            Block::Element(i) => self.elements[i].name == name,
        })
    }

    fn classes_mut(&mut self, block: Block) -> &mut Vec<String> {
        match block {
            Block::Requirement(i) => &mut self.requirements[i].classes,
            Block::Element(i) => &mut self.elements[i].classes,
        }
    }

    fn style_mut(&mut self, block: Block) -> &mut Style {
        match block {
            Block::Requirement(i) => &mut self.requirements[i].style,
            Block::Element(i) => &mut self.elements[i].style,
        }
    }

    /// The element or requirement named `name`, creating an empty element when unknown.
    fn ensure(&mut self, name: &str, span: Span) -> Block {
        if let Some(block) = self.block(name) {
            return block;
        }
        self.elements.push(Element {
            name: name.to_string(),
            label: Label::plain(name),
            span,
            ..Element::default()
        });
        let block = Block::Element(self.elements.len() - 1);
        self.order.push(block);
        block
    }
}

/// Split `name:::class1,class2` into the name and its classes.
fn split_classes(text: &str) -> (&str, Vec<String>) {
    match text.split_once(":::") {
        Some((name, classes)) => (
            name.trim(),
            classes
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_string)
                .collect(),
        ),
        None => (text.trim(), Vec::new()),
    }
}

/// A block name: plain, quoted, or a markdown string.
fn name_and_label(raw: &str) -> (String, Label) {
    let (text, markdown) = unquote(raw);
    let name = sanitize(&decode_entities(&text));
    (name, parse_label(&text, markdown))
}

fn clean_value(raw: &str) -> String {
    let (text, _) = unquote(raw.trim().trim_end_matches(';'));
    sanitize(&decode_entities(&text))
}

/// Parse a requirement diagram.
///
/// # Errors
/// Returns the first syntax error.
#[allow(clippy::too_many_lines)] // One arm per statement kind.
pub fn parse(pre: &Preprocessed) -> ParseResult<RequirementDiagram> {
    let src = pre.body.as_str();
    let start = after_keyword_line(src, pre.keyword_span.end);
    let lines: Vec<(Span, &str)> = lines_from(src, start).collect();
    let mut diagram = RequirementDiagram::default();
    let mut index = 0;
    while index < lines.len() {
        let (span, line) = lines[index];
        index += 1;
        let line = line.trim_end_matches(';').trim();
        let (word, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(w, r)| (w, r.trim()));
        if let Some(kind) = RequirementKind::parse(word)
            .map(Some)
            .or_else(|| (word == "element").then_some(None))
        {
            let Some(head) = rest.strip_suffix('{').map(str::trim) else {
                return Err(
                    ParseError::new(span, format!("expected `{{` after `{word}` name"))
                        .with_help(format!("write `{word} name {{` and close it with `}}`")),
                );
            };
            let (head, classes) = split_classes(head);
            if head.is_empty() {
                return Err(ParseError::new(span, format!("`{word}` needs a name")));
            }
            let (name, label) = name_and_label(head);
            if matches!(diagram.block(&name), Some(Block::Requirement(_))) {
                return Err(ParseError::new(span, format!("`{name}` is declared twice")));
            }
            let mut fields: Vec<(Span, String, String)> = Vec::new();
            let mut closed = false;
            while index < lines.len() {
                let (field_span, field) = lines[index];
                index += 1;
                let field = field.trim_end_matches(';').trim();
                if field == "}" {
                    closed = true;
                    break;
                }
                let Some((key, value)) = field.split_once(':') else {
                    return Err(ParseError::new(
                        field_span,
                        format!("expected `field: value`, found `{field}`"),
                    )
                    .with_help(if kind.is_some() {
                        "requirement fields are id, text, risk and verifymethod"
                    } else {
                        "element fields are type and docRef"
                    }));
                };
                fields.push((field_span, key.trim().to_string(), value.trim().to_string()));
            }
            if !closed {
                return Err(
                    ParseError::new(span, format!("`{word} {name}` is not closed"))
                        .with_help("end the block with `}`"),
                );
            }
            if let Some(kind) = kind {
                let mut requirement = Requirement {
                    name: name.clone(),
                    label,
                    kind,
                    classes,
                    span,
                    ..Requirement::default()
                };
                for (field_span, key, value) in fields {
                    match key.to_ascii_lowercase().as_str() {
                        "id" => requirement.id = Some(clean_value(&value)),
                        "text" => requirement.text = Some(clean_value(&value)),
                        "risk" => {
                            requirement.risk =
                                Some(Risk::parse(&clean_value(&value)).ok_or_else(|| {
                                    ParseError::new(field_span, format!("unknown risk `{value}`"))
                                        .with_help("risk is low, medium or high")
                                })?);
                        }
                        "verifymethod" => {
                            requirement.verify_method = Some(
                                VerifyMethod::parse(&clean_value(&value)).ok_or_else(|| {
                                    ParseError::new(
                                        field_span,
                                        format!("unknown verification method `{value}`"),
                                    )
                                    .with_help(
                                        "verifymethod is analysis, inspection, test or demonstration",
                                    )
                                })?,
                            );
                        }
                        _ => {
                            return Err(ParseError::new(
                                field_span,
                                format!("unknown requirement field `{key}`"),
                            )
                            .with_help("requirement fields are id, text, risk and verifymethod"));
                        }
                    }
                }
                // A name first used by a relationship becomes this requirement.
                if let Some(Block::Element(i)) = diagram.block(&name) {
                    diagram.order.retain(|b| *b != Block::Element(i));
                    diagram.elements[i].name.clear();
                }
                diagram.requirements.push(requirement);
                diagram
                    .order
                    .push(Block::Requirement(diagram.requirements.len() - 1));
            } else {
                let block = diagram.ensure(&name, span);
                let Block::Element(i) = block else {
                    unreachable!("checked above");
                };
                let element = &mut diagram.elements[i];
                element.label = label;
                element.span = span;
                element.classes.extend(classes);
                for (field_span, key, value) in fields {
                    match key.as_str() {
                        "type" => element.kind = Some(clean_value(&value)),
                        "docRef" | "docref" => element.doc_ref = Some(clean_value(&value)),
                        _ => {
                            return Err(ParseError::new(
                                field_span,
                                format!("unknown element field `{key}`"),
                            )
                            .with_help("element fields are type and docRef"));
                        }
                    }
                }
            }
            continue;
        }
        match word {
            "direction" => {
                diagram.direction = Direction::parse(rest).ok_or_else(|| {
                    ParseError::new(span, format!("unknown direction `{rest}`"))
                        .with_help("use TB, BT, LR or RL")
                })?;
                continue;
            }
            "classDef" => {
                let (names, style) = parse_class_def(rest)
                    .ok_or_else(|| ParseError::new(span, "classDef needs a name and a style"))?;
                for name in names {
                    diagram.class_defs.entry(name).or_default().extend(&style);
                }
                continue;
            }
            "class" => {
                let (ids, classes) = parse_class_assign(rest).ok_or_else(|| {
                    ParseError::new(span, "class needs node names and a class name")
                        .with_help("write `class a,b className`")
                })?;
                for id in ids {
                    let block = diagram.ensure(&id, span);
                    diagram.classes_mut(block).extend(classes.iter().cloned());
                }
                continue;
            }
            "style" => {
                let (id, style) = rest
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| ParseError::new(span, "style needs a node name and a style"))?;
                let style = Style::parse(style.trim());
                for id in id.split(',').map(str::trim).filter(|id| !id.is_empty()) {
                    let block = diagram.ensure(id, span);
                    diagram.style_mut(block).extend(&style);
                }
                continue;
            }
            _ => {}
        }
        if let Some(relationship) = parse_relationship(line, span)? {
            for name in [&relationship.source, &relationship.target] {
                diagram.ensure(name, span);
            }
            diagram.relationships.push(relationship);
            continue;
        }
        let (name, classes) = split_classes(line);
        if !classes.is_empty() && !name.is_empty() {
            let (name, _) = name_and_label(name);
            let block = diagram.ensure(&name, span);
            diagram.classes_mut(block).extend(classes);
            continue;
        }
        return Err(
            ParseError::new(span, format!("unexpected `{line}`")).with_help(
                "expected a requirement or element block, a relationship such as \
             `a - satisfies -> b`, or direction / classDef / class / style",
            ),
        );
    }
    Ok(diagram)
}

/// `a - kind -> b` or `b <- kind - a`; `None` when the line is not a relationship.
fn parse_relationship(line: &str, span: Span) -> ParseResult<Option<Relationship>> {
    let (forward, left, middle, right) = if let Some((left, rest)) = line.split_once("<-") {
        let Some((middle, right)) = rest.rsplit_once(" -") else {
            return Err(
                ParseError::new(span, "reverse relationship needs `- source`")
                    .with_help("write `target <- relation - source`"),
            );
        };
        (false, left, middle, right)
    } else if let Some((left, rest)) = line.rsplit_once("->") {
        let Some((head, middle)) = left.split_once(" - ") else {
            return Ok(None);
        };
        (true, head, middle, rest)
    } else {
        return Ok(None);
    };
    let kind_word = middle.trim().trim_start_matches('-').trim();
    let kind = RelationKind::parse(kind_word).ok_or_else(|| {
        ParseError::new(span, format!("unknown relationship `{kind_word}`")).with_help(
            "relationships are contains, copies, derives, satisfies, verifies, refines and traces",
        )
    })?;
    let left = name_and_label(split_classes(left).0).0;
    let right = name_and_label(split_classes(right.trim().trim_start_matches('-')).0).0;
    if left.is_empty() || right.is_empty() {
        return Err(ParseError::new(span, "relationship needs both ends"));
    }
    let (source, target) = if forward {
        (left, right)
    } else {
        (right, left)
    };
    Ok(Some(Relationship {
        source,
        target,
        kind,
        span,
    }))
}

#[cfg(feature = "layout")]
fn run(text: &str, bold: bool) -> Vec<TextRun> {
    vec![TextRun {
        text: text.to_string(),
        bold,
        ..TextRun::default()
    }]
}

#[cfg(feature = "layout")]
/// The box text: stereotype, name, then fields.
fn block_label(header: &str, name: &Label, fields: &[(&str, Option<&str>)]) -> Label {
    let mut label = Label::default();
    label.lines.push(run(&format!("<<{header}>>"), false));
    for line in &name.lines {
        label.lines.push(
            line.iter()
                .map(|r| TextRun {
                    bold: true,
                    ..r.clone()
                })
                .collect(),
        );
    }
    for (key, value) in fields {
        if let Some(value) = value {
            label.lines.push(run(&format!("{key}: {value}"), false));
        }
    }
    label
}

#[cfg(feature = "layout")]
/// Convert a requirement diagram into a graph layout spec.
#[must_use]
pub fn to_graph(diagram: &RequirementDiagram, config: &Config) -> GraphSpec {
    let mut spec = GraphSpec {
        direction: diagram.direction,
        curve: config.curve,
        ..GraphSpec::default()
    };
    let mut node_of: BTreeMap<&str, usize> = BTreeMap::new();
    for block in &diagram.order {
        let (name, label, classes, style) = match *block {
            Block::Requirement(i) => {
                let r = &diagram.requirements[i];
                let label = block_label(
                    r.kind.display(),
                    &r.label,
                    &[
                        ("ID", r.id.as_deref()),
                        ("Text", r.text.as_deref()),
                        ("Risk", r.risk.map(Risk::display)),
                        ("Verification", r.verify_method.map(VerifyMethod::display)),
                    ],
                );
                (&r.name, label, &r.classes, &r.style)
            }
            Block::Element(i) => {
                let e = &diagram.elements[i];
                let label = block_label(
                    "Element",
                    &e.label,
                    &[
                        ("Type", e.kind.as_deref()),
                        ("Doc Ref", e.doc_ref.as_deref()),
                    ],
                );
                (&e.name, label, &e.classes, &e.style)
            }
        };
        node_of.insert(name.as_str(), spec.nodes.len());
        spec.nodes.push(GraphNode {
            id: name.clone(),
            shape: NodeShape::Rect,
            label,
            role: Role::Node,
            style: resolve_style(&diagram.class_defs, classes, style),
            classes: classes.clone(),
            show_label: true,
            ..GraphNode::default()
        });
    }
    for (index, relationship) in diagram.relationships.iter().enumerate() {
        let (Some(&from), Some(&to)) = (
            node_of.get(relationship.source.as_str()),
            node_of.get(relationship.target.as_str()),
        ) else {
            continue;
        };
        let mut edge = GraphEdge::new(
            format!("rel{index}"),
            Endpoint::Node(from),
            Endpoint::Node(to),
        );
        edge.label = Some(Label::plain(&format!(
            "<<{}>>",
            relationship.kind.keyword()
        )));
        if relationship.kind == RelationKind::Contains {
            edge.start = Marker::Circle;
            edge.end = Marker::None;
        } else {
            edge.line = LineKind::Dotted;
        }
        spec.edges.push(edge);
    }
    spec
}

#[cfg(feature = "layout")]
/// Lay out a requirement diagram.
#[must_use]
pub fn layout(diagram: &RequirementDiagram, config: &Config, metrics: &Metrics<'_>) -> Scene {
    layout_graph(&to_graph(diagram, config), metrics)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(diagram: &RequirementDiagram) -> usize {
    diagram.order.len() + diagram.relationships.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn diagram(source: &str) -> RequirementDiagram {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    fn error(source: &str) -> String {
        parse(&preprocess(source).unwrap()).unwrap_err().message
    }

    #[test]
    fn blocks_and_relationships() {
        let d = diagram(
            "requirementDiagram\n\n    requirement test_req {\n    id: 1\n    text: the test text.\n    risk: high\n    verifymethod: test\n    }\n\n    element test_entity {\n    type: simulation\n    docRef: reqs/test_entity\n    }\n\n    test_entity - satisfies -> test_req\n    test_req <- copies - other\n",
        );
        assert_eq!(d.requirements.len(), 1);
        let r = &d.requirements[0];
        assert_eq!(r.id.as_deref(), Some("1"));
        assert_eq!(r.text.as_deref(), Some("the test text."));
        assert_eq!(r.risk, Some(Risk::High));
        assert_eq!(r.verify_method, Some(VerifyMethod::Test));
        assert_eq!(d.elements[0].kind.as_deref(), Some("simulation"));
        assert_eq!(d.elements[0].doc_ref.as_deref(), Some("reqs/test_entity"));
        assert_eq!(d.relationships[0].source, "test_entity");
        assert_eq!(d.relationships[0].kind, RelationKind::Satisfies);
        assert_eq!(d.relationships[1].source, "other");
        assert_eq!(d.relationships[1].target, "test_req");
        assert_eq!(d.relationships[1].kind, RelationKind::Copies);
        assert_eq!(d.order.len(), 3);
    }

    #[test]
    fn kinds_classes_and_direction() {
        let d = diagram(
            "requirementDiagram\n  direction LR\n  designConstraint \"Quoted Name\":::important {\n    id: 1.2\n  }\n  functionalRequirement f {\n  }\n  classDef important fill:#f96\n  class f important\n  style f stroke:#333\n  f:::other\n",
        );
        assert_eq!(d.direction, Direction::LeftRight);
        assert_eq!(d.requirements[0].kind, RequirementKind::DesignConstraint);
        assert_eq!(d.requirements[0].name, "Quoted Name");
        assert_eq!(d.requirements[0].classes, vec!["important"]);
        assert_eq!(d.requirements[1].classes, vec!["important", "other"]);
        assert_eq!(d.requirements[1].style.get("stroke"), Some("#333"));
        assert!(d.class_defs.contains_key("important"));
    }

    #[test]
    fn errors() {
        assert!(error("requirementDiagram\n  requirement a {\n    id: 1\n").contains("not closed"));
        assert!(
            error("requirementDiagram\n  requirement a {\n    risk: huge\n  }").contains("risk")
        );
        assert!(
            error("requirementDiagram\n  requirement a {\n    colour: red\n  }").contains("field")
        );
        assert!(error("requirementDiagram\n  a - likes -> b").contains("relationship"));
        assert!(error("requirementDiagram\n  requirement a\n").contains('{'));
        assert!(error("requirementDiagram\n  what is this").contains("unexpected"));
    }
}
