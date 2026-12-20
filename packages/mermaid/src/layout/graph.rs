//! Shared layout for node–edge diagrams (flowchart, class, state, ER).
//!
//! Sizes nodes from their labels and shapes, runs the layered layout, lays out clusters with
//! their own direction recursively, routes and clips edges, and places labels.

use std::collections::BTreeMap;

use super::Metrics;
use crate::config::CurveStyle;
use crate::geometry::clip_route;
use crate::model::Direction;
use crate::scene::{
    ClusterItem, EdgeItem, Item, LineItem, LineKind, Marker, NodeItem, NodeShape, PlacedLabel,
    Point, Rect, Role, Scene,
};
use crate::style::Style;
use crate::text::Label;
use bmux_arrange::Flow;
use bmux_arrange::layered::{
    Cluster as LayoutCluster, Edge as LayoutEdge, Graph as LayoutGraph, Node as LayoutNode,
    Options as LayoutOptions, layout,
};

/// A node to lay out.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GraphNode {
    /// Diagram id.
    pub id: String,
    /// Outline.
    pub shape: NodeShape,
    /// Label.
    pub label: Label,
    /// Explicit size; otherwise computed from the label and shape.
    pub size: Option<(f64, f64)>,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
    /// CSS classes.
    pub classes: Vec<String>,
    /// Link target.
    pub link: Option<String>,
    /// Tooltip.
    pub tooltip: Option<String>,
    /// Innermost cluster.
    pub cluster: Option<usize>,
    /// Extra items positioned relative to the node's top-left corner.
    pub extra: Vec<Item>,
    /// Draw the label (false when `extra` draws the contents).
    pub show_label: bool,
    /// Place this node beside another instead of ranking it (state notes): it shares the
    /// target's rank, sits on the given side, and is joined to it by a dotted line.
    pub beside: Option<Beside>,
}

/// A node placed beside another node rather than in its own rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Beside {
    /// Index of the node this one sits beside.
    pub target: usize,
    /// Which side of the target, on screen.
    pub side: BesideSide,
}

/// A horizontal side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BesideSide {
    /// Left of the target.
    Left,
    /// Right of the target.
    Right,
}

/// An edge endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    /// A node.
    Node(usize),
    /// A cluster (edges attach to its box).
    Cluster(usize),
}

/// An edge to lay out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphEdge {
    /// Diagram id.
    pub id: String,
    /// Source.
    pub from: Endpoint,
    /// Target.
    pub to: Endpoint,
    /// Middle label.
    pub label: Option<Label>,
    /// Label near the source.
    pub start_label: Option<Label>,
    /// Label near the target.
    pub end_label: Option<Label>,
    /// Line style.
    pub line: LineKind,
    /// Source decoration.
    pub start: Marker,
    /// Target decoration.
    pub end: Marker,
    /// Minimum rank distance.
    pub min_len: usize,
    /// Style overrides.
    pub style: Style,
    /// Interpolation override.
    pub curve: Option<CurveStyle>,
}

impl GraphEdge {
    /// A plain arrow from `from` to `to`.
    #[must_use]
    pub fn new(id: impl Into<String>, from: Endpoint, to: Endpoint) -> Self {
        Self {
            id: id.into(),
            from,
            to,
            label: None,
            start_label: None,
            end_label: None,
            line: LineKind::Solid,
            start: Marker::None,
            end: Marker::Arrow,
            min_len: 1,
            style: Style::default(),
            curve: None,
        }
    }
}

/// A cluster to lay out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GraphCluster {
    /// Diagram id.
    pub id: String,
    /// Title.
    pub label: Label,
    /// Enclosing cluster.
    pub parent: Option<usize>,
    /// Own direction; honoured when no edge crosses the cluster boundary.
    pub direction: Option<Direction>,
    /// Lay the cluster out separately even without its own direction (when no edge crosses).
    pub isolate: bool,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
}

/// A graph diagram ready for layout.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GraphSpec {
    /// Rank direction.
    pub direction: Direction,
    /// Nodes.
    pub nodes: Vec<GraphNode>,
    /// Edges.
    pub edges: Vec<GraphEdge>,
    /// Clusters.
    pub clusters: Vec<GraphCluster>,
    /// Edge interpolation.
    pub curve: CurveStyle,
}

