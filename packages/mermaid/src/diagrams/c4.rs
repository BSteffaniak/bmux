//! C4 diagrams (`C4Context`, `C4Container`, `C4Component`, `C4Dynamic`, `C4Deployment`):
//! AST, parser for the C4-PlantUML-style macro calls, and layout through the layered graph
//! engine with boundaries as clusters.

use std::collections::BTreeMap;

#[cfg(feature = "layout")]
use crate::config::Config;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::layout::graph::{Endpoint, GraphCluster, GraphEdge, GraphNode, GraphSpec, layout_graph};
#[cfg(feature = "layout")]
use crate::model::NodeShape;
#[cfg(feature = "layout")]
use crate::model::{Marker, Role};
use crate::parse_util::{after_keyword_line, lines_from};
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, Point, Scene, TextItem};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::{Label, TextRun, parse_label, wrap_words};
use crate::text::{decode_entities, sanitize};

/// Which C4 diagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum C4Variant {
    /// `C4Context`.
    #[default]
    Context,
    /// `C4Container`.
    Container,
    /// `C4Component`.
    Component,
    /// `C4Dynamic`.
    Dynamic,
    /// `C4Deployment`.
    Deployment,
}

/// Element families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum ElementKind {
    /// `Person`.
    #[default]
    Person,
    /// `System`.
    System,
    /// `SystemDb`.
    SystemDb,
    /// `SystemQueue`.
    SystemQueue,
    /// `Container`.
    Container,
    /// `ContainerDb`.
    ContainerDb,
    /// `ContainerQueue`.
    ContainerQueue,
    /// `Component`.
    Component,
    /// `ComponentDb`.
    ComponentDb,
    /// `ComponentQueue`.
    ComponentQueue,
}

impl ElementKind {
    /// Whether the element takes a technology argument (containers and components).
    #[must_use]
    pub const fn has_technology(self) -> bool {
        !matches!(
            self,
            Self::Person | Self::System | Self::SystemDb | Self::SystemQueue
        )
    }

    /// The stereotype shown in the box.
    #[must_use]
    pub const fn stereotype(self, external: bool) -> &'static str {
        match (self, external) {
            (Self::Person, false) => "person",
            (Self::Person, true) => "external_person",
            (Self::System, false) => "system",
            (Self::System, true) => "external_system",
            (Self::SystemDb, false) => "system_db",
            (Self::SystemDb, true) => "external_system_db",
            (Self::SystemQueue, false) => "system_queue",
            (Self::SystemQueue, true) => "external_system_queue",
            (Self::Container, false) => "container",
            (Self::Container, true) => "external_container",
            (Self::ContainerDb, false) => "container_db",
            (Self::ContainerDb, true) => "external_container_db",
            (Self::ContainerQueue, false) => "container_queue",
            (Self::ContainerQueue, true) => "external_container_queue",
            (Self::Component, false) => "component",
            (Self::Component, true) => "external_component",
            (Self::ComponentDb, false) => "component_db",
            (Self::ComponentDb, true) => "external_component_db",
            (Self::ComponentQueue, false) => "component_queue",
            (Self::ComponentQueue, true) => "external_component_queue",
        }
    }

    fn parse(name: &str) -> Option<(Self, bool)> {
        let (base, external) = name
            .strip_suffix("_Ext")
            .map_or((name, false), |base| (base, true));
        let kind = match base {
            "Person" => Self::Person,
            "System" => Self::System,
            "SystemDb" => Self::SystemDb,
            "SystemQueue" => Self::SystemQueue,
            "Container" => Self::Container,
            "ContainerDb" => Self::ContainerDb,
            "ContainerQueue" => Self::ContainerQueue,
            "Component" => Self::Component,
            "ComponentDb" => Self::ComponentDb,
            "ComponentQueue" => Self::ComponentQueue,
            _ => return None,
        };
        Some((kind, external))
    }
}

/// Colours from `UpdateElementStyle` / `UpdateRelStyle`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct C4Style {
    /// `$fontColor` / `$textColor`.
    pub font_color: Option<String>,
    /// `$bgColor`.
    pub background: Option<String>,
    /// `$borderColor` / `$lineColor`.
    pub border: Option<String>,
}

