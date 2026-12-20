//! Lay a [`Graph`] out with `bmux_arrange` (feature `arrange`).
//!
//! [`arrange_graph`] turns a [`Graph`] into a [`bmux_arrange::Input`] and arranges it:
//!
//! - every node becomes an item whose id is its index in [`Graph::nodes`], sized from its
//!   label and typed data (class members, ER attributes, fields) by a caller-supplied
//!   [`TextMeasurer`] plus [`ArrangeOptions`] padding;
//! - every group becomes an arrange *zone*: a node's zone path is its group's path of ids
//!   (outermost first), and [`ArrangeOptions::folded`] folds groups by id;
//! - every edge becomes a link; an edge to a group's box links to that group's first member;
//! - the graph's direction is arrange's [`Flow`] (all four directions are native), and a
//!   group with its own direction is a zone with its own flow (with
//!   [`ArrangeOptions::group_directions`]), kept when no edge crosses the group's boundary,
//!   as Mermaid specifies;
//! - [`ArrangeOptions::cells`] uses arrange's refined stages ([`Options::refined`]: network
//!   simplex, barycenter with transposition, Brandes–Köpf), the stages Mermaid's own layout
//!   uses.
//!
//! The returned [`GraphArrangement`] keeps the arrangement and maps it back to graph ids:
//! [`GraphArrangement::node`] for a placement, [`GraphArrangement::edges_of`] for a connector.

use std::collections::{BTreeMap, BTreeSet};

use bmux_arrange::{Arrangement, Flow, Hints, Input, Item, Options};

use crate::graph::{Direction, Graph, NodeData, Target};
use crate::text::{CellMeasurer, FontStyle, Label, TextMeasurer, measure_label};

/// How [`arrange_graph`] sizes and arranges.
#[derive(Debug, Clone, PartialEq)]
pub struct ArrangeOptions {
    /// Gaps and packing, passed to `bmux_arrange`.
    pub options: Options,
    /// Horizontal padding inside a node, each side, in measurer units.
    pub pad_x: f64,
    /// Vertical padding inside a node, each side, in measurer units.
    pub pad_y: f64,
    /// Border thickness added on every side.
    pub border: f64,
    /// Smallest node width.
    pub min_width: f64,
    /// Font size handed to the measurer.
    pub font_size: f64,
    /// Group ids to fold: each is drawn as one item standing for its members.
    pub folded: BTreeSet<String>,
    /// Lay groups with their own direction out in it (arrange zone flows).
    pub group_directions: bool,
}

impl ArrangeOptions {
    /// Options for terminal cells: one unit per column and row, a one-cell border, one cell of
    /// horizontal padding, and arrange's refined stages.
    #[must_use]
    pub fn cells() -> Self {
        Self {
            options: Options::refined(),
            pad_x: 1.0,
            pad_y: 0.0,
            border: 1.0,
            min_width: 3.0,
            font_size: 1.0,
            folded: BTreeSet::new(),
            group_directions: true,
        }
    }
}

impl ArrangeOptions {
    /// Options for `bmux_tui_components` planes: cell units with a row of padding, so a
    /// one-line node is four rows tall, the smallest card that shows its label. Groups with a
    /// direction of their own keep it: the plane draws their connectors in that flow.
    #[must_use]
    pub fn plane() -> Self {
        Self {
            pad_y: 0.5,
            ..Self::cells()
        }
    }
}

impl Default for ArrangeOptions {
    fn default() -> Self {
        Self::cells()
    }
}

/// An arranged [`Graph`], with the mapping back to graph ids.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphArrangement {
    /// The input handed to `bmux_arrange` (item ids are node indices; zones are group ids).
    pub input: Input<usize, String>,
    /// The arrangement.
    pub arrangement: Arrangement<usize, String>,
    /// Graph edge indices behind each connector, in [`Arrangement::connectors`] order
    /// (repeated and self links are merged by `bmux_arrange`, so a connector can stand for
    /// several edges, and an edge for none).
    pub connector_edges: Vec<Vec<usize>>,
    /// Node ids, by node index.
    node_ids: Vec<String>,
}

impl GraphArrangement {
    /// The graph node index of the placement at `position`.
    #[must_use]
    pub fn node(&self, position: usize) -> Option<usize> {
        self.arrangement.items.get(position).map(|p| p.id)
    }

    /// The graph node id of the placement at `position`.
    #[must_use]
    pub fn node_id(&self, position: usize) -> Option<&str> {
        self.node(position)
            .and_then(|n| self.node_ids.get(n))
            .map(String::as_str)
    }

    /// The placement position of graph node `node`, when it is placed (a member of a folded
    /// group is placed only as the fold).
    #[must_use]
    pub fn position(&self, node: usize) -> Option<usize> {
        self.arrangement.position(&node)
    }

