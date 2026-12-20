//! A diagram-neutral semantic model of graph-shaped diagrams.
//!
//! [`Graph`] is what a consumer renders when it wants to draw a Mermaid graph its own way (a
//! pannable plane, a tree view, an outline, a layout engine of its own) instead of using this
//! crate's layout and renderers. It holds no coordinates: nodes with stable ids, rich-text
//! labels, a semantic [`Shape`], a [`NodeKind`], classes, resolved style, links and typed
//! [`NodeData`]; edges with endpoints (optionally through a [`Port`]), arrowheads on both
//! ends, a line kind, labels, a weight and a length hint; and nested [`Group`]s of any depth
//! with their own direction.
//!
//! Build one with [`crate::ParsedDiagram::graph`], or with `From` on a typed AST:
//!
//! ```
//! let parsed = bmux_mermaid::parse("flowchart LR\n  a[Start] --> b{Ok?}").unwrap();
//! let graph = parsed.graph().unwrap();
//! assert_eq!(graph.nodes.len(), 2);
//! assert_eq!(graph.edges[0].from.target, bmux_mermaid::graph::Target::Node(0));
//! ```
//!
//! Sequence, gantt, timeline, journey, pie, quadrant, XY, packet, radar and treemap diagrams are not
//! graphs; they keep their typed models in [`crate::diagrams`].

use std::collections::BTreeMap;

use crate::config::CurveStyle;
use crate::diagrams::{
    architecture, block, c4, class, common::resolve_style, er, flowchart, gitgraph, kanban,
    mindmap, requirement, sankey, state,
};
use crate::source::{Accessibility, DiagramKind};
use crate::style::Style;
use crate::text::Label;

pub use crate::model::{Direction, LineKind, Marker as Arrowhead, NodeShape as Shape};

/// A graph-shaped diagram, without coordinates.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Graph {
    /// The diagram type it came from.
    pub kind: Option<DiagramKind>,
    /// Rank direction of the whole graph.
    pub direction: Direction,
    /// Nodes, in source order.
    pub nodes: Vec<Node>,
    /// Edges, in source order.
    pub edges: Vec<Edge>,
    /// Groups (subgraphs, namespaces, composite states, boundaries, ...), parents before
    /// children.
    pub groups: Vec<Group>,
    /// Title, from front matter or the diagram.
    pub title: Option<String>,
    /// Accessibility title and description.
    pub accessibility: Accessibility,
    /// Edge interpolation the diagram asks for.
    pub curve: CurveStyle,
}

/// What a node stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[non_exhaustive]
pub enum NodeKind {
    /// A plain node (flowchart, block).
    #[default]
    Node,
    /// A free-standing or attached note.
    Note,
    /// A UML class.
    Class,
    /// A state.
    State,
    /// A start pseudo-state (`[*]` as a source).
    Start,
    /// An end pseudo-state (`[*]` as a target).
    End,
    /// A `<<choice>>` pseudo-state.
    Choice,
    /// A `<<fork>>` bar.
    Fork,
    /// A `<<join>>` bar.
    Join,
    /// An ER entity.
    Entity,
    /// A requirement (any requirement type).
    Requirement,
    /// A requirement diagram element.
    Element,
    /// A C4 person.
    Person,
    /// A C4 software system.
    System,
    /// A C4 container.
    Container,
    /// A C4 component.
    Component,
    /// An architecture service.
    Service,
    /// An architecture junction.
    Junction,
    /// A mindmap topic.
    Topic,
    /// A git commit.
    Commit,
    /// A kanban card.
    Card,
    /// A sankey flow node.
    Flow,
    /// Empty space in a block diagram.
    Space,
}

/// A link attached to a node by `click` / `link` / `$link`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Link {
    /// Target URL (validated by the parser: http(s), mailto, relative or a fragment).
    pub href: Option<String>,
    /// Tooltip.
    pub tooltip: Option<String>,
}

impl Link {
    fn from_parts(href: Option<&String>, tooltip: Option<&String>) -> Option<Self> {
        (href.is_some() || tooltip.is_some()).then(|| Self {
            href: href.cloned(),
            tooltip: tooltip.cloned(),
        })
    }
}

/// A UML class member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassMember {
    /// Display text (visibility and classifier removed, generics as `<T>`).
    pub text: String,
    /// Method (`()` present) or attribute.
    pub method: bool,
    /// `+`, `-`, `#` or `~`.
    pub visibility: Option<char>,
    /// `$` (static).
    pub is_static: bool,
    /// `*` (abstract).
    pub is_abstract: bool,
}

/// An ER attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityAttribute {
    /// Type.
    pub kind: String,
    /// Name.
    pub name: String,
    /// `PK`, `FK`, `UK`.
    pub keys: Vec<String>,
    /// Comment.
    pub comment: Option<String>,
}