/// A person, system, container or component.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct C4Element {
    /// Alias (the id relationships use).
    pub alias: String,
    /// Display name.
    pub label: String,
    /// Family.
    pub kind: ElementKind,
    /// `_Ext` variant.
    pub external: bool,
    /// Technology (containers and components).
    pub technology: Option<String>,
    /// Description.
    pub description: Option<String>,
    /// `$sprite`.
    pub sprite: Option<String>,
    /// `$tags`.
    pub tags: Option<String>,
    /// `$link`.
    pub link: Option<String>,
    /// Enclosing boundary (index into [`C4Diagram::boundaries`]).
    pub boundary: Option<usize>,
    /// Colour overrides.
    pub style: C4Style,
    /// Source span.
    pub span: Span,
}

/// Boundary families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum BoundaryKind {
    /// `Boundary`.
    #[default]
    Boundary,
    /// `Enterprise_Boundary`.
    Enterprise,
    /// `System_Boundary`.
    System,
    /// `Container_Boundary`.
    Container,
    /// `Deployment_Node`.
    DeploymentNode,
    /// `Node`.
    Node,
    /// `Node_L`.
    NodeLeft,
    /// `Node_R`.
    NodeRight,
}

impl BoundaryKind {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "Boundary" => Self::Boundary,
            "Enterprise_Boundary" => Self::Enterprise,
            "System_Boundary" => Self::System,
            "Container_Boundary" => Self::Container,
            "Deployment_Node" => Self::DeploymentNode,
            "Node" => Self::Node,
            "Node_L" => Self::NodeLeft,
            "Node_R" => Self::NodeRight,
            _ => return None,
        })
    }

    const fn is_node(self) -> bool {
        matches!(
            self,
            Self::DeploymentNode | Self::Node | Self::NodeLeft | Self::NodeRight
        )
    }
}

/// A boundary or deployment node (contains elements and other boundaries).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct C4Boundary {
    /// Alias.
    pub alias: String,
    /// Display name.
    pub label: String,
    /// Family.
    pub kind: BoundaryKind,
    /// Type text shown under the name (`[ENTERPRISE]`, a node's type, ...).
    pub boundary_type: Option<String>,
    /// Description (deployment nodes).
    pub description: Option<String>,
    /// `$tags`.
    pub tags: Option<String>,
    /// `$link`.
    pub link: Option<String>,
    /// Enclosing boundary.
    pub parent: Option<usize>,
    /// Source span.
    pub span: Span,
}

/// Relationship direction hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum RelDirection {
    /// `Rel`.
    #[default]
    Default,
    /// `Rel_U` / `Rel_Up`.
    Up,
    /// `Rel_D` / `Rel_Down`.
    Down,
    /// `Rel_L` / `Rel_Left`.
    Left,
    /// `Rel_R` / `Rel_Right`.
    Right,
    /// `Rel_Back`: drawn from `to` back to `from`.
    Back,
}

/// A relationship.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct C4Relation {
    /// Source alias.
    pub from: String,
    /// Target alias.
    pub to: String,
    /// Label.
    pub label: String,
    /// Technology.
    pub technology: Option<String>,
    /// Description.
    pub description: Option<String>,
    /// `$sprite`.
    pub sprite: Option<String>,
    /// `$tags`.
    pub tags: Option<String>,
    /// `$link`.
    pub link: Option<String>,
    /// `BiRel`.
    pub bidirectional: bool,
    /// Direction hint.
    pub direction: RelDirection,
    /// `RelIndex` index.
    pub index: Option<String>,
    /// Colour overrides.
    pub style: C4Style,
    /// Source span.
    pub span: Span,
}