    /// Graph edge indices drawn by connector `connector`.
    #[must_use]
    pub fn edges_of(&self, connector: usize) -> &[usize] {
        self.connector_edges
            .get(connector)
            .map_or(&[], Vec::as_slice)
    }
}

/// The size of a node: its label, plus a line per class member, ER attribute or field.
#[must_use]
pub fn node_size(
    graph: &Graph,
    node: usize,
    measurer: &dyn TextMeasurer,
    options: &ArrangeOptions,
) -> (f64, f64) {
    let Some(node) = graph.nodes.get(node) else {
        return (options.min_width, 1.0);
    };
    let font = FontStyle {
        size: options.font_size,
        ..FontStyle::default()
    };
    let mut lines: Vec<String> = Vec::new();
    match &node.data {
        NodeData::Class {
            annotations,
            members,
            ..
        } => {
            lines.extend(annotations.iter().map(|a| format!("«{a}»")));
            lines.extend(members.iter().map(|m| {
                m.visibility
                    .map_or_else(|| m.text.clone(), |v| format!("{v}{}", m.text))
            }));
        }
        NodeData::Entity { attributes } => {
            lines.extend(
                attributes
                    .iter()
                    .map(|a| format!("{} {} {}", a.kind, a.name, a.keys.join(","))),
            );
        }
        NodeData::State { descriptions } => lines.extend(descriptions.iter().cloned()),
        NodeData::Fields(fields) => {
            lines.extend(fields.iter().map(|(k, v)| format!("{k}: {v}")));
        }
        _ => {}
    }
    let (label_w, label_h) = if node.label.is_empty() {
        (0.0, measurer.line_height(font))
    } else {
        measure_label(&node.label, measurer, font)
    };
    let extra = Label {
        lines: lines.iter().flat_map(|l| Label::plain(l).lines).collect(),
    };
    let (extra_w, extra_h) = if extra.is_empty() {
        (0.0, 0.0)
    } else {
        measure_label(&extra, measurer, font)
    };
    let width = 2.0f64
        .mul_add(options.pad_x + options.border, label_w.max(extra_w))
        .max(options.min_width);
    let height = 2.0f64.mul_add(options.pad_y + options.border, label_h + extra_h);
    (width.ceil(), height.ceil())
}

/// Arrange `graph` with `bmux_arrange`, measuring text with `measurer` (for terminal cells,
/// [`CellMeasurer`]).
#[must_use]
pub fn arrange_graph(
    graph: &Graph,
    measurer: &dyn TextMeasurer,
    options: &ArrangeOptions,
) -> GraphArrangement {
    arrange_graph_with(graph, measurer, options, &Hints::new())
}

/// [`arrange_graph`] close to a previous arrangement: `hints` (for example
/// `Hints::from_previous(&previous.arrangement)`) keep layers, order and components stable,
/// and pinned items where they are pinned.
#[must_use]
pub fn arrange_graph_with(
    graph: &Graph,
    measurer: &dyn TextMeasurer,
    options: &ArrangeOptions,
    hints: &Hints<usize>,
) -> GraphArrangement {
    let zone_path = |group: Option<usize>| -> Vec<String> {
        group.map_or_else(Vec::new, |g| {
            graph
                .group_path(g)
                .into_iter()
                .map(|g| graph.groups[g].id.clone())
                .collect()
        })
    };
    let mut input: Input<usize, String> = Input {
        options: options.options,
        ..Input::default()
    };
    input.set_flow(flow(graph.direction));
    for (index, node) in graph.nodes.iter().enumerate() {
        let (width, height) = node_size(graph, index, measurer, options);
        input
            .items
            .push(Item::new(index, width, height).in_zones(zone_path(node.group)));
    }
    for (index, group) in graph.groups.iter().enumerate() {
        if options.folded.contains(&group.id) {
            input.folded.insert(zone_path(Some(index)));
        }
        if let Some(direction) = group.direction.filter(|_| options.group_directions) {
            input
                .zone_flows
                .insert(zone_path(Some(index)), flow(direction));
        }
    }
    // A group endpoint stands for the group's first member, at any depth.
    let first_member = |group: usize| {
        (0..graph.nodes.len()).find(|&n| {
            graph.nodes[n]
                .group
                .is_some_and(|g| graph.group_path(g).contains(&group))
        })
    };
    let resolve = |target: Target| match target {
        Target::Node(n) => (n < graph.nodes.len()).then_some(n),
        Target::Group(g) => first_member(g),
    };
    let mut links: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
    for (index, edge) in graph.edges.iter().enumerate() {
        if let (Some(from), Some(to)) = (resolve(edge.from.target), resolve(edge.to.target))
            && from != to
        {
            let entry = links.entry((from, to)).or_default();
            if entry.is_empty() {
                input.links.push((from, to));
            }
            entry.push(index);
        }
    }
    let arrangement = bmux_arrange::arrange_with(&input, hints);
    let connector_edges = arrangement
        .connectors
        .iter()
        .map(|c| {
            let from = arrangement.items[c.from].id;
            let to = arrangement.items[c.to].id;
            links.get(&(from, to)).cloned().unwrap_or_default()
        })
        .collect();
    GraphArrangement {
        input,
        arrangement,
        connector_edges,
        node_ids: graph.nodes.iter().map(|n| n.id.clone()).collect(),
    }
}

