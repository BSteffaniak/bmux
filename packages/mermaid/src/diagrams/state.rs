//! State diagrams (`stateDiagram-v2` / `stateDiagram`): AST, parser, and layout.
//!
//! Layout goes through the layered graph engine. Composite states and concurrent regions become clusters that are
//! laid out on their own (with their own direction) when no transition crosses them.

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
use crate::layout::graph::{
    Beside, BesideSide, Endpoint, GraphCluster, GraphEdge, GraphNode, GraphSpec, layout_graph,
};
use crate::model::Direction;
#[cfg(feature = "layout")]
use crate::model::{LineKind, Marker, NodeShape, Role};
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, LineItem, Point, Rect, RectItem, Scene, TextItem};
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::parse_label;
#[cfg(feature = "layout")]
use crate::text::{Label, TextRun};
use crate::text::{decode_entities, sanitize, unquote};

/// What kind of state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateKind {
    /// A plain state.
    #[default]
    Normal,
    /// `[*]` as a transition source.
    Start,
    /// `[*]` as a transition target.
    End,
    /// `<<choice>>`.
    Choice,
    /// `<<fork>>`.
    Fork,
    /// `<<join>>`.
    Join,
    /// A state with nested states (`state X { ... }`).
    Composite,
}

/// Where a state lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parent {
    /// Directly inside a composite state.
    State(usize),
    /// Inside a concurrent region.
    Region(usize),
}

/// A state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct State {
    /// Id (generated for `[*]` pseudo states).
    pub id: String,
    /// Display name (`state "Name" as id`), defaults to the id.
    pub name: Option<String>,
    /// `id : description` lines.
    pub descriptions: Vec<String>,
    /// Kind.
    pub kind: StateKind,
    /// Container.
    pub parent: Option<Parent>,
    /// `direction` inside a composite.
    pub direction: Option<Direction>,
    /// CSS classes.
    pub classes: Vec<String>,
    /// Inline style.
    pub style: Style,
    /// First mention.
    pub span: Span,
}

/// A concurrent region of a composite state (separated by `--`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// The composite state.
    pub state: usize,
}

/// A transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    /// Source state index.
    pub from: usize,
    /// Target state index.
    pub to: usize,
    /// Label after `:`.
    pub label: Option<String>,
    /// Source span.
    pub span: Span,
}

/// Note placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteSide {
    /// `left of`.
    Left,
    /// `right of`.
    Right,
}

/// A note attached to a state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateNote {
    /// Target state index.
    pub target: usize,
    /// Side.
    pub side: NoteSide,
    /// Text.
    pub text: String,
    /// Source span.
    pub span: Span,
}

/// A parsed state diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StateDiagram {
    /// Top-level direction.
    pub direction: Direction,
    /// States (including `[*]` pseudo states, one start and one end per scope).
    pub states: Vec<State>,
    /// Concurrent regions.
    pub regions: Vec<Region>,
    /// Transitions.
    pub transitions: Vec<Transition>,
    /// Notes.
    pub notes: Vec<StateNote>,
    /// `classDef`s.
    pub class_defs: BTreeMap<String, Style>,
}

impl StateDiagram {
    /// A state by id.
    #[must_use]
    pub fn state(&self, id: &str) -> Option<&State> {
        self.states.iter().find(|s| s.id == id)
    }
}

struct Parser {
    diagram: StateDiagram,
    index: BTreeMap<String, usize>,
    /// Open composite states with their current region.
    stack: Vec<(usize, Option<usize>)>,
}

fn is_id_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.'
}

/// Parse a state diagram.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &crate::source::Preprocessed) -> ParseResult<StateDiagram> {
    let src = pre.body.as_str();
    let start = crate::parse_util::after_keyword_line(src, pre.keyword_span.end);
    let mut parser = Parser {
        diagram: StateDiagram::default(),
        index: BTreeMap::new(),
        stack: Vec::new(),
    };
    let lines: Vec<(Span, &str)> = crate::parse_util::lines_from(src, start).collect();
    let mut index = 0;
    while index < lines.len() {
        index = parser.statement(&lines, index)?;
    }
    if let Some(&(open, _)) = parser.stack.last() {
        let state = &parser.diagram.states[open];
        return Err(ParseError::new(
            state.span,
            format!("composite state `{}` is not closed", state.id),
        )
        .with_help("close it with }"));
    }
    Ok(parser.diagram)
}