/// A parsed C4 diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct C4Diagram {
    /// Which diagram.
    pub variant: C4Variant,
    /// `title`.
    pub title: Option<String>,
    /// Elements in source order.
    pub elements: Vec<C4Element>,
    /// Boundaries in source order.
    pub boundaries: Vec<C4Boundary>,
    /// Relationships in source order.
    pub relations: Vec<C4Relation>,
    /// `UpdateLayoutConfig($c4ShapeInRow)`.
    pub shapes_in_row: Option<u32>,
    /// `UpdateLayoutConfig($c4BoundaryInRow)`.
    pub boundaries_in_row: Option<u32>,
}

/// One macro argument.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Arg {
    Positional(String),
    Named(String, String),
}

fn clean(text: &str) -> String {
    sanitize(&decode_entities(text.trim()))
}

/// Split `a, "b, c", $x="y"` into arguments.
fn split_args(text: &str, span: Span) -> ParseResult<Vec<Arg>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut was_quoted = false;
    let mut push = |current: &mut String, was_quoted: &mut bool| {
        let raw = std::mem::take(current);
        let raw = raw.trim();
        let arg = if let Some(rest) = raw.strip_prefix('$')
            && let Some((name, value)) = rest.split_once('=')
        {
            Arg::Named(
                name.trim().to_string(),
                clean(value.trim().trim_matches('"')),
            )
        } else {
            Arg::Positional(clean(raw.trim_matches('"')))
        };
        if !raw.is_empty() || *was_quoted {
            args.push(arg);
        }
        *was_quoted = false;
    };
    for ch in text.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                was_quoted = true;
                current.push(ch);
            }
            ',' if !quoted => push(&mut current, &mut was_quoted),
            _ => current.push(ch),
        }
    }
    if quoted {
        return Err(ParseError::new(span, "unterminated string in arguments"));
    }
    push(&mut current, &mut was_quoted);
    Ok(args)
}

/// Positional arguments and named arguments of a call.
struct Call {
    positional: Vec<String>,
    named: BTreeMap<String, String>,
}

impl Call {
    fn get(&self, index: usize, name: &str) -> Option<String> {
        self.named
            .get(name)
            .cloned()
            .or_else(|| self.positional.get(index).cloned())
            .filter(|v| !v.is_empty())
    }
}

fn call(args: Vec<Arg>) -> Call {
    let mut positional = Vec::new();
    let mut named = BTreeMap::new();
    for arg in args {
        match arg {
            Arg::Positional(v) => positional.push(v),
            Arg::Named(n, v) => {
                named.insert(n, v);
            }
        }
    }
    Call { positional, named }
}