/// Diagram-specific node data, typed.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub enum NodeData {
    /// Nothing beyond the common fields.
    #[default]
    None,
    /// A UML class.
    Class {
        /// `<<interface>>` and similar annotations.
        annotations: Vec<String>,
        /// Generic parameter (`<T>`).
        generic: Option<String>,
        /// Attributes and methods in order.
        members: Vec<ClassMember>,
    },
    /// A state with description lines.
    State {
        /// Description lines (`S : text`).
        descriptions: Vec<String>,
    },
    /// A note attached to a node.
    Note {
        /// Index of the node it annotates.
        target: Option<usize>,
        /// Placement relative to the target (`left` / `right` / `over`), when given.
        side: Option<String>,
    },
    /// An ER entity.
    Entity {
        /// Attribute rows.
        attributes: Vec<EntityAttribute>,
    },
    /// A mindmap topic.
    Topic {
        /// `::icon(...)` value.
        icon: Option<String>,
        /// Depth from the root (0).
        depth: usize,
    },
    /// A git commit.
    Commit {
        /// Branch name.
        branch: String,
        /// Tag.
        tag: Option<String>,
        /// `NORMAL`, `REVERSE` or `HIGHLIGHT`.
        commit_type: String,
        /// Merge source branch, for merge commits.
        merged: Option<String>,
        /// Cherry-picked commit id.
        cherry_picked: Option<String>,
    },
    /// Ordered key / value fields (requirement fields, C4 technology and description,
    /// kanban card metadata, service icons, ...).
    Fields(Vec<(String, String)>),
}

/// A node.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Node {
    /// Stable id from the source (unique within the graph).
    pub id: String,
    /// Rich-text label.
    pub label: Label,
    /// Semantic outline.
    pub shape: Shape,
    /// What the node stands for.
    pub kind: NodeKind,
    /// `classDef` names applied to it.
    pub classes: Vec<String>,
    /// Resolved style: `classDef default`, its classes, then inline `style`.
    pub style: Style,
    /// `click` / `link`.
    pub link: Option<Link>,
    /// Innermost group, as an index into [`Graph::groups`].
    pub group: Option<usize>,
    /// Diagram-specific data.
    pub data: NodeData,
}

/// What an edge end attaches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Target {
    /// A node, by index into [`Graph::nodes`].
    Node(usize),
    /// A group's box, by index into [`Graph::groups`].
    Group(usize),
}

/// A side of a node an edge attaches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Port {
    /// Top side.
    Top,
    /// Bottom side.
    Bottom,
    /// Left side.
    Left,
    /// Right side.
    Right,
}

/// One end of an edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    /// What it attaches to.
    pub target: Target,
    /// The side, when the diagram names one (architecture `a:R`).
    pub port: Option<Port>,
}

impl Endpoint {
    /// An endpoint on a node, with no port.
    #[must_use]
    pub const fn node(index: usize) -> Self {
        Self {
            target: Target::Node(index),
            port: None,
        }
    }

    /// An endpoint on a group's box, with no port.
    #[must_use]
    pub const fn group(index: usize) -> Self {
        Self {
            target: Target::Group(index),
            port: None,
        }
    }
}

/// An edge.
#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    /// Stable id (the user's `e1@` id, or one derived from the endpoints).
    pub id: String,
    /// Source.
    pub from: Endpoint,
    /// Target.
    pub to: Endpoint,
    /// Arrowhead at the source.
    pub start: Arrowhead,
    /// Arrowhead at the target.
    pub end: Arrowhead,
    /// Line kind.
    pub line: LineKind,
    /// Middle label.
    pub label: Option<Label>,
    /// Label near the source (class / ER cardinality).
    pub start_label: Option<Label>,
    /// Label near the target.
    pub end_label: Option<Label>,
    /// Flow weight (sankey values); `None` when the diagram has none.
    pub weight: Option<f64>,
    /// Minimum rank distance (flowchart `--->` is 2).
    pub length: usize,
    /// Resolved style (`linkStyle`).
    pub style: Style,
    /// Interpolation override.
    pub curve: Option<CurveStyle>,
    /// `e1@{ animate: true }`.
    pub animated: bool,
}

impl Edge {
    /// A plain solid edge with no arrowheads.
    #[must_use]
    pub fn new(id: impl Into<String>, from: Endpoint, to: Endpoint) -> Self {
        Self {
            id: id.into(),
            from,
            to,
            start: Arrowhead::None,
            end: Arrowhead::None,
            line: LineKind::Solid,
            label: None,
            start_label: None,
            end_label: None,
            weight: None,
            length: 1,
            style: Style::default(),
            curve: None,
            animated: false,
        }
    }
}

/// What a group stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[non_exhaustive]
pub enum GroupKind {
    /// A flowchart subgraph.
    #[default]
    Subgraph,
    /// A class diagram namespace.
    Namespace,
    /// A composite state.
    Composite,
    /// A concurrent region of a composite state.
    Region,
    /// A C4 boundary or deployment node.
    Boundary,
    /// An architecture group.
    Group,
    /// A block diagram composite block.
    Block,
    /// A kanban column.
    Column,
    /// A git branch.
    Branch,
}

/// A group of nodes (and groups).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Group {
    /// Stable id.
    pub id: String,
    /// Title.
    pub label: Label,
    /// What it stands for.
    pub kind: GroupKind,
    /// Enclosing group.
    pub parent: Option<usize>,
    /// Its own direction, when the diagram sets one.
    pub direction: Option<Direction>,
    /// `classDef` names.
    pub classes: Vec<String>,
    /// Resolved style.
    pub style: Style,
}

impl Graph {
    /// Index of the node with this id.
    #[must_use]
    pub fn node_index(&self, id: &str) -> Option<usize> {
        self.nodes.iter().position(|node| node.id == id)
    }