impl Parser {
    fn container(&self) -> Option<Parent> {
        self.stack
            .last()
            .map(|&(state, region)| region.map_or(Parent::State(state), Parent::Region))
    }

    fn scope_name(&self) -> String {
        match self.stack.last() {
            None => "root".to_string(),
            Some(&(state, None)) => self.diagram.states[state].id.clone(),
            Some(&(state, Some(region))) => {
                format!("{}-region{region}", self.diagram.states[state].id)
            }
        }
    }

    fn state_index(&mut self, id: &str, span: Span) -> usize {
        if let Some(&index) = self.index.get(id) {
            return index;
        }
        self.diagram.states.push(State {
            id: id.to_string(),
            parent: self.container(),
            span,
            ..State::default()
        });
        let index = self.diagram.states.len() - 1;
        self.index.insert(id.to_string(), index);
        index
    }

    fn pseudo(&mut self, start: bool, span: Span) -> usize {
        let id = format!(
            "{}_{}",
            self.scope_name(),
            if start { "start" } else { "end" }
        );
        let index = self.state_index(&id, span);
        self.diagram.states[index].kind = if start {
            StateKind::Start
        } else {
            StateKind::End
        };
        index
    }

    /// Parse `id`, `id:::class`, or `[*]`; returns the state index.
    fn reference(&mut self, text: &str, span: Span, source: bool) -> ParseResult<usize> {
        let text = text.trim();
        if text == "[*]" {
            return Ok(self.pseudo(source, span));
        }
        let (id, classes) = match text.split_once(":::") {
            Some((id, class)) => (id.trim(), Some(class.trim())),
            None => (text, None),
        };
        if id.is_empty() || !id.chars().all(is_id_char) {
            return Err(ParseError::new(span, format!("invalid state name `{id}`"))
                .with_help("state ids are letters, digits, `_` and `.`; use `state \"Long name\" as id` for other text"));
        }
        let index = self.state_index(id, span);
        if let Some(class) = classes {
            self.diagram.states[index].classes.push(class.to_string());
        }
        Ok(index)
    }