/// Parse a C4 diagram.
///
/// # Errors
/// Returns the first syntax error.
#[allow(clippy::too_many_lines)] // One arm per macro family.
pub fn parse(pre: &Preprocessed) -> ParseResult<C4Diagram> {
    let src = pre.body.as_str();
    let keyword = &src[pre.keyword_span.start..pre.keyword_span.end];
    let mut diagram = C4Diagram {
        variant: match keyword {
            "C4Container" => C4Variant::Container,
            "C4Component" => C4Variant::Component,
            "C4Dynamic" => C4Variant::Dynamic,
            "C4Deployment" => C4Variant::Deployment,
            _ => C4Variant::Context,
        },
        ..C4Diagram::default()
    };
    let start = after_keyword_line(src, pre.keyword_span.end);
    let mut stack: Vec<usize> = Vec::new();
    // A boundary whose `{` is on the next line.
    let mut awaiting_brace: Option<usize> = None;
    let mut aliases: BTreeMap<String, Span> = BTreeMap::new();
    for (span, line) in lines_from(src, start) {
        let line = line.trim_end_matches(';').trim();
        if line == "{" {
            let Some(boundary) = awaiting_brace.take() else {
                return Err(ParseError::new(span, "unexpected `{`"));
            };
            stack.push(boundary);
            continue;
        }
        awaiting_brace = None;
        if line == "}" {
            if stack.pop().is_none() {
                return Err(ParseError::new(span, "unmatched `}`")
                    .with_help("every `}` closes a Boundary(...) { block"));
            }
            continue;
        }
        if let Some(title) = line.strip_prefix("title")
            && (title.is_empty() || title.starts_with(char::is_whitespace))
        {
            diagram.title = Some(clean(title));
            continue;
        }
        let Some(open) = line.find('(') else {
            return Err(
                ParseError::new(span, format!("unexpected `{line}`")).with_help(
                    "expected a macro call such as Person(alias, \"Label\") or Rel(a, b, \"Uses\")",
                ),
            );
        };
        let name = line[..open].trim();
        let after = &line[open + 1..];
        let Some(close) = after.rfind(')') else {
            return Err(ParseError::new(span, format!("`{name}(` is not closed"))
                .with_help("close the argument list with `)`"));
        };
        let tail = after[close + 1..].trim();
        let opens_block = tail == "{";
        if !tail.is_empty() && !opens_block {
            return Err(ParseError::new(
                span,
                format!("unexpected `{tail}` after `{name}(...)`"),
            ));
        }
        let args = call(split_args(&after[..close], span)?);
        let required = |count: usize, what: &str| -> ParseResult<()> {
            if args.positional.len() < count {
                return Err(ParseError::new(
                    span,
                    format!("`{name}` needs at least {count} arguments ({what})"),
                ));
            }
            Ok(())
        };
        let parent = stack.last().copied();
        if let Some((kind, external)) = ElementKind::parse(name) {
            required(2, "alias and label")?;
            let alias = args.positional[0].clone();
            if aliases.insert(alias.clone(), span).is_some() {
                return Err(ParseError::new(
                    span,
                    format!("alias `{alias}` is used twice"),
                ));
            }
            let (technology, description) = if kind.has_technology() {
                (args.get(2, "techn"), args.get(3, "descr"))
            } else {
                (None, args.get(2, "descr"))
            };
            let extra = if kind.has_technology() { 4 } else { 3 };
            diagram.elements.push(C4Element {
                alias,
                label: args.positional[1].clone(),
                kind,
                external,
                technology,
                description,
                sprite: args.get(extra, "sprite"),
                tags: args.get(extra + 1, "tags"),
                link: args.get(extra + 2, "link"),
                boundary: parent,
                style: C4Style::default(),
                span,
            });
            if opens_block {
                return Err(ParseError::new(
                    span,
                    format!("`{name}` cannot contain a block"),
                ));
            }
            continue;
        }
        if let Some(kind) = BoundaryKind::parse(name) {
            required(2, "alias and label")?;
            let alias = args.positional[0].clone();
            if aliases.insert(alias.clone(), span).is_some() {
                return Err(ParseError::new(
                    span,
                    format!("alias `{alias}` is used twice"),
                ));
            }
            let (boundary_type, description, tags_at) = match kind {
                BoundaryKind::Boundary => (args.get(2, "type"), None, 3),
                k if k.is_node() => (args.get(2, "type"), args.get(3, "descr"), 5),
                _ => (None, None, 2),
            };
            let boundary_type = boundary_type.or_else(|| {
                match kind {
                    BoundaryKind::Enterprise => Some("ENTERPRISE"),
                    BoundaryKind::System => Some("SYSTEM"),
                    BoundaryKind::Container => Some("CONTAINER"),
                    _ => None,
                }
                .map(str::to_string)
            });
            diagram.boundaries.push(C4Boundary {
                alias,
                label: args.positional[1].clone(),
                kind,
                boundary_type,
                description,
                tags: args.get(tags_at, "tags"),
                link: args.get(tags_at + 1, "link"),
                parent,
                span,
            });
            let index = diagram.boundaries.len() - 1;
            if opens_block {
                stack.push(index);
            } else {
                awaiting_brace = Some(index);
            }
            continue;
        }
        let relation = match name {
            "Rel" | "Rel_Neighbor" => Some((RelDirection::Default, false, false)),
            "BiRel" | "BiRel_Neighbor" => Some((RelDirection::Default, true, false)),
            "Rel_U" | "Rel_Up" => Some((RelDirection::Up, false, false)),
            "Rel_D" | "Rel_Down" => Some((RelDirection::Down, false, false)),
            "Rel_L" | "Rel_Left" => Some((RelDirection::Left, false, false)),
            "Rel_R" | "Rel_Right" => Some((RelDirection::Right, false, false)),
            "Rel_Back" | "Rel_Back_Neighbor" => Some((RelDirection::Back, false, false)),
            "BiRel_U" | "BiRel_Up" => Some((RelDirection::Up, true, false)),
            "BiRel_D" | "BiRel_Down" => Some((RelDirection::Down, true, false)),
            "BiRel_L" | "BiRel_Left" => Some((RelDirection::Left, true, false)),
            "BiRel_R" | "BiRel_Right" => Some((RelDirection::Right, true, false)),
            "RelIndex" => Some((RelDirection::Default, false, true)),
            _ => None,
        };
        if let Some((direction, bidirectional, indexed)) = relation {
            let shift = usize::from(indexed);
            required(3 + shift, "from, to and label")?;
            diagram.relations.push(C4Relation {
                from: args.positional[shift].clone(),
                to: args.positional[shift + 1].clone(),
                label: args.positional[shift + 2].clone(),
                technology: args.get(shift + 3, "techn"),
                description: args.get(shift + 4, "descr"),
                sprite: args.get(shift + 5, "sprite"),
                tags: args.get(shift + 6, "tags"),
                link: args.get(shift + 7, "link"),
                bidirectional,
                direction,
                index: indexed.then(|| args.positional[0].clone()),
                style: C4Style::default(),
                span,
            });
            continue;
        }
        match name {
            "UpdateElementStyle" => {
                required(1, "element alias")?;
                let alias = &args.positional[0];
                let style = C4Style {
                    font_color: args.named.get("fontColor").cloned(),
                    background: args.named.get("bgColor").cloned(),
                    border: args.named.get("borderColor").cloned(),
                };
                if let Some(element) = diagram.elements.iter_mut().find(|e| &e.alias == alias) {
                    element.style = style;
                }
            }
            "UpdateRelStyle" => {
                required(2, "from and to")?;
                let (from, to) = (&args.positional[0], &args.positional[1]);
                let style = C4Style {
                    font_color: args.named.get("textColor").cloned(),
                    background: None,
                    border: args.named.get("lineColor").cloned(),
                };
                for relation in diagram
                    .relations
                    .iter_mut()
                    .filter(|r| &r.from == from && &r.to == to)
                {
                    relation.style = style.clone();
                }
            }
            "UpdateLayoutConfig" => {
                let number = |key: &str| args.named.get(key).and_then(|v| v.parse::<u32>().ok());
                diagram.shapes_in_row = number("c4ShapeInRow").or(diagram.shapes_in_row);
                diagram.boundaries_in_row = number("c4BoundaryInRow").or(diagram.boundaries_in_row);
            }
            // Accepted and not drawn: tags and legend customisation.
            "UpdateBoundaryStyle"
            | "AddElementTag"
            | "AddRelTag"
            | "AddBoundaryTag"
            | "UpdateElementTag"
            | "UpdateRelTag"
            | "SHOW_LEGEND"
            | "LAYOUT_TOP_DOWN"
            | "LAYOUT_LEFT_RIGHT"
            | "LAYOUT_LANDSCAPE"
            | "HIDE_STEREOTYPE" => {}
            _ => {
                return Err(
                    ParseError::new(span, format!("unknown C4 macro `{name}`")).with_help(
                        "use Person / System / Container / Component (with Db, Queue and _Ext \
                         variants), a Boundary or Deployment_Node, or Rel / BiRel / RelIndex",
                    ),
                );
            }
        }
    }
    if let Some(&open) = stack.last() {
        return Err(
            ParseError::new(diagram.boundaries[open].span, "boundary is not closed")
                .with_help("close it with `}`"),
        );
    }
    for relation in &diagram.relations {
        for alias in [&relation.from, &relation.to] {
            if !diagram.elements.iter().any(|e| &e.alias == alias)
                && !diagram.boundaries.iter().any(|b| &b.alias == alias)
            {
                return Err(ParseError::new(
                    relation.span,
                    format!("relationship refers to unknown alias `{alias}`"),
                ));
            }
        }
    }
    Ok(diagram)
}