    /// Index of the group with this id.
    #[must_use]
    pub fn group_index(&self, id: &str) -> Option<usize> {
        self.groups.iter().position(|group| group.id == id)
    }

    /// Groups from the outermost to `group` itself.
    #[must_use]
    pub fn group_path(&self, group: usize) -> Vec<usize> {
        let mut path = Vec::new();
        let mut current = Some(group);
        while let Some(index) = current {
            if index >= self.groups.len() || path.contains(&index) {
                break;
            }
            path.push(index);
            current = self.groups[index].parent;
        }
        path.reverse();
        path
    }

    /// Direct children of `group` (`None` for top level): (groups, nodes).
    #[must_use]
    pub fn children(&self, group: Option<usize>) -> (Vec<usize>, Vec<usize>) {
        let groups = (0..self.groups.len())
            .filter(|&g| self.groups[g].parent == group)
            .collect();
        let nodes = (0..self.nodes.len())
            .filter(|&n| self.nodes[n].group == group)
            .collect();
        (groups, nodes)
    }

    /// `id`, or `id-2`, `id-3`, ... when a node already has it.
    fn unique_id(&self, id: String) -> String {
        if self.node_index(&id).is_none() {
            return id;
        }
        (2..=self.nodes.len() + 2)
            .map(|n| format!("{id}-{n}"))
            .find(|candidate| self.node_index(candidate).is_none())
            .unwrap_or(id)
    }

    fn push_node(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }
}

impl From<&flowchart::Flowchart> for Graph {
    fn from(chart: &flowchart::Flowchart) -> Self {
        let mut graph = Self {
            kind: Some(DiagramKind::Flowchart),
            direction: chart.direction,
            ..Self::default()
        };
        for sub in &chart.subgraphs {
            graph.groups.push(Group {
                id: sub.id.clone(),
                label: sub.title.clone(),
                kind: GroupKind::Subgraph,
                parent: sub.parent,
                direction: sub.direction,
                ..Group::default()
            });
        }
        for node in &chart.nodes {
            graph.push_node(Node {
                id: node.id.clone(),
                label: node.label.clone(),
                shape: node.shape,
                kind: NodeKind::Node,
                classes: node.classes.clone(),
                style: resolve_style(&chart.class_defs, &node.classes, &node.style),
                link: Link::from_parts(node.link.as_ref(), node.tooltip.as_ref()),
                group: chart
                    .subgraphs
                    .iter()
                    .position(|s| s.nodes.contains(&node.id)),
                data: NodeData::None,
            });
        }
        let endpoint = |graph: &Self, id: &str| {
            graph
                .node_index(id)
                .map(Endpoint::node)
                .or_else(|| graph.group_index(id).map(Endpoint::group))
        };
        let mut counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for edge in &chart.edges {
            let (Some(from), Some(to)) = (endpoint(&graph, &edge.from), endpoint(&graph, &edge.to))
            else {
                continue;
            };
            let count = counts.entry((&edge.from, &edge.to)).or_insert(0);
            let id = edge
                .id
                .clone()
                .unwrap_or_else(|| format!("L_{}_{}_{}", edge.from, edge.to, count));
            *count += 1;
            let mut style = chart.default_link_style.clone();
            style.extend(&edge.style);
            graph.edges.push(Edge {
                start: edge.start,
                end: edge.end,
                line: edge.line,
                label: edge.label.clone(),
                length: edge.length,
                style,
                curve: edge.curve.or(chart.default_curve),
                animated: edge.animate,
                ..Edge::new(id, from, to)
            });
        }
        graph
    }
}

impl From<&class::ClassDiagram> for Graph {
    fn from(diagram: &class::ClassDiagram) -> Self {
        let mut graph = Self {
            kind: Some(DiagramKind::Class),
            direction: diagram.direction,
            ..Self::default()
        };
        for (index, namespace) in diagram.namespaces.iter().enumerate() {
            graph.groups.push(Group {
                id: format!("namespace{index}"),
                label: Label::plain(&namespace.name),
                kind: GroupKind::Namespace,
                parent: namespace.parent,
                ..Group::default()
            });
        }
        for class in &diagram.classes {
            let members = class
                .members
                .iter()
                .map(|member| ClassMember {
                    text: member.text.clone(),
                    method: member.kind == class::MemberKind::Method,
                    visibility: member.visibility,
                    is_static: member.classifier == class::Classifier::Static,
                    is_abstract: member.classifier == class::Classifier::Abstract,
                })
                .collect();
            let name = class.label.as_deref().unwrap_or(&class.id);
            graph.push_node(Node {
                id: class.id.clone(),
                label: Label::plain(name),
                shape: Shape::Rect,
                kind: NodeKind::Class,
                classes: class.classes.clone(),
                style: resolve_style(&diagram.class_defs, &class.classes, &class.style),
                link: Link::from_parts(class.link.as_ref(), class.tooltip.as_ref()),
                group: class.namespace,
                data: NodeData::Class {
                    annotations: class.annotations.clone(),
                    generic: class.generic.clone(),
                    members,
                },
            });
        }
        for (index, relation) in diagram.relations.iter().enumerate() {
            let (Some(from), Some(to)) = (
                graph.node_index(&relation.from),
                graph.node_index(&relation.to),
            ) else {
                continue;
            };
            graph.edges.push(Edge {
                start: relation.start.marker(),
                end: relation.end.marker(),
                line: if relation.dotted {
                    LineKind::Dotted
                } else {
                    LineKind::Solid
                },
                label: relation.label.as_deref().map(Label::plain),
                start_label: relation.from_cardinality.as_deref().map(Label::plain),
                end_label: relation.to_cardinality.as_deref().map(Label::plain),
                ..Edge::new(
                    format!("id_{}_{}_{index}", relation.from, relation.to),
                    Endpoint::node(from),
                    Endpoint::node(to),
                )
            });
        }
        for (index, note) in diagram.notes.iter().enumerate() {
            let target = note.target.as_deref().and_then(|t| graph.node_index(t));
            let note_index = graph.push_node(Node {
                id: format!("note{index}"),
                label: crate::text::parse_label(&note.text, false),
                shape: Shape::Note,
                kind: NodeKind::Note,
                group: target.and_then(|t| graph.nodes[t].group),
                data: NodeData::Note { target, side: None },
                ..Node::default()
            });
            if let Some(target) = target {
                graph.edges.push(Edge {
                    line: LineKind::Dotted,
                    ..Edge::new(
                        format!("note{index}-edge"),
                        Endpoint::node(note_index),
                        Endpoint::node(target),
                    )
                });
            }
        }
        graph
    }
}