/// Size a node from its label and shape.
#[must_use]
#[allow(clippy::match_same_arms, clippy::too_many_lines)] // One arm per shape family reads as a size table.
pub fn node_size(
    shape: NodeShape,
    label: &Label,
    metrics: &Metrics<'_>,
    direction: Direction,
) -> (f64, f64) {
    let (lw, lh) = metrics.label_size(label);
    let lh = if label.is_empty() {
        metrics.line_height()
    } else {
        lh
    };
    if metrics.is_cells() {
        let b = 2.0 * metrics.border;
        let w = 2.0f64.mul_add(metrics.pad_x, lw.ceil()) + b;
        let h = 2.0f64.mul_add(metrics.pad_y, lh.ceil()) + b;
        return match shape {
            NodeShape::SmallCircle
            | NodeShape::FilledCircle
            | NodeShape::FramedCircle
            | NodeShape::CrossCircle
                if label.is_empty() =>
            {
                (1.0, 1.0)
            }
            NodeShape::ForkBar => {
                if direction.is_horizontal() {
                    (1.0, 5.0)
                } else {
                    (9.0, 1.0)
                }
            }
            NodeShape::Text => (lw.ceil().max(1.0), lh.ceil().max(1.0)),
            NodeShape::Diamond | NodeShape::Hexagon => (w + 2.0, h),
            NodeShape::Cylinder | NodeShape::LinedCylinder => (w, h + 1.0),
            NodeShape::LeanLeft
            | NodeShape::LeanRight
            | NodeShape::Trapezoid
            | NodeShape::TrapezoidTop
            | NodeShape::Stadium
            | NodeShape::Circle
            | NodeShape::DoubleCircle
            | NodeShape::Triangle
            | NodeShape::FlippedTriangle
            | NodeShape::Hourglass
            | NodeShape::Subroutine
            | NodeShape::Asymmetric => (w + 2.0, h),
            NodeShape::WindowPane | NodeShape::DividedRect => (w + 1.0, h + 1.0),
            _ => (w, h),
        };
    }
    let (px, py) = (metrics.pad_x, metrics.pad_y);
    let w = 2.0f64.mul_add(px, lw);
    let h = 2.0f64.mul_add(py, lh);
    match shape {
        NodeShape::Circle => {
            let d = 2.0f64.mul_add(py, lw.max(lh));
            (d, d)
        }
        NodeShape::DoubleCircle => {
            let d = 2.0f64.mul_add(py, lw.max(lh)) + 10.0;
            (d, d)
        }
        NodeShape::CrossCircle
        | NodeShape::FramedCircle
        | NodeShape::SmallCircle
        | NodeShape::FilledCircle => {
            if label.is_empty() {
                (14.0, 14.0)
            } else {
                let d = 2.0f64.mul_add(py, lw.max(lh));
                (d, d)
            }
        }
        NodeShape::Diamond => {
            let s = w + h;
            (s, s)
        }
        NodeShape::Hexagon => (w + h / 2.0, h),
        NodeShape::LeanLeft
        | NodeShape::LeanRight
        | NodeShape::Trapezoid
        | NodeShape::TrapezoidTop => (w + h / 2.0, h),
        NodeShape::Stadium => (w + h / 4.0, h),
        NodeShape::Cylinder | NodeShape::LinedCylinder => {
            let ry = (h * 0.1).max(6.0);
            (w, 2.0f64.mul_add(ry, h))
        }
        NodeShape::HorizontalCylinder => (w + h / 2.0, h),
        NodeShape::Triangle | NodeShape::FlippedTriangle => (w * 1.6, h * 1.6),
        NodeShape::Hourglass => (w.max(h) * 1.2, h * 1.4),
        NodeShape::ForkBar => {
            if direction.is_horizontal() {
                (10.0, 70.0)
            } else {
                (70.0, 10.0)
            }
        }
        NodeShape::Text => (lw + 4.0, lh + 4.0),
        NodeShape::Subroutine | NodeShape::LinedRect | NodeShape::WindowPane => (w + 16.0, h),
        NodeShape::Document
        | NodeShape::LinedDocument
        | NodeShape::TaggedDocument
        | NodeShape::Flag => (w, h + 12.0),
        NodeShape::MultiDocument | NodeShape::StackedRect => (w + 8.0, h + 12.0),
        NodeShape::DividedRect => (w, h * 1.3),
        NodeShape::Cloud | NodeShape::Bang => (w * 1.4, h * 1.6),
        NodeShape::Bolt => (w.max(40.0), h.max(40.0)),
        NodeShape::Asymmetric | NodeShape::Display | NodeShape::BowTieRect | NodeShape::Delay => {
            (w + h / 3.0, h)
        }
        NodeShape::BraceLeft | NodeShape::BraceRight | NodeShape::Braces => (w + 12.0, h),
        NodeShape::SlopedRect => (w, h * 1.3),
        NodeShape::Card | NodeShape::LoopLimit => (w + 8.0, h),
        _ => (w, h),
    }
}

/// A resolved edge end: layout node, attach to a cluster box, and that cluster.
type End = (usize, bool, Option<usize>);

/// A port request: where the edge heads, the route index, and whether it is the start.
type PortRequest = (f64, usize, bool);

/// Integer cell box used to group ports.
type BoxKey = (i64, i64, i64, i64);

#[derive(Clone, Copy)]
enum Clip {
    Shape(NodeShape, Rect),
    Box(Rect),
}

impl Clip {
    const fn rect(self) -> Rect {
        match self {
            Self::Shape(_, r) | Self::Box(r) => r,
        }
    }
}

/// Lay out a graph diagram into a scene (top-left at the diagram padding).
#[must_use]
pub fn layout_graph(spec: &GraphSpec, metrics: &Metrics<'_>) -> Scene {
    let mut scene = layout_inner(spec, metrics, 0);
    finish_scene(&mut scene, metrics.diagram_pad);
    scene
}

/// Translate a scene so its content starts at `pad` and size it to fit.
pub fn finish_scene(scene: &mut Scene, pad: f64) {
    if let Some(bounds) = scene.bounds() {
        let min_x = bounds.x.min(0.0);
        let min_y = bounds.y.min(0.0);
        scene.translate(pad - min_x, pad - min_y);
        scene.width = 2.0f64.mul_add(pad, scene.width.max(bounds.right() - min_x));
        scene.height = 2.0f64.mul_add(pad, scene.height.max(bounds.bottom() - min_y));
    } else {
        scene.width = 2.0 * pad;
        scene.height = 2.0 * pad;
    }
}