#[cfg(feature = "layout")]
fn run(text: &str, bold: bool, italic: bool) -> Vec<TextRun> {
    vec![TextRun {
        text: text.to_string(),
        bold,
        italic,
        ..TextRun::default()
    }]
}

#[cfg(feature = "layout")]
/// Description lines: `<br>` breaks, then word wrap.
fn wrapped(text: &str, max: usize) -> Vec<String> {
    parse_label(text, false)
        .plain_lines()
        .iter()
        .flat_map(|line| wrap_words(line, max))
        .collect()
}

#[cfg(feature = "layout")]
fn element_label(element: &C4Element) -> Label {
    let mut label = Label::default();
    label.lines.push(run(
        &format!("«{}»", element.kind.stereotype(element.external)),
        false,
        false,
    ));
    for line in wrapped(&element.label, 28) {
        label.lines.push(run(&line, true, false));
    }
    if let Some(technology) = &element.technology {
        label
            .lines
            .push(run(&format!("[{technology}]"), false, true));
    }
    if let Some(description) = &element.description {
        for line in wrapped(description, 32) {
            label.lines.push(run(&line, false, false));
        }
    }
    label
}

#[cfg(feature = "layout")]
/// Mermaid's C4 palette: (fill, stroke).
const fn palette(kind: ElementKind, external: bool) -> (&'static str, &'static str) {
    if external {
        return match kind {
            ElementKind::Person => ("#686868", "#8a8a8a"),
            _ => ("#999999", "#8a8a8a"),
        };
    }
    match kind {
        ElementKind::Person => ("#08427b", "#073b6f"),
        ElementKind::System | ElementKind::SystemDb | ElementKind::SystemQueue => {
            ("#1168bd", "#3c7fc0")
        }
        ElementKind::Container | ElementKind::ContainerDb | ElementKind::ContainerQueue => {
            ("#438dd5", "#3c7fc0")
        }
        ElementKind::Component | ElementKind::ComponentDb | ElementKind::ComponentQueue => {
            ("#85bbf0", "#78a8d8")
        }
    }
}