impl From<&state::StateDiagram> for Graph {
    #[allow(clippy::too_many_lines)] // Composites, regions, states, transitions and notes in turn.
    fn from(diagram: &state::StateDiagram) -> Self {
        use state::{NoteSide, Parent, StateKind};
        let mut graph = Self {
            kind: Some(DiagramKind::State),
            direction: diagram.direction,
            ..Self::default()
        };
        // Composite states become groups; regions become groups inside them.
        let mut group_of_state: BTreeMap<usize, usize> = BTreeMap::new();
        for (i, state) in diagram.states.iter().enumerate() {
            if state.kind == StateKind::Composite {
                group_of_state.insert(i, graph.groups.len());
                graph.groups.push(Group {
                    id: state.id.clone(),
                    label: Label::plain(state.name.as_deref().unwrap_or(&state.id)),
                    kind: GroupKind::Composite,
                    direction: state.direction,
                    classes: state.classes.clone(),
                    style: resolve_style(&diagram.class_defs, &state.classes, &state.style),
                    ..Group::default()
                });
            }
        }
        let mut group_of_region: BTreeMap<usize, usize> = BTreeMap::new();
        for (r, region) in diagram.regions.iter().enumerate() {
            group_of_region.insert(r, graph.groups.len());
            graph.groups.push(Group {
                id: format!("{}-region{r}", diagram.states[region.state].id),
                kind: GroupKind::Region,
                parent: group_of_state.get(&region.state).copied(),
                direction: diagram.states[region.state].direction,
                ..Group::default()
            });
        }
        let parent_group = |parent: Option<Parent>| match parent {
            Some(Parent::State(s)) => group_of_state.get(&s).copied(),
            Some(Parent::Region(r)) => group_of_region.get(&r).copied(),
            None => None,
        };
        for (i, state) in diagram.states.iter().enumerate() {
            if let Some(&g) = group_of_state.get(&i) {
                graph.groups[g].parent = parent_group(state.parent);
            }
        }
        let mut endpoint_of: BTreeMap<usize, Endpoint> = BTreeMap::new();
        for (i, state) in diagram.states.iter().enumerate() {
            if let Some(&g) = group_of_state.get(&i) {
                endpoint_of.insert(i, Endpoint::group(g));
                continue;
            }
            let (kind, shape) = match state.kind {
                StateKind::Start => (NodeKind::Start, Shape::FilledCircle),
                StateKind::End => (NodeKind::End, Shape::FramedCircle),
                StateKind::Choice => (NodeKind::Choice, Shape::Diamond),
                StateKind::Fork => (NodeKind::Fork, Shape::ForkBar),
                StateKind::Join => (NodeKind::Join, Shape::ForkBar),
                StateKind::Normal | StateKind::Composite => (NodeKind::State, Shape::RoundRect),
            };
            let label = match state.kind {
                StateKind::Normal | StateKind::Composite => {
                    Label::plain(state.name.as_deref().unwrap_or(&state.id))
                }
                _ => Label::default(),
            };
            let index = graph.push_node(Node {
                id: state.id.clone(),
                label,
                shape,
                kind,
                classes: state.classes.clone(),
                style: resolve_style(&diagram.class_defs, &state.classes, &state.style),
                group: parent_group(state.parent),
                data: if state.descriptions.is_empty() {
                    NodeData::None
                } else {
                    NodeData::State {
                        descriptions: state.descriptions.clone(),
                    }
                },
                ..Node::default()
            });
            endpoint_of.insert(i, Endpoint::node(index));
        }
        for (index, transition) in diagram.transitions.iter().enumerate() {
            let (Some(&from), Some(&to)) = (
                endpoint_of.get(&transition.from),
                endpoint_of.get(&transition.to),
            ) else {
                continue;
            };
            graph.edges.push(Edge {
                end: Arrowhead::Arrow,
                label: transition.label.as_deref().map(Label::plain),
                ..Edge::new(format!("edge{index}"), from, to)
            });
        }
        for (index, note) in diagram.notes.iter().enumerate() {
            let Some(&target) = endpoint_of.get(&note.target) else {
                continue;
            };
            let (target_node, group) = match target.target {
                Target::Node(n) => (Some(n), graph.nodes[n].group),
                Target::Group(g) => (None, graph.groups[g].parent),
            };
            let side = match note.side {
                NoteSide::Left => "left",
                NoteSide::Right => "right",
            };
            let note_index = graph.push_node(Node {
                id: format!("note{index}"),
                label: crate::text::parse_label(&note.text, false),
                shape: Shape::Note,
                kind: NodeKind::Note,
                group,
                data: NodeData::Note {
                    target: target_node,
                    side: Some(side.to_owned()),
                },
                ..Node::default()
            });
            graph.edges.push(Edge {
                line: LineKind::Dotted,
                ..Edge::new(
                    format!("note{index}-edge"),
                    Endpoint::node(note_index),
                    target,
                )
            });
        }
        graph
    }
}