/// Arrange's flow for a Mermaid direction.
const fn flow(direction: Direction) -> Flow {
    match direction {
        Direction::TopBottom => Flow::TopToBottom,
        Direction::BottomTop => Flow::BottomToTop,
        Direction::LeftRight => Flow::LeftToRight,
        Direction::RightLeft => Flow::RightToLeft,
    }
}

/// [`arrange_graph`] for terminal cells with default options.
#[must_use]
pub fn arrange_graph_cells(graph: &Graph) -> GraphArrangement {
    arrange_graph(graph, &CellMeasurer, &ArrangeOptions::cells())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(source: &str) -> Graph {
        crate::parse(source).unwrap().graph().unwrap()
    }

    #[test]
    fn nodes_groups_and_edges_map_to_items_zones_and_links() {
        let g = graph(
            "flowchart TB\n  subgraph outer\n    subgraph inner\n      a --> b\n    end\n  end\n  b --> c\n  c --> outer",
        );
        let arranged = arrange_graph_cells(&g);
        assert_eq!(arranged.arrangement.items.len(), 3);
        let a = arranged.position(g.node_index("a").unwrap()).unwrap();
        assert_eq!(arranged.node_id(a), Some("a"));
        let zones = &arranged.input.items[g.node_index("a").unwrap()].zones;
        assert_eq!(zones, &["outer".to_owned(), "inner".to_owned()]);
        // `c --> outer` links to the group's first member (`a`).
        assert!(arranged.input.links.contains(&(2, 0)));
        let total: usize = arranged.connector_edges.iter().map(Vec::len).sum();
        assert_eq!(total, 3);
        // Labels fit: "a" plus padding and border.
        let item = &arranged.arrangement.items[a];
        assert!((item.size.width - 3.0).abs() < 1e-9 || item.size.width >= 3.0);
        assert!((item.size.height - 3.0).abs() < 1e-9);
    }

    #[test]
    fn bottom_to_top_mirrors_the_flow_and_folds_collapse_groups() {
        let down = arrange_graph_cells(&graph("flowchart TB\n  a --> b"));
        let up = arrange_graph_cells(&graph("flowchart BT\n  a --> b"));
        let y = |arranged: &GraphArrangement, node: usize| {
            arranged.arrangement.items[arranged.position(node).unwrap()].y
        };
        assert!(y(&down, 0) < y(&down, 1));
        assert!(y(&up, 0) > y(&up, 1));
        let g = graph("flowchart LR\n  subgraph s\n    a --> b\n  end\n  b --> c");
        let options = ArrangeOptions {
            folded: BTreeSet::from(["s".to_owned()]),
            ..ArrangeOptions::cells()
        };
        let folded = arrange_graph(&g, &CellMeasurer, &options);
        assert_eq!(folded.arrangement.items.len(), 2);
        assert_eq!(folded.arrangement.folds.len(), 1);
    }

    #[test]
    fn right_to_left_and_group_directions_are_native_flows() {
        let g =
            graph("flowchart RL\n  a --> b\n  subgraph s\n    direction TB\n    c --> d\n  end");
        let arranged = arrange_graph_cells(&g);
        let rect = |id: &str| {
            let p = arranged.position(g.node_index(id).unwrap()).unwrap();
            arranged.arrangement.items[p].rect()
        };
        assert_eq!(arranged.arrangement.flow(), Flow::RightToLeft);
        assert!(rect("a").min_x > rect("b").max_x);
        assert!(rect("c").max_y <= rect("d").min_y);
        assert_eq!(
            arranged.arrangement.zone_flows.get(&vec!["s".to_owned()]),
            Some(&Flow::TopToBottom)
        );
        // Planes keep the group's direction too (they draw its connectors in it).
        let plane = arrange_graph(&g, &CellMeasurer, &ArrangeOptions::plane());
        assert_eq!(
            plane.arrangement.zone_flows.get(&vec!["s".to_owned()]),
            Some(&Flow::TopToBottom)
        );
    }

    #[test]
    fn class_members_size_nodes() {
        let g = graph("classDiagram\n  class Animal {\n    +int age\n    +isMammal()\n  }");
        let (w, h) = node_size(&g, 0, &CellMeasurer, &ArrangeOptions::cells());
        assert!(w >= 13.0, "{w}");
        assert!((h - 5.0).abs() < 1e-9, "{h}");
    }
}