#[cfg(feature = "layout")]
const fn shape(kind: ElementKind) -> NodeShape {
    match kind {
        ElementKind::Person => NodeShape::RoundRect,
        ElementKind::SystemDb | ElementKind::ContainerDb | ElementKind::ComponentDb => {
            NodeShape::Cylinder
        }
        ElementKind::SystemQueue | ElementKind::ContainerQueue | ElementKind::ComponentQueue => {
            NodeShape::HorizontalCylinder
        }
        _ => NodeShape::Rect,
    }
}

#[cfg(feature = "layout")]
fn element_style(element: &C4Element) -> Style {
    let (fill, stroke) = palette(element.kind, element.external);
    let text = if matches!(
        element.kind,
        ElementKind::Component | ElementKind::ComponentDb | ElementKind::ComponentQueue
    ) && !element.external
    {
        "#000000"
    } else {
        "#ffffff"
    };
    let mut style = Style::parse(&format!("fill:{fill},stroke:{stroke},color:{text}"));
    let overrides = [
        ("fill", &element.style.background),
        ("stroke", &element.style.border),
        ("color", &element.style.font_color),
    ];
    for (key, value) in overrides {
        if let Some(value) = value {
            style.extend(&Style::parse(&format!("{key}:{value}")));
        }
    }
    style
}