    #[allow(clippy::too_many_lines)] // One branch per statement form.
    fn statement(&mut self, lines: &[(Span, &str)], index: usize) -> ParseResult<usize> {
        let (span, raw) = lines[index];
        let line = raw.trim_end_matches(';').trim();
        if line == "}" {
            if self.stack.pop().is_none() {
                return Err(ParseError::new(span, "`}` without an open composite state"));
            }
            return Ok(index + 1);
        }
        if line == "--" {
            let Some(top) = self.stack.last_mut() else {
                return Err(ParseError::new(
                    span,
                    "`--` separates concurrent regions and is only allowed inside a composite state",
                ));
            };
            let state = top.0;
            if top.1.is_none() {
                // The states parsed so far form the first region.
                self.diagram.regions.push(Region { state });
                let first = self.diagram.regions.len() - 1;
                for s in &mut self.diagram.states {
                    if s.parent == Some(Parent::State(state)) {
                        s.parent = Some(Parent::Region(first));
                    }
                }
                // Rename the composite's own pseudo states into the first region's scope.
                let old_scope = self.diagram.states[state].id.clone();
                for suffix in ["start", "end"] {
                    let old = format!("{old_scope}_{suffix}");
                    if let Some(i) = self.index.remove(&old) {
                        let new = format!("{old_scope}-region{first}_{suffix}");
                        self.diagram.states[i].id.clone_from(&new);
                        self.index.insert(new, i);
                    }
                }
            }
            self.diagram.regions.push(Region { state });
            let region = self.diagram.regions.len() - 1;
            if let Some(top) = self.stack.last_mut() {
                top.1 = Some(region);
            }
            return Ok(index + 1);
        }
        let (word, rest) = split_word(line);
        match word {
            "direction" => {
                let direction = Direction::parse(rest).ok_or_else(|| {
                    ParseError::new(span, format!("unknown direction `{rest}`"))
                        .with_help("use TB, BT, LR or RL")
                })?;
                match self.stack.last() {
                    Some(&(state, _)) => self.diagram.states[state].direction = Some(direction),
                    None => self.diagram.direction = direction,
                }
                return Ok(index + 1);
            }
            "hide" | "scale" | "accTitle" | "accDescr" => return Ok(index + 1),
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
                // `class a, b className`: the class is the last word.
                let normalized = match rest.rsplit_once(char::is_whitespace) {
                    Some((ids, class)) => format!("{} {class}", ids.replace(' ', "")),
                    None => rest.to_string(),
                };
                let (ids, classes) = parse_class_assign(&normalized)
                    .ok_or_else(|| ParseError::new(span, "expected `class <ids> <className>`"))?;
                for id in ids {
                    let i = self.reference(&id, span, false)?;
                    self.diagram.states[i]
                        .classes
                        .extend(classes.iter().cloned());
                }
                return Ok(index + 1);
            }
            "style" => {
                let (ids, style) = split_word(rest);
                let style = Style::parse(style);
                for id in ids.split(',').filter(|s| !s.is_empty()) {
                    let i = self.reference(id, span, false)?;
                    self.diagram.states[i].style.extend(&style);
                }
                return Ok(index + 1);
            }
            "note" => return self.note(lines, index, rest),
            "state" => {
                self.state_statement(span, rest)?;
                return Ok(index + 1);
            }
            _ => {}
        }
        if let Some(arrow) = line.find("-->") {
            let left = &line[..arrow];
            let after = &line[arrow + 3..];
            let (right, label) = match after.find(':') {
                Some(colon) if !after[colon..].starts_with(":::") => {
                    (&after[..colon], Some(after[colon + 1..].trim()))
                }
                _ => (after, None),
            };
            if left.trim().is_empty() || right.trim().is_empty() {
                return Err(
                    ParseError::new(span, "transition needs a state on both sides")
                        .with_help("write A --> B"),
                );
            }
            let from = self.reference(left, span, true)?;
            let to = self.reference(right, span, false)?;
            self.diagram.transitions.push(Transition {
                from,
                to,
                label: label
                    .filter(|l| !l.is_empty())
                    .map(|l| sanitize(&decode_entities(l))),
                span,
            });
            return Ok(index + 1);
        }
        if let Some(colon) = line.find(':').filter(|&c| !line[c..].starts_with(":::")) {
            let id = line[..colon].trim();
            let description = line[colon + 1..].trim();
            let i = self.reference(id, span, false)?;
            if !description.is_empty() {
                self.diagram.states[i]
                    .descriptions
                    .push(sanitize(&decode_entities(description)));
            }
            return Ok(index + 1);
        }
        // A bare state id.
        self.reference(line, span, false).map_err(|_| {
            ParseError::new(span, format!("unexpected `{line}`"))
                .with_help("expected a state, a transition such as A --> B, or a keyword such as state / note / direction")
        })?;
        Ok(index + 1)
    }

    fn state_statement(&mut self, span: Span, rest: &str) -> ParseResult<()> {
        let opens = rest.ends_with('{');
        let rest = rest.trim_end_matches('{').trim();
        // `state "Name" as id`, `state id as "Name"`, `state id <<choice>>`, `state id`.
        let (name, id_part) = if let Some(quoted) = rest.strip_prefix('"') {
            let close = quoted
                .find('"')
                .ok_or_else(|| ParseError::new(span, "unterminated string"))?;
            let name = quoted[..close].to_string();
            let after = quoted[close + 1..].trim();
            let id = after.strip_prefix("as").map(str::trim).ok_or_else(|| {
                ParseError::new(span, "expected `as <id>` after the state name")
                    .with_help("write state \"Long name\" as id")
            })?;
            (Some(name), id.to_string())
        } else if let Some((id, name)) = rest.split_once(" as ") {
            (Some(unquote(name.trim()).0), id.trim().to_string())
        } else {
            (None, rest.to_string())
        };
        let (id, stereotype) = id_part.find("<<").map_or_else(
            || (id_part.trim().to_string(), None),
            |at| {
                let kind = id_part[at + 2..]
                    .trim_end_matches(">>")
                    .trim()
                    .to_ascii_lowercase();
                (id_part[..at].trim().to_string(), Some(kind))
            },
        );
        if id.is_empty() {
            return Err(ParseError::new(span, "state needs an id"));
        }
        let i = self.reference(&id, span, false)?;
        if let Some(name) = name {
            self.diagram.states[i].name = Some(sanitize(&decode_entities(&name)));
        }
        if let Some(kind) = stereotype {
            self.diagram.states[i].kind = match kind.as_str() {
                "choice" => StateKind::Choice,
                "fork" => StateKind::Fork,
                "join" => StateKind::Join,
                other => {
                    return Err(
                        ParseError::new(span, format!("unknown state type `<<{other}>>`"))
                            .with_help("use <<choice>>, <<fork>> or <<join>>"),
                    );
                }
            };
        }
        if opens {
            self.diagram.states[i].kind = StateKind::Composite;
            self.stack.push((i, None));
        }
        Ok(())
    }

    fn note(&mut self, lines: &[(Span, &str)], index: usize, rest: &str) -> ParseResult<usize> {
        let (span, _) = lines[index];
        let (side, after) = if let Some(after) = rest.strip_prefix("right of") {
            (NoteSide::Right, after)
        } else if let Some(after) = rest.strip_prefix("left of") {
            (NoteSide::Left, after)
        } else {
            // Floating notes (`note "text" as N`) are accepted and not drawn.
            if rest.starts_with('"') {
                return Ok(index + 1);
            }
            return Err(ParseError::new(
                span,
                "expected `note left of <state>` or `note right of <state>`",
            ));
        };
        let (target, inline) = match after.split_once(':') {
            Some((target, text)) => (target.trim(), Some(text.trim())),
            None => (after.trim(), None),
        };
        let target = self.reference(target, span, false)?;
        if let Some(text) = inline {
            self.diagram.notes.push(StateNote {
                target,
                side,
                text: text.to_string(),
                span,
            });
            return Ok(index + 1);
        }
        let mut text = Vec::new();
        let mut next = index + 1;
        loop {
            let Some(&(_, line)) = lines.get(next) else {
                return Err(ParseError::new(span, "note is not closed")
                    .with_help("end a multi-line note with `end note`"));
            };
            next += 1;
            if line.trim() == "end note" {
                break;
            }
            text.push(line.trim().to_string());
        }
        self.diagram.notes.push(StateNote {
            target,
            side,
            text: text.join("\n"),
            span,
        });
        Ok(next)
    }
}