impl From<&er::ErDiagram> for Graph {
    fn from(diagram: &er::ErDiagram) -> Self {
        let mut graph = Self {
            kind: Some(DiagramKind::Er),
            direction: diagram.direction,
            ..Self::default()
        };
        for entity in &diagram.entities {
            graph.push_node(Node {
                id: entity.id.clone(),
                label: Label::plain(entity.alias.as_deref().unwrap_or(&entity.id)),
                shape: Shape::Rect,
                kind: NodeKind::Entity,
                classes: entity.classes.clone(),
                style: resolve_style(&diagram.class_defs, &entity.classes, &entity.style),
                data: NodeData::Entity {
                    attributes: entity
                        .attributes
                        .iter()
                        .map(|a| EntityAttribute {
                            kind: a.kind.clone(),
                            name: a.name.clone(),
                            keys: a.keys.clone(),
                            comment: a.comment.clone(),
                        })
                        .collect(),
                },
                ..Node::default()
            });
        }
        for (index, relationship) in diagram.relationships.iter().enumerate() {
            let (Some(from), Some(to)) = (
                graph.node_index(&relationship.from),
                graph.node_index(&relationship.to),
            ) else {
                continue;
            };
            graph.edges.push(Edge {
                start: relationship.from_cardinality.marker(),
                end: relationship.to_cardinality.marker(),
                line: if relationship.identifying {
                    LineKind::Solid
                } else {
                    LineKind::Dotted
                },
                label: (!relationship.label.is_empty()).then(|| Label::plain(&relationship.label)),
                ..Edge::new(
                    format!("rel{index}"),
                    Endpoint::node(from),
                    Endpoint::node(to),
                )
            });
        }
        graph
    }
}

impl From<&mindmap::Mindmap> for Graph {
    fn from(map: &mindmap::Mindmap) -> Self {
        fn visit(
            graph: &mut Graph,
            node: &mindmap::MindmapNode,
            parent: Option<usize>,
            depth: usize,
        ) {
            let index = graph.nodes.len();
            graph.nodes.push(Node {
                id: node.id.clone().unwrap_or_else(|| format!("topic{index}")),
                label: node.label.clone(),
                shape: node.shape,
                kind: NodeKind::Topic,
                classes: node.classes.clone(),
                data: NodeData::Topic {
                    icon: node.icon.clone(),
                    depth,
                },
                ..Node::default()
            });
            if let Some(parent) = parent {
                graph.edges.push(Edge::new(
                    format!("edge-{parent}-{index}"),
                    Endpoint::node(parent),
                    Endpoint::node(index),
                ));
            }
            for child in &node.children {
                visit(graph, child, Some(index), depth + 1);
            }
        }
        let mut graph = Self {
            kind: Some(DiagramKind::Mindmap),
            direction: Direction::LeftRight,
            ..Self::default()
        };
        visit(&mut graph, &map.root, None, 0);
        graph
    }
}

impl From<&gitgraph::GitGraph> for Graph {
    fn from(git: &gitgraph::GitGraph) -> Self {
        use gitgraph::{CommitKind, CommitType, GitOrientation};
        let mut graph = Self {
            kind: Some(DiagramKind::GitGraph),
            direction: match git.orientation {
                GitOrientation::LeftRight => Direction::LeftRight,
                GitOrientation::TopBottom => Direction::TopBottom,
                GitOrientation::BottomTop => Direction::BottomTop,
            },
            ..Self::default()
        };
        for branch in &git.branches {
            graph.groups.push(Group {
                id: branch.name.clone(),
                label: Label::plain(&branch.name),
                kind: GroupKind::Branch,
                ..Group::default()
            });
        }
        for commit in &git.commits {
            let (merged, cherry_picked) = match &commit.kind {
                CommitKind::Commit => (None, None),
                CommitKind::Merge { branch } => (Some(branch.clone()), None),
                CommitKind::CherryPick { source } => (None, Some(source.clone())),
            };
            graph.push_node(Node {
                id: commit.id.clone(),
                label: Label::plain(&commit.id),
                shape: Shape::Circle,
                kind: NodeKind::Commit,
                group: graph.group_index(&commit.branch),
                data: NodeData::Commit {
                    branch: commit.branch.clone(),
                    tag: commit.tag.clone(),
                    commit_type: match commit.kind_type {
                        CommitType::Normal => "NORMAL",
                        CommitType::Reverse => "REVERSE",
                        CommitType::Highlight => "HIGHLIGHT",
                    }
                    .to_owned(),
                    merged,
                    cherry_picked,
                },
                ..Node::default()
            });
        }
        for (child, commit) in git.commits.iter().enumerate() {
            for parent in &commit.parents {
                if let Some(parent_index) = graph.node_index(parent) {
                    graph.edges.push(Edge {
                        end: Arrowhead::Arrow,
                        ..Edge::new(
                            format!("{parent}->{}", commit.id),
                            Endpoint::node(parent_index),
                            Endpoint::node(child),
                        )
                    });
                }
            }
        }
        graph
    }
}