#[cfg(feature = "layout")]
/// Convert a C4 diagram into a graph layout spec.
#[must_use]
#[allow(clippy::too_many_lines)] // Boundaries, elements, then relationships.
pub fn to_graph(diagram: &C4Diagram, config: &Config) -> GraphSpec {
    let mut spec = GraphSpec {
        curve: config.curve,
        ..GraphSpec::default()
    };
    let mut cluster_of: BTreeMap<&str, usize> = BTreeMap::new();
    for boundary in &diagram.boundaries {
        let mut label = Label::default();
        for line in wrapped(&boundary.label, 30) {
            label.lines.push(run(&line, true, false));
        }
        if let Some(kind) = &boundary.boundary_type {
            for line in wrapped(&format!("[{kind}]"), 30) {
                label.lines.push(run(&line, false, false));
            }
        }
        if let Some(description) = &boundary.description {
            for line in wrapped(description, 30) {
                label.lines.push(run(&line, false, true));
            }
        }
        cluster_of.insert(boundary.alias.as_str(), spec.clusters.len());
        spec.clusters.push(GraphCluster {
            id: boundary.alias.clone(),
            label,
            parent: boundary.parent,
            role: Role::Cluster,
            style: if boundary.kind.is_node() {
                Style::default()
            } else {
                Style::parse("stroke-dasharray:7 7")
            },
            ..GraphCluster::default()
        });
    }
    let mut node_of: BTreeMap<&str, usize> = BTreeMap::new();
    for element in &diagram.elements {
        node_of.insert(element.alias.as_str(), spec.nodes.len());
        spec.nodes.push(GraphNode {
            id: element.alias.clone(),
            shape: shape(element.kind),
            label: element_label(element),
            role: Role::Node,
            style: element_style(element),
            link: element.link.clone(),
            cluster: element.boundary,
            show_label: true,
            ..GraphNode::default()
        });
    }
    let endpoint = |alias: &str| {
        node_of
            .get(alias)
            .map(|&n| Endpoint::Node(n))
            .or_else(|| cluster_of.get(alias).map(|&c| Endpoint::Cluster(c)))
    };
    for (index, relation) in diagram.relations.iter().enumerate() {
        let (Some(from), Some(to)) = (endpoint(&relation.from), endpoint(&relation.to)) else {
            continue;
        };
        let mut text = relation.label.clone();
        if diagram.variant == C4Variant::Dynamic {
            let number = relation
                .index
                .clone()
                .unwrap_or_else(|| (index + 1).to_string());
            text = format!("{number}: {text}");
        }
        let mut label = Label::default();
        for line in wrapped(&text, 28) {
            label.lines.push(run(&line, false, false));
        }
        if let Some(technology) = &relation.technology {
            label
                .lines
                .push(run(&format!("[{technology}]"), false, true));
        }
        // Up and back relations rank the target above the source: lay the edge out
        // reversed and draw the arrowhead at its start.
        let reversed = matches!(relation.direction, RelDirection::Up | RelDirection::Back);
        let (a, b) = if reversed { (to, from) } else { (from, to) };
        let mut edge = GraphEdge::new(format!("rel{index}"), a, b);
        if reversed {
            edge.start = if relation.direction == RelDirection::Up || relation.bidirectional {
                Marker::Arrow
            } else {
                Marker::None
            };
            edge.end = if relation.direction == RelDirection::Back || relation.bidirectional {
                Marker::Arrow
            } else {
                Marker::None
            };
        } else if relation.bidirectional {
            edge.start = Marker::Arrow;
        }
        edge.label = Some(label);
        let mut style = Style::default();
        if let Some(color) = &relation.style.border {
            style.extend(&Style::parse(&format!("stroke:{color}")));
        }
        if let Some(color) = &relation.style.font_color {
            style.extend(&Style::parse(&format!("color:{color}")));
        }
        edge.style = style;
        spec.edges.push(edge);
    }
    spec
}