fn split_word(line: &str) -> (&str, &str) {
    line.find(char::is_whitespace)
        .map_or((line, ""), |at| (&line[..at], line[at..].trim()))
}

#[cfg(feature = "layout")]
fn plain_run(text: &str, bold: bool) -> Label {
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
/// A state with descriptions: name, divider, description lines.
fn described_box(
    name: &str,
    descriptions: &[String],
    style: &Style,
    metrics: &Metrics<'_>,
) -> ((f64, f64), Vec<Item>) {
    let cells = metrics.is_cells();
    let line_h = metrics.line_height();
    let title = plain_run(name, false);
    let lines: Vec<Label> = descriptions.iter().map(|d| parse_label(d, false)).collect();
    let pad_x = metrics.pick(12.0, 1.0);
    let border = metrics.border;
    let content_w = lines
        .iter()
        .map(|l| metrics.label_size(l).0)
        .fold(metrics.label_size(&title).0, f64::max);
    let width = 2.0f64.mul_add(pad_x + border, content_w).ceil();
    let mut items = Vec::new();
    let mut y = border + metrics.pick(4.0, 0.0);
    items.push(Item::Text(TextItem {
        pos: Point::new(width / 2.0, y + line_h / 2.0),
        anchor: Anchor::Middle,
        label: title,
        role: Role::Node,
        scale: 1.0,
        ..TextItem::default()
    }));
    y += line_h + metrics.pick(4.0, 0.0);
    let divider = y;
    y += metrics.pick(4.0, 1.0);
    for label in lines {
        let (_, h) = metrics.label_size(&label);
        items.push(Item::Text(TextItem {
            pos: Point::new(border + pad_x, y + h / 2.0),
            anchor: Anchor::Start,
            label,
            role: Role::Node,
            scale: 1.0,
            ..TextItem::default()
        }));
        y += h;
    }
    let height = if cells { y + border } else { y + 6.0 };
    let mut all = vec![
        Item::Rect(RectItem {
            rect: Rect::new(0.0, 0.0, width, height),
            radius: metrics.pick(5.0, 1.0),
            role: Role::Node,
            style: style.clone(),
            outline_only: false,
            line: LineKind::Solid,
        }),
        Item::Line(LineItem {
            from: Point::new(0.0, divider),
            to: Point::new(if cells { width - 1.0 } else { width }, divider),
            line: LineKind::Solid,
            role: Role::Node,
            style: style.clone(),
        }),
    ];
    all.extend(items);
    ((width, height), all)
}

#[cfg(feature = "layout")]
/// Convert a state diagram into a graph layout spec.
#[must_use]
#[allow(clippy::too_many_lines)] // One arm per state kind.
pub fn to_graph(diagram: &StateDiagram, config: &Config, metrics: &Metrics<'_>) -> GraphSpec {
    let cells = metrics.is_cells();
    let mut spec = GraphSpec {
        direction: diagram.direction,
        curve: config.curve,
        ..GraphSpec::default()
    };
    // Clusters: composites, then regions.
    let mut cluster_of_state: BTreeMap<usize, usize> = BTreeMap::new();
    for (i, state) in diagram.states.iter().enumerate() {
        if state.kind == StateKind::Composite {
            cluster_of_state.insert(i, spec.clusters.len());
            let style = resolve_style(&diagram.class_defs, &state.classes, &state.style);
            spec.clusters.push(GraphCluster {
                id: state.id.clone(),
                label: Label::plain(state.name.as_deref().unwrap_or(&state.id)),
                parent: None,
                direction: state.direction,
                isolate: true,
                role: Role::Cluster,
                style,
            });
        }
    }
    let mut cluster_of_region: BTreeMap<usize, usize> = BTreeMap::new();
    for (r, region) in diagram.regions.iter().enumerate() {
        cluster_of_region.insert(r, spec.clusters.len());
        let direction = diagram.states[region.state].direction;
        spec.clusters.push(GraphCluster {
            id: format!("{}-region{r}", diagram.states[region.state].id),
            label: Label::default(),
            parent: cluster_of_state.get(&region.state).copied(),
            direction,
            isolate: true,
            role: Role::Cluster,
            style: Style::parse("stroke-dasharray:4 4"),
        });
    }
    let parent_cluster = |parent: Option<Parent>| match parent {
        Some(Parent::State(s)) => cluster_of_state.get(&s).copied(),
        Some(Parent::Region(r)) => cluster_of_region.get(&r).copied(),
        None => None,
    };
    for (i, state) in diagram.states.iter().enumerate() {
        if let Some(&c) = cluster_of_state.get(&i) {
            spec.clusters[c].parent = parent_cluster(state.parent);
        }
    }
    let mut endpoint_of: BTreeMap<usize, Endpoint> = BTreeMap::new();
    for (i, state) in diagram.states.iter().enumerate() {
        if let Some(&c) = cluster_of_state.get(&i) {
            endpoint_of.insert(i, Endpoint::Cluster(c));
            continue;
        }
        let style = resolve_style(&diagram.class_defs, &state.classes, &state.style);
        let name = state.name.clone().unwrap_or_else(|| state.id.clone());
        let mut node = GraphNode {
            id: state.id.clone(),
            role: Role::Node,
            style,
            classes: state.classes.clone(),
            cluster: parent_cluster(state.parent),
            show_label: true,
            ..GraphNode::default()
        };
        match state.kind {
            StateKind::Start => {
                node.shape = NodeShape::SmallCircle;
                node.role = Role::Terminal;
            }
            StateKind::End => {
                node.shape = NodeShape::FramedCircle;
            }
            StateKind::Choice => {
                if cells {
                    node.shape = NodeShape::Text;
                    node.label = Label::plain("◇");
                    node.size = Some((1.0, 1.0));
                } else {
                    node.shape = NodeShape::Diamond;
                    node.size = Some((28.0, 28.0));
                }
            }
            StateKind::Fork | StateKind::Join => {
                node.shape = NodeShape::ForkBar;
                node.role = Role::Terminal;
            }
            StateKind::Normal | StateKind::Composite => {
                if state.descriptions.is_empty() {
                    node.shape = NodeShape::RoundRect;
                    node.label = Label::plain(&name);
                } else {
                    let (size, extra) =
                        described_box(&name, &state.descriptions, &node.style, metrics);
                    node.shape = NodeShape::Text;
                    node.size = Some(size);
                    node.extra = extra;
                    node.show_label = false;
                }
            }
        }
        endpoint_of.insert(i, Endpoint::Node(spec.nodes.len()));
        spec.nodes.push(node);
    }
    for (index, transition) in diagram.transitions.iter().enumerate() {
        let (Some(&from), Some(&to)) = (
            endpoint_of.get(&transition.from),
            endpoint_of.get(&transition.to),
        ) else {
            continue;
        };
        let mut edge = GraphEdge::new(format!("edge{index}"), from, to);
        edge.label = transition.label.as_deref().map(|l| parse_label(l, false));
        spec.edges.push(edge);
    }
    for (index, note) in diagram.notes.iter().enumerate() {
        let Some(&target) = endpoint_of.get(&note.target) else {
            continue;
        };
        let cluster = match target {
            Endpoint::Node(n) => spec.nodes[n].cluster,
            Endpoint::Cluster(c) => spec.clusters[c].parent,
        };
        let note_index = spec.nodes.len();
        spec.nodes.push(GraphNode {
            id: format!("note{index}"),
            shape: NodeShape::Note,
            label: parse_label(&note.text, false),
            role: Role::Note,
            cluster,
            show_label: true,
            ..GraphNode::default()
        });
        // A note on a state sits beside it, on the same rank; one on a composite (or a
        // second note on the same side) is ranked and joined by a dotted edge.
        let side = match note.side {
            NoteSide::Left => BesideSide::Left,
            NoteSide::Right => BesideSide::Right,
        };
        if let Endpoint::Node(state) = target
            && !spec.nodes.iter().any(|n| {
                n.beside
                    == Some(Beside {
                        target: state,
                        side,
                    })
            })
        {
            spec.nodes[note_index].beside = Some(Beside {
                target: state,
                side,
            });
            continue;
        }
        let (from, to) = match note.side {
            NoteSide::Left => (Endpoint::Node(note_index), target),
            NoteSide::Right => (target, Endpoint::Node(note_index)),
        };
        let mut edge = GraphEdge::new(format!("note{index}-edge"), from, to);
        edge.line = LineKind::Dotted;
        edge.end = Marker::None;
        spec.edges.push(edge);
    }
    spec
}

#[cfg(feature = "layout")]
/// Lay out a state diagram.
#[must_use]
pub fn layout(diagram: &StateDiagram, config: &Config, metrics: &Metrics<'_>) -> Scene {
    layout_graph(&to_graph(diagram, config, metrics), metrics)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(diagram: &StateDiagram) -> usize {
    diagram.states.len() + diagram.transitions.len() + diagram.notes.len() + diagram.regions.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn diagram(source: &str) -> StateDiagram {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    #[test]
    fn transitions_descriptions_and_pseudo_states() {
        let d = diagram(
            "stateDiagram-v2\n  [*] --> Still\n  Still --> [*]\n  Still --> Moving : push\n  Moving : A description\n  state \"Long name\" as LN\n  state c <<choice>>\n  state f <<fork>>\n  s1:::hot --> s2",
        );
        assert_eq!(d.state("root_start").unwrap().kind, StateKind::Start);
        assert_eq!(d.state("root_end").unwrap().kind, StateKind::End);
        assert_eq!(d.transitions[2].label.as_deref(), Some("push"));
        assert_eq!(
            d.state("Moving").unwrap().descriptions,
            vec!["A description"]
        );
        assert_eq!(d.state("LN").unwrap().name.as_deref(), Some("Long name"));
        assert_eq!(d.state("c").unwrap().kind, StateKind::Choice);
        assert_eq!(d.state("f").unwrap().kind, StateKind::Fork);
        assert_eq!(d.state("s1").unwrap().classes, vec!["hot"]);
    }

    #[test]
    fn composites_regions_and_notes() {
        let d = diagram(
            "stateDiagram-v2\n  state Active {\n    direction LR\n    [*] --> A\n    A --> [*]\n    --\n    [*] --> B\n  }\n  note right of Active : hello\n  note left of A\n    line one\n    line two\n  end note",
        );
        let active = d.state("Active").unwrap();
        assert_eq!(active.kind, StateKind::Composite);
        assert_eq!(active.direction, Some(Direction::LeftRight));
        assert_eq!(d.regions.len(), 2);
        assert_eq!(d.state("A").unwrap().parent, Some(Parent::Region(0)));
        assert_eq!(d.state("B").unwrap().parent, Some(Parent::Region(1)));
        assert!(d.state("Active-region0_start").is_some());
        assert!(d.state("Active-region1_start").is_some());
        assert_eq!(d.notes[1].text, "line one\nline two");
    }

    #[test]
    fn errors() {
        let bad = |s: &str| parse(&preprocess(s).unwrap()).unwrap_err();
        assert!(
            bad("stateDiagram-v2\n  state X {\n  A --> B\n")
                .message
                .contains("not closed")
        );
        assert!(
            bad("stateDiagram-v2\n  A --> \n")
                .message
                .contains("both sides")
        );
        assert!(
            bad("stateDiagram-v2\n  state X <<weird>>\n")
                .message
                .contains("unknown state type")
        );
        assert!(bad("stateDiagram-v2\n  --\n").message.contains("composite"));
    }
}