impl From<&requirement::RequirementDiagram> for Graph {
    fn from(diagram: &requirement::RequirementDiagram) -> Self {
        use requirement::{Block, RelationKind};
        let mut graph = Self {
            kind: Some(DiagramKind::Requirement),
            direction: diagram.direction,
            ..Self::default()
        };
        for block in &diagram.order {
            let node = match *block {
                Block::Requirement(i) => {
                    let r = &diagram.requirements[i];
                    let mut fields = vec![("kind".to_owned(), r.kind.display().to_owned())];
                    fields.extend(r.id.clone().map(|v| ("id".to_owned(), v)));
                    fields.extend(r.text.clone().map(|v| ("text".to_owned(), v)));
                    fields.extend(r.risk.map(|v| ("risk".to_owned(), v.display().to_owned())));
                    fields.extend(
                        r.verify_method
                            .map(|v| ("verifymethod".to_owned(), v.display().to_owned())),
                    );
                    Node {
                        id: r.name.clone(),
                        label: r.label.clone(),
                        shape: Shape::Rect,
                        kind: NodeKind::Requirement,
                        classes: r.classes.clone(),
                        style: resolve_style(&diagram.class_defs, &r.classes, &r.style),
                        data: NodeData::Fields(fields),
                        ..Node::default()
                    }
                }
                Block::Element(i) => {
                    let e = &diagram.elements[i];
                    let mut fields = Vec::new();
                    fields.extend(e.kind.clone().map(|v| ("type".to_owned(), v)));
                    fields.extend(e.doc_ref.clone().map(|v| ("docref".to_owned(), v)));
                    Node {
                        id: e.name.clone(),
                        label: e.label.clone(),
                        shape: Shape::Rect,
                        kind: NodeKind::Element,
                        classes: e.classes.clone(),
                        style: resolve_style(&diagram.class_defs, &e.classes, &e.style),
                        data: NodeData::Fields(fields),
                        ..Node::default()
                    }
                }
            };
            graph.push_node(node);
        }
        for (index, rel) in diagram.relationships.iter().enumerate() {
            let (Some(from), Some(to)) =
                (graph.node_index(&rel.source), graph.node_index(&rel.target))
            else {
                continue;
            };
            let contains = rel.kind == RelationKind::Contains;
            graph.edges.push(Edge {
                start: if contains {
                    Arrowhead::Circle
                } else {
                    Arrowhead::None
                },
                end: if contains {
                    Arrowhead::None
                } else {
                    Arrowhead::Arrow
                },
                line: if contains {
                    LineKind::Solid
                } else {
                    LineKind::Dotted
                },
                label: Some(Label::plain(&format!("<<{}>>", rel.kind.keyword()))),
                ..Edge::new(
                    format!("rel{index}"),
                    Endpoint::node(from),
                    Endpoint::node(to),
                )
            });
        }
        graph
    }
}