fn ancestors(clusters: &[GraphCluster], start: Option<usize>) -> Vec<usize> {
    let mut chain = Vec::new();
    let mut current = start;
    while let Some(c) = current {
        if c >= clusters.len() || chain.contains(&c) {
            break;
        }
        chain.push(c);
        current = clusters[c].parent;
    }
    chain
}

#[allow(clippy::too_many_lines)] // Build, lay out, assemble.
fn layout_inner(spec: &GraphSpec, metrics: &Metrics<'_>, depth: usize) -> Scene {
    let cells = metrics.is_cells();
    let direction = spec.direction;
    let cluster_count = spec.clusters.len();
    let node_chain: Vec<Vec<usize>> = spec
        .nodes
        .iter()
        .map(|n| ancestors(&spec.clusters, n.cluster))
        .collect();
    let cluster_chain: Vec<Vec<usize>> = (0..cluster_count)
        .map(|c| ancestors(&spec.clusters, Some(c)))
        .collect();
    let inside = |endpoint: Endpoint, c: usize| match endpoint {
        Endpoint::Node(i) => node_chain.get(i).is_some_and(|chain| chain.contains(&c)),
        Endpoint::Cluster(k) => {
            k != c && cluster_chain.get(k).is_some_and(|chain| chain.contains(&c))
        }
    };
    let subtree_has_nodes: Vec<bool> = (0..cluster_count)
        .map(|c| node_chain.iter().any(|chain| chain.contains(&c)))
        .collect();
    let mut isolated = vec![false; cluster_count];
    if depth < 16 {
        for c in 0..cluster_count {
            let wants = spec.clusters[c].direction.is_some()
                || spec.clusters[c].isolate
                || !subtree_has_nodes[c];
            if !wants {
                continue;
            }
            let crossing = spec.edges.iter().any(|e| {
                inside(e.from, c) != inside(e.to, c)
                    && e.from != Endpoint::Cluster(c)
                    && e.to != Endpoint::Cluster(c)
            });
            isolated[c] = !crossing;
        }
    }
    // Topmost isolated ancestor (including self).
    let top_isolated = |chain: &[usize]| chain.iter().rev().copied().find(|&c| isolated[c]);

    // Recursively lay out isolated clusters.
    let mut compound_scene: Vec<Option<Scene>> = vec![None; cluster_count];
    let mut compound_size: Vec<(f64, f64)> = vec![(0.0, 0.0); cluster_count];
    let title_size = |label: &Label| -> (f64, f64) {
        let (w, h) = metrics.label_size(label);
        if cells {
            #[allow(clippy::cast_precision_loss)] // Line counts are small.
            let lines = if label.is_empty() {
                0.0
            } else {
                label.lines.len() as f64
            };
            (w + 4.0, if lines > 1.0 { lines } else { 0.0 })
        } else if label.is_empty() {
            (0.0, 0.0)
        } else {
            (w + 16.0, h + 6.0)
        }
    };
    for c in 0..cluster_count {
        if !isolated[c] || top_isolated(&cluster_chain[c]) != Some(c) {
            continue;
        }
        let mut node_map = vec![usize::MAX; spec.nodes.len()];
        let mut sub = GraphSpec {
            direction: spec.clusters[c].direction.unwrap_or(direction),
            curve: spec.curve,
            ..GraphSpec::default()
        };
        let mut cluster_map = vec![usize::MAX; cluster_count];
        for k in 0..cluster_count {
            if k != c && cluster_chain[k].contains(&c) {
                cluster_map[k] = sub.clusters.len();
                sub.clusters.push(spec.clusters[k].clone());
            }
        }
        for k in 0..cluster_count {
            if cluster_map[k] != usize::MAX {
                let index = cluster_map[k];
                let parent = spec.clusters[k]
                    .parent
                    .filter(|&p| p != c)
                    .map(|p| cluster_map[p]);
                sub.clusters[index].parent = parent.filter(|&p| p != usize::MAX);
            }
        }
        for (i, node) in spec.nodes.iter().enumerate() {
            if node_chain[i].contains(&c) {
                node_map[i] = sub.nodes.len();
                let mut copy = node.clone();
                copy.cluster = node
                    .cluster
                    .filter(|&k| k != c)
                    .map(|k| cluster_map[k])
                    .filter(|&k| k != usize::MAX);
                sub.nodes.push(copy);
            }
        }
        for node in &mut sub.nodes {
            node.beside = node.beside.and_then(|beside| {
                let target = node_map.get(beside.target).copied()?;
                (target != usize::MAX).then_some(Beside { target, ..beside })
            });
        }
        let map_endpoint = |e: Endpoint| match e {
            Endpoint::Node(i) => (node_map.get(i).copied().unwrap_or(usize::MAX) != usize::MAX)
                .then(|| Endpoint::Node(node_map[i])),
            Endpoint::Cluster(k) => (cluster_map.get(k).copied().unwrap_or(usize::MAX)
                != usize::MAX)
                .then(|| Endpoint::Cluster(cluster_map[k])),
        };
        for edge in &spec.edges {
            if let (Some(from), Some(to)) = (map_endpoint(edge.from), map_endpoint(edge.to)) {
                let mut copy = edge.clone();
                copy.from = from;
                copy.to = to;
                sub.edges.push(copy);
            }
        }
        let inner = layout_inner(&sub, metrics, depth + 1);
        let (tw, th) = title_size(&spec.clusters[c].label);
        let pad = metrics.cluster_pad;
        let (iw, ih) = if sub.nodes.is_empty() {
            (metrics.pick(40.0, 4.0), metrics.pick(20.0, 1.0))
        } else {
            (inner.width, inner.height)
        };
        compound_size[c] = (
            2.0f64.mul_add(pad, iw).max(2.0f64.mul_add(pad, tw)),
            2.0f64.mul_add(pad, ih) + th,
        );
        compound_scene[c] = Some(inner);
    }

    // Build the layered graph.
    let mut graph = LayoutGraph::default();
    let mut cluster_index = vec![usize::MAX; cluster_count];
    for c in 0..cluster_count {
        if top_isolated(&cluster_chain[c]).is_none() {
            cluster_index[c] = graph.clusters.len();
            let (tw, th) = title_size(&spec.clusters[c].label);
            graph.clusters.push(LayoutCluster {
                parent: None,
                title_width: tw,
                title_height: th,
            });
        }
    }
    for c in 0..cluster_count {
        if cluster_index[c] != usize::MAX {
            graph.clusters[cluster_index[c]].parent = spec.clusters[c]
                .parent
                .map(|p| cluster_index[p])
                .filter(|&p| p != usize::MAX);
        }
    }
    let mut degree = vec![(0usize, 0usize); spec.nodes.len()];
    for edge in &spec.edges {
        if let (Endpoint::Node(a), Endpoint::Node(b)) = (edge.from, edge.to)
            && a != b
            && a < degree.len()
            && b < degree.len()
        {
            degree[a].1 += 1;
            degree[b].0 += 1;
        }
    }
    // Nodes placed beside a target (at most one per side) share its layout block.
    let mut beside_of: Vec<[Option<usize>; 2]> = vec![[None, None]; spec.nodes.len()];
    let mut placed_beside = vec![false; spec.nodes.len()];
    for (i, node) in spec.nodes.iter().enumerate() {
        if let Some(beside) = node.beside
            && beside.target < spec.nodes.len()
            && beside.target != i
            && spec.nodes[beside.target].beside.is_none()
            && top_isolated(&node_chain[i]) == top_isolated(&node_chain[beside.target])
        {
            let slot = &mut beside_of[beside.target][usize::from(beside.side == BesideSide::Right)];
            if slot.is_none() {
                *slot = Some(i);
                placed_beside[i] = true;
            }
        }
    }
    let base_size = |i: usize| {
        spec.nodes[i].size.unwrap_or_else(|| {
            node_size(
                spec.nodes[i].shape,
                &spec.nodes[i].label,
                metrics,
                direction,
            )
        })
    };
    let beside_gap = metrics.pick(30.0, 3.0);
    let mut layout_of_node = vec![usize::MAX; spec.nodes.len()];
    let mut sizes = Vec::new();
    let mut own_size = vec![(0.0, 0.0); spec.nodes.len()];
    for (i, node) in spec.nodes.iter().enumerate() {
        if top_isolated(&node_chain[i]).is_some() || placed_beside[i] {
            continue;
        }
        let (mut w, mut h) = base_size(i);
        if cells && node.size.is_none() && w >= 3.0 && h >= 3.0 {
            // Room for one port per edge on each side.
            #[allow(clippy::cast_precision_loss)] // Degrees are small.
            let ports = degree[i].0.max(degree[i].1) as f64;
            if direction.is_horizontal() {
                h = h.max((ports + 2.0).min(h + 4.0));
            } else {
                w = w.max(2.0f64.mul_add(ports, 1.0));
            }
        }
        own_size[i] = (w, h);
        for note in beside_of[i].iter().flatten() {
            let (nw, nh) = base_size(*note);
            own_size[*note] = (nw, nh);
            w += beside_gap + nw;
            h = h.max(nh);
        }
        layout_of_node[i] = graph.nodes.len();
        sizes.push((w, h));
        graph.nodes.push(LayoutNode {
            width: w,
            height: h,
            cluster: node
                .cluster
                .map(|c| cluster_index[c])
                .filter(|&c| c != usize::MAX),
        });
    }
    let mut layout_of_compound = vec![usize::MAX; cluster_count];
    for c in 0..cluster_count {
        if compound_scene[c].is_some() {
            layout_of_compound[c] = graph.nodes.len();
            let (w, h) = compound_size[c];
            sizes.push((w, h));
            graph.nodes.push(LayoutNode {
                width: w,
                height: h,
                cluster: spec.clusters[c]
                    .parent
                    .map(|p| cluster_index[p])
                    .filter(|&p| p != usize::MAX),
            });
        }
    }
    // Longest-path depth over node edges, so cluster edges attach to the cluster's last
    // (outgoing) or first (incoming) member and leave through the right side of its box.
    let mut depth_of = vec![0usize; spec.nodes.len()];
    for _ in 0..spec.nodes.len().min(64) {
        let mut changed = false;
        for edge in &spec.edges {
            if let (Endpoint::Node(a), Endpoint::Node(b)) = (edge.from, edge.to)
                && a < depth_of.len()
                && b < depth_of.len()
                && a != b
                && depth_of[b] < depth_of[a] + 1
                && depth_of[a] < spec.nodes.len()
            {
                depth_of[b] = depth_of[a] + 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let representative = |c: usize, outgoing: bool| -> Option<usize> {
        let members = (0..spec.nodes.len())
            .filter(|&i| node_chain[i].contains(&c) && layout_of_node[i] != usize::MAX);
        let best = if outgoing {
            members.max_by_key(|&i| (depth_of[i], std::cmp::Reverse(i)))
        } else {
            members.min_by_key(|&i| (depth_of[i], i))
        };
        best.map(|i| layout_of_node[i]).or_else(|| {
            (0..cluster_count)
                .find(|&k| cluster_chain[k].contains(&c) && layout_of_compound[k] != usize::MAX)
                .map(|k| layout_of_compound[k])
        })
    };
    let resolve = |e: Endpoint, outgoing: bool| -> Option<(usize, bool, Option<usize>)> {
        match e {
            Endpoint::Node(i) => {
                if i >= spec.nodes.len() {
                    return None;
                }
                if layout_of_node[i] == usize::MAX {
                    let c = top_isolated(&node_chain[i])?;
                    Some((layout_of_compound[c], true, Some(c)))
                } else {
                    Some((layout_of_node[i], false, None))
                }
            }
            Endpoint::Cluster(c) => {
                if c >= cluster_count {
                    return None;
                }
                // `via_inner` (the bool) is true only for clusters strictly inside `top`.
                top_isolated(&cluster_chain[c]).map_or_else(
                    || representative(c, outgoing).map(|v| (v, true, Some(c))),
                    |top| Some((layout_of_compound[top], top != c, Some(top))),
                )
            }
        }
    };
    let label_dims = |label: &Label| -> (f64, f64) {
        let (w, h) = metrics.label_size(label);
        if cells {
            (w + 2.0, h)
        } else {
            (w + 8.0, h + 4.0)
        }
    };
    let mut edge_map: Vec<Option<(usize, End, End)>> = Vec::new();
    for edge in &spec.edges {
        let (Some(from), Some(to)) = (resolve(edge.from, true), resolve(edge.to, false)) else {
            edge_map.push(None);
            continue;
        };
        // Both ends inside the same isolated cluster: drawn by the recursion.
        let inner = |end: (usize, bool, Option<usize>), original: Endpoint| match original {
            Endpoint::Node(_) => end.2.is_some(),
            Endpoint::Cluster(_) => end.1,
        };
        if from.2.is_some()
            && from.2 == to.2
            && from.0 == to.0
            && inner(from, edge.from)
            && inner(to, edge.to)
        {
            edge_map.push(None);
            continue;
        }
        let label = edge
            .label
            .as_ref()
            .filter(|l| !l.is_empty())
            .map(label_dims);
        edge_map.push(Some((graph.edges.len(), from, to)));
        graph.edges.push(LayoutEdge {
            from: from.0,
            to: to.0,
            min_len: edge.min_len.max(1),
            weight: 1.0,
            label,
        });
    }

    let options = LayoutOptions {
        flow: match direction {
            Direction::TopBottom => Flow::TopToBottom,
            Direction::BottomTop => Flow::BottomToTop,
            Direction::LeftRight => Flow::LeftToRight,
            Direction::RightLeft => Flow::RightToLeft,
        },
        node_sep: if direction.is_horizontal() {
            metrics.node_sep_y
        } else {
            metrics.node_sep_x
        },
        rank_sep: if direction.is_horizontal() {
            metrics.rank_sep_x
        } else {
            metrics.rank_sep_y
        },
        edge_sep: metrics.edge_sep,
        cluster_pad: metrics.cluster_pad,
        self_loop: metrics.self_loop,
        ..LayoutOptions::default()
    };
    let result = layout(&graph, &options);

    // Assemble.
    let mut scene = Scene {
        width: result.width,
        height: result.height,
        units: metrics.units,
        ..Scene::default()
    };
    let rect_of = |v: usize| -> Rect {
        let (w, h) = sizes[v];
        let c = Point::new(result.nodes[v].0, result.nodes[v].1);
        if cells {
            Rect::new((c.x - w / 2.0).round(), (c.y - h / 2.0).round(), w, h)
        } else {
            Rect::centered(c, w, h)
        }
    };
    let snap_rect = |r: Rect| -> Rect {
        if cells {
            let x = r.x.round();
            let y = r.y.round();
            Rect::new(
                x,
                y,
                (r.right().round() - x).max(2.0),
                (r.bottom().round() - y).max(2.0),
            )
        } else {
            r
        }
    };
    // A node's own rectangle inside its layout block, and those of nodes placed beside it.
    let node_rect = |i: usize| -> Option<Rect> {
        let (target, side) = if placed_beside[i] {
            let beside = spec.nodes[i].beside?;
            (beside.target, Some(beside.side))
        } else {
            (i, None)
        };
        let v = layout_of_node[target];
        if v == usize::MAX {
            return None;
        }
        let block = rect_of(v);
        let (tw, th) = own_size[target];
        let left = beside_of[target][0].map_or(0.0, |n| own_size[n].0 + beside_gap);
        let center_y = block.center().y;
        let place = |x: f64, (w, h): (f64, f64)| {
            let y = center_y - h / 2.0;
            if cells {
                Rect::new(x.round(), y.round(), w, h)
            } else {
                Rect::new(x, y, w, h)
            }
        };
        Some(match side {
            None => place(block.x + left, (tw, th)),
            Some(BesideSide::Left) => place(block.x, own_size[i]),
            Some(BesideSide::Right) => place(block.x + left + tw + beside_gap, own_size[i]),
        })
    };
    let mut cluster_rect = vec![Rect::default(); cluster_count];
    for c in 0..cluster_count {
        if cluster_index[c] != usize::MAX {
            let r = result.clusters[cluster_index[c]];
            cluster_rect[c] = snap_rect(Rect::new(r.min_x, r.min_y, r.width(), r.height()));
        } else if layout_of_compound[c] != usize::MAX {
            cluster_rect[c] = rect_of(layout_of_compound[c]);
        }
    }
    // Clusters, outermost first.
    let mut order: Vec<usize> = (0..cluster_count)
        .filter(|&c| cluster_index[c] != usize::MAX || layout_of_compound[c] != usize::MAX)
        .collect();
    order.sort_by_key(|&c| (cluster_chain[c].len(), c));
    let mut deferred: Vec<Item> = Vec::new();
    for &c in &order {
        let cluster = &spec.clusters[c];
        let (_, th) = title_size(&cluster.label);
        scene.items.push(Item::Cluster(ClusterItem {
            id: cluster.id.clone(),
            rect: cluster_rect[c],
            label: cluster.label.clone(),
            title_height: th,
            role: cluster.role,
            style: cluster.style.clone(),
        }));
        if let Some(inner) = &compound_scene[c] {
            let pad = metrics.cluster_pad;
            let r = cluster_rect[c];
            let (iw, _) = (inner.width, inner.height);
            let offset_x = r.x + (r.width - iw) / 2.0;
            let offset_y = r.y + pad + th;
            let mut inner = inner.clone();
            inner.translate(offset_x, offset_y);
            deferred.extend(inner.items);
        }
    }
    scene.items.extend(deferred);

    // Edges: route, trim at cluster boxes, then clip (pixels) or allocate ports (cells).
    let vertical = !direction.is_horizontal();
    let mut routes: Vec<Route> = Vec::new();
    for (index, edge) in spec.edges.iter().enumerate() {
        let Some(Some((layout_index, from, to))) = edge_map.get(index) else {
            continue;
        };
        let routed_edge = &result.edges[*layout_index];
        let mut points: Vec<Point> = routed_edge
            .points
            .iter()
            .map(|&(x, y)| Point::new(x, y))
            .collect();
        if points.len() < 2 {
            continue;
        }
        let clip_for = |end: (usize, bool, Option<usize>), original: Endpoint| -> Clip {
            match (original, end.2) {
                (Endpoint::Cluster(c), _) if cluster_rect[c].width > 0.0 => {
                    Clip::Box(cluster_rect[c])
                }
                (_, Some(c)) => Clip::Box(cluster_rect[c]),
                (Endpoint::Node(i), _) => Clip::Shape(
                    spec.nodes[i].shape,
                    node_rect(i).unwrap_or_else(|| rect_of(end.0)),
                ),
                _ => Clip::Box(rect_of(end.0)),
            }
        };
        let start_clip = clip_for(*from, edge.from);
        let end_clip = clip_for(*to, edge.to);
        // Ends at a node that shares its block with notes start from the node's own centre.
        for (endpoint, at_start) in [(edge.from, true), (edge.to, false)] {
            if let Endpoint::Node(i) = endpoint
                && beside_of
                    .get(i)
                    .is_some_and(|b| b.iter().any(Option::is_some))
                && let Some(rect) = node_rect(i)
            {
                let n = points.len();
                let point = if at_start {
                    &mut points[0]
                } else {
                    &mut points[n - 1]
                };
                if vertical {
                    point.x = rect.center().x;
                } else {
                    point.y = rect.center().y;
                }
            }
        }
        if routed_edge.self_loop {
            if cells {
                points = cell_self_loop(start_clip.rect(), vertical);
            }
        } else {
            if let Clip::Box(rect) = start_clip {
                trim_inside(&mut points, rect, true);
            }
            if let Clip::Box(rect) = end_clip {
                trim_inside(&mut points, rect, false);
            }
            if !cells {
                let shape_of = |clip: Clip| match clip {
                    Clip::Shape(shape, rect) => (shape, rect),
                    Clip::Box(rect) => (NodeShape::Rect, rect),
                };
                let gap = if vertical {
                    metrics.rank_sep_y
                } else {
                    metrics.rank_sep_x
                } / 2.0;
                enter_through_rank_face(&mut points, start_clip.rect(), true, vertical, gap);
                enter_through_rank_face(&mut points, end_clip.rect(), false, vertical, gap);
                clip_route(
                    &mut points,
                    Some(shape_of(start_clip)),
                    Some(shape_of(end_clip)),
                );
            }
        }
        routes.push((
            index,
            points,
            start_clip,
            end_clip,
            routed_edge.self_loop,
            routed_edge.label.map(|(x, y)| Point::new(x, y)),
        ));
    }
    if cells {
        allocate_ports(&mut routes, vertical);
    }
    for (index, points, _, _, _, label_point) in routes {
        let edge = &spec.edges[index];
        let label = edge.label.as_ref().filter(|l| !l.is_empty()).map(|label| {
            let (w, h) = metrics.label_size(label);
            let center = label_point.unwrap_or_else(|| midpoint(&points));
            PlacedLabel {
                center,
                width: w,
                height: h,
                label: label.clone(),
            }
        });
        let end_label = |label: &Option<Label>, at_start: bool| -> Option<PlacedLabel> {
            let label = label.as_ref().filter(|l| !l.is_empty())?;
            let (w, h) = metrics.label_size(label);
            let n = points.len();
            let (tip, toward) = if at_start {
                (points[0], points[1])
            } else {
                (points[n - 1], points[n - 2])
            };
            let center = if cells {
                if vertical {
                    let dy = (toward.y - tip.y).signum();
                    Point::new(tip.x + 1.5 + w / 2.0, tip.y + dy + 0.5)
                } else {
                    let dx = (toward.x - tip.x).signum();
                    Point::new(dx.mul_add(1.5 + w / 2.0, tip.x + 0.5), tip.y - 0.5)
                }
            } else {
                let len = crate::geometry::distance(tip, toward).max(1e-6);
                let d = Point::new((toward.x - tip.x) / len, (toward.y - tip.y) / len);
                Point::new(
                    d.y.mul_add(-(w / 2.0 + 6.0), d.x.mul_add(20.0, tip.x)),
                    d.x.mul_add(h / 2.0 + 2.0, d.y.mul_add(20.0, tip.y)),
                )
            };
            Some(PlacedLabel {
                center,
                width: w,
                height: h,
                label: label.clone(),
            })
        };
        scene.items.push(Item::Edge(EdgeItem {
            id: edge.id.clone(),
            points: points.clone(),
            curve: edge.curve.unwrap_or(spec.curve),
            line: edge.line,
            start: edge.start,
            end: edge.end,
            start_label: end_label(&edge.start_label, true),
            end_label: end_label(&edge.end_label, false),
            label,
            role: Role::Edge,
            style: edge.style.clone(),
            vertical,
        }));
    }

    // Nodes.
    for (i, node) in spec.nodes.iter().enumerate() {
        let Some(rect) = node_rect(i) else {
            continue;
        };
        if let Some(beside) = node.beside.filter(|_| placed_beside[i])
            && let Some(target) = node_rect(beside.target)
        {
            let (from, to) = match beside.side {
                BesideSide::Left => (rect.right(), target.x),
                BesideSide::Right => (target.right(), rect.x),
            };
            let y = if cells {
                target.y + (target.height / 2.0).floor()
            } else {
                target.center().y
            };
            let (from, to) = if cells { (from, to - 1.0) } else { (from, to) };
            scene.items.push(Item::Line(LineItem {
                from: Point::new(from, y),
                to: Point::new(to, y),
                line: LineKind::Dotted,
                role: Role::Edge,
                style: Style::default(),
            }));
        }
        scene.items.push(Item::Node(NodeItem {
            id: node.id.clone(),
            shape: node.shape,
            rect,
            label: if node.show_label {
                node.label.clone()
            } else {
                Label::default()
            },
            role: node.role,
            style: node.style.clone(),
            classes: node.classes.clone(),
            link: node.link.clone(),
            tooltip: node.tooltip.clone(),
        }));
        if !node.extra.is_empty() {
            let mut extra = Scene {
                items: node.extra.clone(),
                ..Scene::default()
            };
            extra.translate(rect.x, rect.y);
            scene.items.extend(extra.items);
        }
    }
    scene
}

fn midpoint(points: &[Point]) -> Point {
    if points.is_empty() {
        return Point::default();
    }
    let mid = points.len() / 2;
    if points.len() % 2 == 1 {
        points[mid]
    } else {
        Point::new(
            f64::midpoint(points[mid - 1].x, points[mid].x),
            f64::midpoint(points[mid - 1].y, points[mid].y),
        )
    }
}

/// Make a pixel route leave or enter `rect` through the face that faces the neighbouring
/// rank (top / bottom for vertical flow, left / right otherwise).
///
/// A route's end is the node centre and its neighbour is often a dummy point far to the
/// side, so the straight last segment would cross the node's side face diagonally and can
/// cut the corner of a wide node next to it. When that would happen, the end moves to a
/// port on the rank face (inside the middle half of the face, as close to the neighbour as
/// possible) and a bend just outside the face is added, so the route stays in the gap
/// between ranks until it turns into the node.
fn enter_through_rank_face(
    points: &mut Vec<Point>,
    rect: Rect,
    at_start: bool,
    vertical: bool,
    gap: f64,
) {
    let n = points.len();
    if n < 2 || rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let (end, neighbour) = if at_start { (0, 1) } else { (n - 1, n - 2) };
    let center = rect.center();
    let other = points[neighbour];
    // Work in (along the rank, across the rank) coordinates.
    let (along, across, half_along, half_across) = if vertical {
        (
            other.x - center.x,
            other.y - center.y,
            rect.width / 2.0,
            rect.height / 2.0,
        )
    } else {
        (
            other.y - center.y,
            other.x - center.x,
            rect.height / 2.0,
            rect.width / 2.0,
        )
    };
    if across.abs() <= half_across || along.abs() * half_across <= half_along * across.abs() {
        // The neighbour is beside the node, or the segment already crosses the rank face.
        return;
    }
    let port = along.clamp(-half_along / 2.0, half_along / 2.0);
    let bend = across.signum() * (half_across + gap.min((across.abs() - half_across) / 2.0));
    let point = |along: f64, across: f64| {
        if vertical {
            Point::new(center.x + along, center.y + across)
        } else {
            Point::new(center.x + across, center.y + along)
        }
    };
    points[end] = point(port, 0.0);
    let index = if at_start { 1 } else { n - 1 };
    points.insert(index, point(port, bend));
}

/// Drop route points inside `rect` next to the given end, keeping the endpoint itself.
fn trim_inside(points: &mut Vec<Point>, rect: Rect, at_start: bool) {
    let inside =
        |p: &Point| p.x > rect.x && p.x < rect.right() && p.y > rect.y && p.y < rect.bottom();
    if at_start {
        while points.len() > 2 && inside(&points[1]) {
            points.remove(1);
        }
    } else {
        while points.len() > 2 && inside(&points[points.len() - 2]) {
            let n = points.len();
            points.remove(n - 2);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Side {
    Top,
    Bottom,
    Left,
    Right,
}

type Route = (usize, Vec<Point>, Clip, Clip, bool, Option<Point>);

/// Give every edge end on a cell-grid box its own port (column on top / bottom sides, row on
/// left / right sides), ordered by where the edge heads, so edges do not merge at borders.
#[allow(clippy::too_many_lines)] // Group, order and spread ports in one pass.
fn allocate_ports(routes: &mut [Route], vertical: bool) {
    #[allow(clippy::cast_possible_truncation)] // Grid coordinates are small integers.
    let key = |r: Rect| (r.x as i64, r.y as i64, r.width as i64, r.height as i64);
    let mut groups: BTreeMap<(BoxKey, Side), Vec<PortRequest>> = BTreeMap::new();
    let mut rects: BTreeMap<BoxKey, Rect> = BTreeMap::new();
    for (index, route) in routes.iter().enumerate() {
        if route.4 {
            continue;
        }
        let points = &route.1;
        let n = points.len();
        for (at_start, clip, toward) in
            [(true, route.2, points[1]), (false, route.3, points[n - 2])]
        {
            let rect = clip.rect();
            let center = rect.center();
            let side = if vertical {
                if toward.y > center.y {
                    Side::Bottom
                } else {
                    Side::Top
                }
            } else if toward.x > center.x {
                Side::Right
            } else {
                Side::Left
            };
            let along = if vertical { toward.x } else { toward.y };
            rects.insert(key(rect), rect);
            groups
                .entry((key(rect), side))
                .or_default()
                .push((along, index, at_start));
        }
    }
    let mut looped: std::collections::BTreeSet<BoxKey> = std::collections::BTreeSet::new();
    for route in routes.iter() {
        if route.4 {
            looped.insert(key(route.2.rect()));
        }
    }
    for ((rect_key, side), mut requests) in groups {
        let rect = rects[&rect_key];
        let reserve = if looped.contains(&rect_key) { 1.0 } else { 0.0 };
        requests.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let (lo, hi) = match side {
            Side::Top | Side::Bottom => (rect.x + 1.0, rect.x + rect.width - 2.0 - reserve),
            Side::Left | Side::Right => (rect.y + 1.0, rect.y + rect.height - 2.0 - reserve),
        };
        // Boxes under three cells wide (or tall) have one port: their middle cell.
        let (lo, hi) = if hi < lo {
            let mid = f64::midpoint(lo, hi).floor();
            (mid, mid)
        } else {
            (lo, hi)
        };
        #[allow(clippy::cast_possible_truncation)] // Grid coordinates are small integers.
        let (lo, hi) = (lo as i64, (hi as i64).max(lo as i64));
        let slots = hi - lo + 1;
        let n = i64::try_from(requests.len()).unwrap_or(i64::MAX);
        let mut positions: Vec<i64> = Vec::with_capacity(requests.len());
        if n <= slots {
            #[allow(clippy::cast_possible_truncation)] // Grid coordinates are small integers.
            let ideal: Vec<i64> = requests
                .iter()
                .map(|r| (r.0.floor() as i64).clamp(lo, hi))
                .collect();
            if n == 1 {
                positions.push(ideal[0]);
            } else {
                // Spread evenly when crowded, otherwise keep ideal positions apart.
                let gap = if slots >= 2 * n - 1 { 2 } else { 1 };
                for (i, &want) in ideal.iter().enumerate() {
                    let min = positions.last().map_or(lo, |&p| p + gap);
                    positions.push(want.max(min));
                    let _ = i;
                }
                for i in (0..positions.len()).rev() {
                    let max = if i + 1 < positions.len() {
                        positions[i + 1] - gap
                    } else {
                        hi
                    };
                    let max = max.min(hi - gap * (n - 1 - i64::try_from(i).unwrap_or(0)));
                    positions[i] = positions[i].min(max).max(lo);
                }
            }
        } else {
            for i in 0..n {
                positions.push(lo + i * slots / n);
            }
        }
        for ((_, index, at_start), position) in requests.into_iter().zip(positions) {
            #[allow(clippy::cast_precision_loss)] // Grid coordinates are small integers.
            let p = position as f64;
            let port = match side {
                Side::Top => Point::new(p, rect.y),
                Side::Bottom => Point::new(p, rect.y + rect.height - 1.0),
                Side::Left => Point::new(rect.x, p),
                Side::Right => Point::new(rect.x + rect.width - 1.0, p),
            };
            let points = &mut routes[index].1;
            let n = points.len();
            if at_start {
                points[0] = port;
            } else {
                points[n - 1] = port;
            }
        }
    }
}

fn cell_self_loop(rect: Rect, vertical: bool) -> Vec<Point> {
    let (left, top) = (rect.x, rect.y);
    let (right, bottom) = (rect.x + rect.width - 1.0, rect.y + rect.height - 1.0);
    let p = Point::new;
    if vertical {
        let x = (right - 1.0).max(left);
        vec![
            p(x, top),
            p(x, top - 1.0),
            p(right + 2.0, top - 1.0),
            p(right + 2.0, bottom + 1.0),
            p(x, bottom + 1.0),
            p(x, bottom),
        ]
    } else {
        let y = (bottom - 1.0).max(top);
        vec![
            p(right, y),
            p(right + 1.0, y),
            p(right + 1.0, bottom + 2.0),
            p(left - 1.0, bottom + 2.0),
            p(left - 1.0, y),
            p(left, y),
        ]
    }
}