#[cfg(feature = "layout")]
/// Lay out a C4 diagram.
#[must_use]
pub fn layout(diagram: &C4Diagram, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let mut scene = layout_graph(&to_graph(diagram, config), metrics);
    if let Some(title) = diagram.title.as_deref().filter(|t| !t.is_empty()) {
        let label = Label::plain(title);
        let (w, h) = metrics.label_size(&label);
        let gap = metrics.pick(10.0, 1.0);
        let shift = h + gap;
        scene.translate(0.0, shift);
        scene.height += shift;
        scene.width = scene.width.max(2.0f64.mul_add(metrics.diagram_pad, w));
        let x = if metrics.is_cells() {
            ((scene.width - w) / 2.0).floor() + w / 2.0
        } else {
            scene.width / 2.0
        };
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(x, metrics.diagram_pad + h / 2.0),
            anchor: Anchor::Middle,
            label,
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
    }
    scene
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(diagram: &C4Diagram) -> usize {
    diagram.elements.len() + diagram.boundaries.len() + diagram.relations.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn diagram(source: &str) -> C4Diagram {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    fn error(source: &str) -> String {
        parse(&preprocess(source).unwrap()).unwrap_err().message
    }

    #[test]
    fn elements_boundaries_and_relations() {
        let d = diagram(
            "C4Container\n  title Containers\n  Person(user, \"User\", \"A user, with commas\")\n  System_Boundary(sb, \"Shop\") {\n    Container(web, \"Web\", \"Rust\", \"Serves pages\", $tags=\"v1\")\n    ContainerDb_Ext(db, \"DB\", \"Postgres\")\n  }\n  Rel(user, web, \"Uses\", \"HTTPS\")\n  BiRel(web, db, \"Reads\")\n  Rel_Back(db, web, \"Back\")\n  UpdateElementStyle(user, $bgColor=\"grey\")\n  UpdateRelStyle(user, web, $lineColor=\"red\")\n  UpdateLayoutConfig($c4ShapeInRow=\"3\", $c4BoundaryInRow=\"1\")",
        );
        assert_eq!(d.variant, C4Variant::Container);
        assert_eq!(d.title.as_deref(), Some("Containers"));
        assert_eq!(
            d.elements[0].description.as_deref(),
            Some("A user, with commas")
        );
        assert_eq!(d.elements[1].technology.as_deref(), Some("Rust"));
        assert_eq!(d.elements[1].description.as_deref(), Some("Serves pages"));
        assert_eq!(d.elements[1].tags.as_deref(), Some("v1"));
        assert_eq!(d.elements[1].boundary, Some(0));
        assert!(d.elements[2].external);
        assert_eq!(d.elements[2].kind, ElementKind::ContainerDb);
        assert_eq!(d.boundaries[0].boundary_type.as_deref(), Some("SYSTEM"));
        assert_eq!(d.relations[0].technology.as_deref(), Some("HTTPS"));
        assert!(d.relations[1].bidirectional);
        assert_eq!(d.relations[2].direction, RelDirection::Back);
        assert_eq!(d.elements[0].style.background.as_deref(), Some("grey"));
        assert_eq!(d.relations[0].style.border.as_deref(), Some("red"));
        assert_eq!(d.shapes_in_row, Some(3));
        assert_eq!(d.boundaries_in_row, Some(1));
    }

    #[test]
    fn deployment_nodes_and_index() {
        let d = diagram(
            "C4Deployment\n  Deployment_Node(mob, \"Customer's mobile device\", \"Apple IOS or Android\"){\n    Container(app, \"Mobile App\", \"Xamarin\")\n  }\n  Node(n, \"Node\")\n  {\n    Container(api, \"API\")\n  }\n  RelIndex(1, app, api, \"Calls\")",
        );
        assert_eq!(d.boundaries[0].kind, BoundaryKind::DeploymentNode);
        assert_eq!(
            d.boundaries[0].boundary_type.as_deref(),
            Some("Apple IOS or Android")
        );
        assert_eq!(d.elements[1].boundary, Some(1));
        assert_eq!(d.relations[0].index.as_deref(), Some("1"));
        assert_eq!(d.relations[0].label, "Calls");
    }

    #[test]
    fn errors() {
        assert!(error("C4Context\n  Person(a)").contains("arguments"));
        assert!(
            error("C4Context\n  Boundary(b, \"B\") {\n  Person(a, \"A\")").contains("not closed")
        );
        assert!(
            error("C4Context\n  Person(a, \"A\")\n  Rel(a, b, \"x\")").contains("unknown alias")
        );
        assert!(error("C4Context\n  Persona(a, \"A\")").contains("unknown C4 macro"));
        assert!(error("C4Context\n  just text").contains("unexpected"));
        assert!(error("C4Context\n  }").contains("unmatched"));
    }
}