impl From<&c4::C4Diagram> for Graph {
    #[allow(clippy::too_many_lines)] // Boundaries, elements with their palette, then relations.
    fn from(diagram: &c4::C4Diagram) -> Self {
        use c4::{ElementKind, RelDirection};
        let mut graph = Self {
            kind: Some(DiagramKind::C4),
            direction: Direction::TopBottom,
            title: diagram.title.clone(),
            ..Self::default()
        };
        for boundary in &diagram.boundaries {
            graph.groups.push(Group {
                id: boundary.alias.clone(),
                label: Label::plain(&boundary.label),
                kind: GroupKind::Boundary,
                parent: boundary.parent,
                ..Group::default()
            });
        }
        for element in &diagram.elements {
            let (kind, shape) = match element.kind {
                ElementKind::Person => (NodeKind::Person, Shape::RoundRect),
                ElementKind::System => (NodeKind::System, Shape::Rect),
                ElementKind::SystemDb => (NodeKind::System, Shape::Cylinder),
                ElementKind::SystemQueue => (NodeKind::System, Shape::HorizontalCylinder),
                ElementKind::Container => (NodeKind::Container, Shape::Rect),
                ElementKind::ContainerDb => (NodeKind::Container, Shape::Cylinder),
                ElementKind::ContainerQueue => (NodeKind::Container, Shape::HorizontalCylinder),
                ElementKind::Component => (NodeKind::Component, Shape::Rect),
                ElementKind::ComponentDb => (NodeKind::Component, Shape::Cylinder),
                ElementKind::ComponentQueue => (NodeKind::Component, Shape::HorizontalCylinder),
            };
            let mut fields = vec![(
                "stereotype".to_owned(),
                element.kind.stereotype(element.external).to_owned(),
            )];
            fields.extend(
                element
                    .technology
                    .clone()
                    .map(|v| ("technology".to_owned(), v)),
            );
            fields.extend(
                element
                    .description
                    .clone()
                    .map(|v| ("description".to_owned(), v)),
            );
            fields.extend(element.tags.clone().map(|v| ("tags".to_owned(), v)));
            let mut style = Style::default();
            for (key, value) in [
                ("fill", &element.style.background),
                ("stroke", &element.style.border),
                ("color", &element.style.font_color),
            ] {
                if let Some(value) = value {
                    style.extend(&Style::parse(&format!("{key}:{value}")));
                }
            }
            graph.push_node(Node {
                id: element.alias.clone(),
                label: Label::plain(&element.label),
                shape,
                kind,
                style,
                link: Link::from_parts(element.link.as_ref(), None),
                group: element.boundary,
                data: NodeData::Fields(fields),
                ..Node::default()
            });
        }
        let endpoint = |graph: &Self, id: &str| {
            graph
                .node_index(id)
                .map(Endpoint::node)
                .or_else(|| graph.group_index(id).map(Endpoint::group))
        };
        for (index, rel) in diagram.relations.iter().enumerate() {
            let (Some(mut from), Some(mut to)) =
                (endpoint(&graph, &rel.from), endpoint(&graph, &rel.to))
            else {
                continue;
            };
            let port = |direction: RelDirection| match direction {
                RelDirection::Up => Some((Port::Top, Port::Bottom)),
                RelDirection::Down => Some((Port::Bottom, Port::Top)),
                RelDirection::Left => Some((Port::Left, Port::Right)),
                RelDirection::Right => Some((Port::Right, Port::Left)),
                RelDirection::Default | RelDirection::Back => None,
            };
            if let Some((a, b)) = port(rel.direction) {
                from.port = Some(a);
                to.port = Some(b);
            }
            let mut text = rel.label.clone();
            if let Some(index) = &rel.index {
                text = format!("{index}: {text}");
            }
            if let Some(technology) = &rel.technology {
                text = format!("{text}\n[{technology}]");
            }
            graph.edges.push(Edge {
                start: if rel.bidirectional {
                    Arrowhead::Arrow
                } else {
                    Arrowhead::None
                },
                end: Arrowhead::Arrow,
                label: (!text.is_empty()).then(|| crate::text::parse_label(&text, false)),
                ..Edge::new(format!("rel{index}"), from, to)
            });
        }
        graph
    }
}

impl From<&architecture::Architecture> for Graph {
    fn from(diagram: &architecture::Architecture) -> Self {
        use architecture::{ArchNodeKind, Side};
        let mut graph = Self {
            kind: Some(DiagramKind::Architecture),
            direction: Direction::LeftRight,
            title: diagram.title.clone(),
            ..Self::default()
        };
        for group in &diagram.groups {
            graph.groups.push(Group {
                id: group.id.clone(),
                label: group
                    .title
                    .clone()
                    .unwrap_or_else(|| Label::plain(&group.id)),
                kind: GroupKind::Group,
                ..Group::default()
            });
        }
        for (index, group) in diagram.groups.iter().enumerate() {
            graph.groups[index].parent = group.parent.as_deref().and_then(|p| graph.group_index(p));
        }
        for node in &diagram.nodes {
            let group = node.group.as_deref().and_then(|g| graph.group_index(g));
            let (kind, shape, label, fields) = match &node.kind {
                ArchNodeKind::Service { icon, title } => (
                    NodeKind::Service,
                    Shape::Rect,
                    title.clone().unwrap_or_else(|| Label::plain(&node.id)),
                    icon.iter()
                        .map(|i| ("icon".to_owned(), i.clone()))
                        .collect(),
                ),
                ArchNodeKind::Junction => (
                    NodeKind::Junction,
                    Shape::FilledCircle,
                    Label::default(),
                    Vec::new(),
                ),
            };
            graph.push_node(Node {
                id: node.id.clone(),
                label,
                shape,
                kind,
                group,
                data: if fields.is_empty() {
                    NodeData::None
                } else {
                    NodeData::Fields(fields)
                },
                ..Node::default()
            });
        }
        let port = |side: Side| match side {
            Side::Left => Port::Left,
            Side::Right => Port::Right,
            Side::Top => Port::Top,
            Side::Bottom => Port::Bottom,
        };
        let endpoint = |graph: &Self, end: &architecture::ArchEndpoint| {
            let node = graph.node_index(&end.id)?;
            let target = if end.group {
                graph.nodes[node]
                    .group
                    .map_or(Target::Node(node), Target::Group)
            } else {
                Target::Node(node)
            };
            Some(Endpoint {
                target,
                port: Some(port(end.side)),
            })
        };
        for (index, edge) in diagram.edges.iter().enumerate() {
            let (Some(from), Some(to)) = (endpoint(&graph, &edge.from), endpoint(&graph, &edge.to))
            else {
                continue;
            };
            let head = |on: bool| {
                if on {
                    Arrowhead::Arrow
                } else {
                    Arrowhead::None
                }
            };
            graph.edges.push(Edge {
                start: head(edge.arrow_start),
                end: head(edge.arrow_end),
                label: edge.label.clone(),
                ..Edge::new(format!("edge{index}"), from, to)
            });
        }
        graph
    }
}

impl From<&block::BlockDiagram> for Graph {
    fn from(diagram: &block::BlockDiagram) -> Self {
        use block::{Block, BlockKind};
        fn visit(
            graph: &mut Graph,
            diagram: &block::BlockDiagram,
            blocks: &[Block],
            parent: Option<usize>,
        ) {
            for block in blocks {
                let style = resolve_style(&diagram.class_defs, &block.classes, &block.style);
                match &block.kind {
                    BlockKind::Group {
                        label, children, ..
                    } => {
                        let index = graph.groups.len();
                        graph.groups.push(Group {
                            id: block.id.clone(),
                            label: label.clone().unwrap_or_default(),
                            kind: GroupKind::Block,
                            parent,
                            classes: block.classes.clone(),
                            style,
                            ..Group::default()
                        });
                        visit(graph, diagram, children, Some(index));
                    }
                    BlockKind::Node { shape, label } => {
                        graph.push_node(Node {
                            id: block.id.clone(),
                            label: label.clone(),
                            shape: *shape,
                            classes: block.classes.clone(),
                            style,
                            group: parent,
                            ..Node::default()
                        });
                    }
                    BlockKind::Arrow { label, direction } => {
                        graph.push_node(Node {
                            id: block.id.clone(),
                            label: label.clone(),
                            shape: Shape::Rect,
                            classes: block.classes.clone(),
                            style,
                            group: parent,
                            data: NodeData::Fields(vec![(
                                "arrow".to_owned(),
                                format!("{direction:?}").to_ascii_lowercase(),
                            )]),
                            ..Node::default()
                        });
                    }
                    BlockKind::Space => {
                        graph.push_node(Node {
                            id: block.id.clone(),
                            kind: NodeKind::Space,
                            group: parent,
                            ..Node::default()
                        });
                    }
                }
            }
        }
        let mut graph = Self {
            kind: Some(DiagramKind::Block),
            direction: Direction::LeftRight,
            ..Self::default()
        };
        visit(&mut graph, diagram, &diagram.blocks, None);
        let endpoint = |graph: &Self, id: &str| {
            graph
                .node_index(id)
                .map(Endpoint::node)
                .or_else(|| graph.group_index(id).map(Endpoint::group))
        };
        for (index, edge) in diagram.edges.iter().enumerate() {
            let (Some(from), Some(to)) = (endpoint(&graph, &edge.from), endpoint(&graph, &edge.to))
            else {
                continue;
            };
            graph.edges.push(Edge {
                start: edge.start,
                end: edge.end,
                line: edge.line,
                label: edge.label.clone(),
                ..Edge::new(format!("edge{index}"), from, to)
            });
        }
        graph
    }
}

impl From<&kanban::Kanban> for Graph {
    fn from(board: &kanban::Kanban) -> Self {
        let mut graph = Self {
            kind: Some(DiagramKind::Kanban),
            direction: Direction::LeftRight,
            ..Self::default()
        };
        for (c, column) in board.columns.iter().enumerate() {
            let group = graph.groups.len();
            graph.groups.push(Group {
                id: column.id.clone().unwrap_or_else(|| format!("column{c}")),
                label: column.title.clone(),
                kind: GroupKind::Column,
                ..Group::default()
            });
            for (n, card) in column.cards.iter().enumerate() {
                let mut fields = Vec::new();
                fields.extend(card.ticket.clone().map(|v| ("ticket".to_owned(), v)));
                fields.extend(card.assigned.clone().map(|v| ("assigned".to_owned(), v)));
                fields.extend(
                    card.priority
                        .map(|p| ("priority".to_owned(), p.name().to_owned())),
                );
                let href = board
                    .ticket_base_url
                    .as_deref()
                    .and_then(|base| card.ticket_url(base));
                let id = graph.unique_id(card.id.clone().unwrap_or_else(|| format!("card{c}-{n}")));
                graph.push_node(Node {
                    id,
                    label: card.label.clone(),
                    shape: Shape::RoundRect,
                    kind: NodeKind::Card,
                    group: Some(group),
                    link: href.map(|href| Link {
                        href: Some(href),
                        tooltip: None,
                    }),
                    data: NodeData::Fields(fields),
                    ..Node::default()
                });
            }
        }
        graph
    }
}

impl From<&sankey::Sankey> for Graph {
    fn from(diagram: &sankey::Sankey) -> Self {
        let mut graph = Self {
            kind: Some(DiagramKind::Sankey),
            direction: Direction::LeftRight,
            ..Self::default()
        };
        for name in &diagram.nodes {
            graph.push_node(Node {
                id: name.clone(),
                label: Label::plain(name),
                kind: NodeKind::Flow,
                ..Node::default()
            });
        }
        for (index, link) in diagram.links.iter().enumerate() {
            graph.edges.push(Edge {
                end: Arrowhead::Arrow,
                weight: Some(link.value),
                ..Edge::new(
                    format!("flow{index}"),
                    Endpoint::node(link.source),
                    Endpoint::node(link.target),
                )
            });
        }
        graph
    }
}
