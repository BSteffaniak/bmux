//! Layered (Sugiyama) graph layout.
//!
//! Pipeline (all in a top-to-bottom frame, transformed for other directions at the end):
//!
//! 1. Self loops are set aside; cycles are broken by reversing DFS back edges.
//! 2. Layers are assigned by network simplex (longest path seeds a feasible tree), per
//!    connected component. Edge lengths are doubled so every edge gets a middle rank for its
//!    label (as dagre does); rank separation is halved to compensate.
//! 3. Long edges are split into chains of dummy nodes; labelled edges get a sized label
//!    dummy at their middle rank. Clusters get left / right border dummies on every rank
//!    they span so their boxes never overlap other nodes.
//! 4. Crossings are reduced with alternating barycenter sweeps plus adjacent transposition,
//!    keeping each cluster's members contiguous in every layer, and the best order seen is
//!    kept.
//! 5. X coordinates come from Brandes–Köpf (four alignments, type-1 conflicts, block-graph
//!    compaction, balanced by the median of the four); Y coordinates stack layers.
//! 6. Edges are routed through their dummies; clusters are boxed by their border dummies.

use std::collections::BTreeMap;

use crate::scene::{Point, Rect};

/// Rank direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Direction {
    /// Top to bottom (`TB` / `TD`).
    #[default]
    TopBottom,
    /// Bottom to top (`BT`).
    BottomTop,
    /// Left to right (`LR`).
    LeftRight,
    /// Right to left (`RL`).
    RightLeft,
}

impl Direction {
    /// Parse `TB`, `TD`, `BT`, `LR`, `RL` (and `>`, `<`, `^`, `v`).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim() {
            "TB" | "TD" | "v" => Self::TopBottom,
            "BT" | "^" => Self::BottomTop,
            "LR" | ">" => Self::LeftRight,
            "RL" | "<" => Self::RightLeft,
            _ => return None,
        })
    }

    /// Whether ranks run horizontally.
    #[must_use]
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::LeftRight | Self::RightLeft)
    }
}

/// A node to lay out.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LayoutNode {
    /// Width in the final orientation.
    pub width: f64,
    /// Height in the final orientation.
    pub height: f64,
    /// Innermost cluster.
    pub cluster: Option<usize>,
}

/// An edge to lay out.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutEdge {
    /// Source node.
    pub from: usize,
    /// Target node.
    pub to: usize,
    /// Minimum rank distance (1 = adjacent layers).
    pub min_len: usize,
    /// Straightness weight.
    pub weight: f64,
    /// Label size (final orientation), if any.
    pub label: Option<(f64, f64)>,
}

impl LayoutEdge {
    /// A plain edge.
    #[must_use]
    pub const fn new(from: usize, to: usize) -> Self {
        Self {
            from,
            to,
            min_len: 1,
            weight: 1.0,
            label: None,
        }
    }
}

/// A cluster.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LayoutCluster {
    /// Enclosing cluster.
    pub parent: Option<usize>,
    /// Title width (the box is at least this wide plus padding).
    pub title_width: f64,
    /// Title height reserved at the top.
    pub title_height: f64,
}

/// Input graph.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LayoutGraph {
    /// Nodes.
    pub nodes: Vec<LayoutNode>,
    /// Edges.
    pub edges: Vec<LayoutEdge>,
    /// Clusters.
    pub clusters: Vec<LayoutCluster>,
}

/// Spacing and limits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutOptions {
    /// Rank direction.
    pub direction: Direction,
    /// Space between nodes in a layer.
    pub node_sep: f64,
    /// Space between layers.
    pub rank_sep: f64,
    /// Space between edge dummies in a layer.
    pub edge_sep: f64,
    /// Padding inside clusters.
    pub cluster_pad: f64,
    /// How far self loops reach out from their node.
    pub self_loop: f64,
    /// Maximum crossing-reduction sweeps.
    pub max_sweeps: usize,
    /// Upper bound on network simplex pivots per component.
    pub max_pivots: usize,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            direction: Direction::TopBottom,
            node_sep: 50.0,
            rank_sep: 50.0,
            edge_sep: 20.0,
            cluster_pad: 8.0,
            self_loop: 20.0,
            max_sweeps: 24,
            max_pivots: 2000,
        }
    }
}

/// A routed edge.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RoutedEdge {
    /// From the source centre, through dummies, to the target centre (callers clip the ends
    /// to node outlines). Self loops are complete routes from and to the node border.
    pub points: Vec<Point>,
    /// Label centre.
    pub label: Option<Point>,
    /// The edge was reversed to break a cycle (points are already in source → target order).
    pub reversed: bool,
    /// Self loop.
    pub self_loop: bool,
}

/// Layout result in the final orientation, with the top-left at (0, 0).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LayoutResult {
    /// Node centres.
    pub nodes: Vec<Point>,
    /// Edge routes, indexed like the input edges.
    pub edges: Vec<RoutedEdge>,
    /// Cluster boxes.
    pub clusters: Vec<Rect>,
    /// Total width.
    pub width: f64,
    /// Total height.
    pub height: f64,
    /// Layer index of every input node (after doubling: real nodes sit on even layers).
    pub layers: Vec<usize>,
    /// Position within its layer of every input node.
    pub orders: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Real,
    Dummy,
    Label,
    BorderLeft,
    BorderRight,
}

struct Work {
    width: Vec<f64>,
    height: Vec<f64>,
    kind: Vec<Kind>,
    cluster: Vec<Option<usize>>,
    rank: Vec<usize>,
    succ: Vec<Vec<usize>>,
    pred: Vec<Vec<usize>>,
    weight: BTreeMap<(usize, usize), f64>,
    cluster_parent: Vec<Option<usize>>,
    cluster_depth: Vec<usize>,
}

impl Work {
    fn add_node(
        &mut self,
        width: f64,
        height: f64,
        kind: Kind,
        cluster: Option<usize>,
        rank: usize,
    ) -> usize {
        self.width.push(width);
        self.height.push(height);
        self.kind.push(kind);
        self.cluster.push(cluster);
        self.rank.push(rank);
        self.succ.push(Vec::new());
        self.pred.push(Vec::new());
        self.width.len() - 1
    }

    fn add_edge(&mut self, from: usize, to: usize, weight: f64) {
        self.succ[from].push(to);
        self.pred[to].push(from);
        *self.weight.entry((from, to)).or_insert(0.0) += weight;
    }

    fn is_dummyish(&self, v: usize) -> bool {
        !matches!(self.kind[v], Kind::Real)
    }

    fn is_border(&self, v: usize) -> bool {
        matches!(self.kind[v], Kind::BorderLeft | Kind::BorderRight)
    }

    /// Whether `cluster` is `inner` or one of its ancestors.
    fn cluster_contains(&self, cluster: usize, inner: Option<usize>) -> bool {
        let mut current = inner;
        let mut guard = 0;
        while let Some(c) = current {
            if c == cluster {
                return true;
            }
            current = self.cluster_parent[c];
            guard += 1;
            if guard > self.cluster_parent.len() {
                break;
            }
        }
        false
    }

    fn lca_depth(&self, a: Option<usize>, b: Option<usize>) -> usize {
        let mut a = a;
        let mut b = b;
        let depth = |c: Option<usize>| c.map_or(0, |c| self.cluster_depth[c]);
        let mut guard = 0;
        while a != b && guard < 4 * (self.cluster_parent.len() + 1) {
            if depth(a) >= depth(b) {
                a = a.and_then(|c| self.cluster_parent[c]);
            } else {
                b = b.and_then(|c| self.cluster_parent[c]);
            }
            guard += 1;
        }
        depth(a)
    }

    fn lca(&self, a: Option<usize>, b: Option<usize>) -> Option<usize> {
        let mut a = a;
        let mut b = b;
        let depth = |c: Option<usize>| c.map_or(0, |c| self.cluster_depth[c]);
        let mut guard = 0;
        while a != b && guard < 4 * (self.cluster_parent.len() + 1) {
            if depth(a) >= depth(b) {
                a = a.and_then(|c| self.cluster_parent[c]);
            } else {
                b = b.and_then(|c| self.cluster_parent[c]);
            }
            guard += 1;
        }
        if a == b { a } else { None }
    }

    /// Whether `other` lies inside the cluster `border` bounds.
    fn inside(&self, border: usize, other: usize) -> bool {
        self.cluster[border].is_some_and(|c| self.cluster_contains(c, self.cluster[other]))
    }

    /// Required centre distance between adjacent nodes `u` (left) and `v` (right).
    fn separation(&self, u: usize, v: usize, options: &LayoutOptions) -> f64 {
        let half = f64::midpoint(self.width[u], self.width[v]);
        let gap = match (self.is_border(u), self.is_border(v)) {
            (false, false) => {
                let side = |x: usize| {
                    if self.is_dummyish(x) {
                        options.edge_sep
                    } else {
                        options.node_sep
                    }
                };
                let base = f64::midpoint(side(u), side(v));
                let lca = self.lca_depth(self.cluster[u], self.cluster[v]);
                let du = self.cluster[u].map_or(0, |c| self.cluster_depth[c]);
                let dv = self.cluster[v].map_or(0, |c| self.cluster_depth[c]);
                #[allow(clippy::cast_precision_loss)] // Nesting depth is small.
                let boundaries = ((du - lca.min(du)) + (dv - lca.min(dv))) as f64;
                boundaries.mul_add(options.cluster_pad, base)
            }
            (true, false) => {
                if self.kind[u] == Kind::BorderLeft && self.inside(u, v) {
                    options.cluster_pad
                } else {
                    options.node_sep
                }
            }
            (false, true) => {
                if self.kind[v] == Kind::BorderRight && self.inside(v, u) {
                    options.cluster_pad
                } else {
                    options.node_sep
                }
            }
            (true, true) => {
                let same = self.cluster[u] == self.cluster[v];
                match (self.kind[u], self.kind[v]) {
                    (Kind::BorderLeft, Kind::BorderRight) if same => options.cluster_pad * 2.0,
                    (Kind::BorderLeft, Kind::BorderLeft) if self.inside(u, v) => {
                        options.cluster_pad
                    }
                    (Kind::BorderRight, Kind::BorderRight) if self.inside(v, u) => {
                        options.cluster_pad
                    }
                    _ => options.node_sep,
                }
            }
        };
        half + gap
    }
}

/// Lay out a graph.
#[must_use]
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // The pipeline reads best top to bottom, in graph notation (u, v, w, n).
pub fn layout(graph: &LayoutGraph, options: &LayoutOptions) -> LayoutResult {
    let horizontal = options.direction.is_horizontal();
    let n = graph.nodes.len();
    let cluster_count = graph.clusters.len();
    let cluster_parent: Vec<Option<usize>> = graph
        .clusters
        .iter()
        .map(|c| c.parent.filter(|&p| p < cluster_count))
        .collect();
    let cluster_depth = cluster_depths(&cluster_parent);

    // Self loops reserve room beside their node.
    let mut loop_extra = vec![0.0f64; n];
    for edge in &graph.edges {
        if edge.from == edge.to && edge.from < n {
            let label_w = edge
                .label
                .map_or(0.0, |(w, h)| if horizontal { h } else { w });
            loop_extra[edge.from] = loop_extra[edge.from].max(options.self_loop + label_w);
        }
    }

    let mut work = Work {
        width: Vec::new(),
        height: Vec::new(),
        kind: Vec::new(),
        cluster: Vec::new(),
        rank: Vec::new(),
        succ: Vec::new(),
        pred: Vec::new(),
        weight: BTreeMap::new(),
        cluster_parent: cluster_parent.clone(),
        cluster_depth: cluster_depth.clone(),
    };
    for (index, node) in graph.nodes.iter().enumerate() {
        let (w, h) = if horizontal {
            (node.height, node.width)
        } else {
            (node.width, node.height)
        };
        let cluster = node.cluster.filter(|&c| c < cluster_count);
        work.add_node(
            2.0f64.mul_add(loop_extra[index], w.max(0.0)),
            h.max(0.0),
            Kind::Real,
            cluster,
            0,
        );
    }

    // 1. Break cycles.
    let valid: Vec<usize> = (0..graph.edges.len())
        .filter(|&i| {
            let e = &graph.edges[i];
            e.from < n && e.to < n && e.from != e.to
        })
        .collect();
    let reversed = break_cycles(n, &graph.edges, &valid);

    // 2. Rank.
    let mut rank_edges: BTreeMap<(usize, usize), (usize, f64)> = BTreeMap::new();
    for &i in &valid {
        let e = &graph.edges[i];
        let (u, v) = if reversed[i] {
            (e.to, e.from)
        } else {
            (e.from, e.to)
        };
        let entry = rank_edges.entry((u, v)).or_insert((0, 0.0));
        entry.0 = entry.0.max(e.min_len.max(1) * 2);
        entry.1 += e.weight.max(0.0);
    }
    let ranks = network_simplex_ranks(n, &rank_edges, options.max_pivots);
    work.rank[..n].copy_from_slice(&ranks);

    // 3. Dummy chains.
    let mut chains: Vec<Vec<usize>> = vec![Vec::new(); graph.edges.len()];
    let mut label_node: Vec<Option<usize>> = vec![None; graph.edges.len()];
    for &i in &valid {
        let e = &graph.edges[i];
        let (u, v) = if reversed[i] {
            (e.to, e.from)
        } else {
            (e.from, e.to)
        };
        let (ru, rv) = (work.rank[u], work.rank[v]);
        let cluster = work.lca(work.cluster[u], work.cluster[v]);
        let mut chain = vec![u];
        let label_rank = e.label.map(|_| ru + (rv - ru) / 2);
        let mut prev = u;
        for r in (ru + 1)..rv {
            let (kind, w, h) = match (label_rank == Some(r), e.label) {
                (true, Some((lw, lh))) => {
                    let (w, h) = if horizontal { (lh, lw) } else { (lw, lh) };
                    (Kind::Label, w, h)
                }
                _ => (Kind::Dummy, 0.0, 0.0),
            };
            let d = work.add_node(w, h, kind, cluster, r);
            if kind == Kind::Label {
                label_node[i] = Some(d);
            }
            work.add_edge(prev, d, e.weight.max(0.01));
            chain.push(d);
            prev = d;
        }
        work.add_edge(prev, v, e.weight.max(0.01));
        chain.push(v);
        chains[i] = chain;
    }

    // Cluster rank spans (members, nested clusters, and inner dummies).
    let mut span: Vec<Option<(usize, usize)>> = vec![None; cluster_count];
    for v in 0..work.width.len() {
        let mut current = work.cluster[v];
        let mut guard = 0;
        while let Some(c) = current {
            let r = work.rank[v];
            span[c] = Some(span[c].map_or((r, r), |(lo, hi)| (lo.min(r), hi.max(r))));
            current = cluster_parent[c];
            guard += 1;
            if guard > cluster_count {
                break;
            }
        }
    }
    let mut borders: Vec<Vec<(usize, usize, usize)>> = vec![Vec::new(); cluster_count];
    for c in 0..cluster_count {
        let Some((lo, hi)) = span[c] else { continue };
        let mut prev: Option<(usize, usize)> = None;
        for r in lo..=hi {
            let left = work.add_node(0.0, 0.0, Kind::BorderLeft, Some(c), r);
            let right = work.add_node(0.0, 0.0, Kind::BorderRight, Some(c), r);
            if let Some((pl, pr)) = prev {
                work.add_edge(pl, left, 8.0);
                work.add_edge(pr, right, 8.0);
            }
            prev = Some((left, right));
            borders[c].push((r, left, right));
        }
    }

    // 4. Order.
    let total = work.width.len();
    let max_rank = work.rank.iter().copied().max().unwrap_or(0);
    let mut layers = initial_order(&work, max_rank);
    for layer in &mut layers {
        let keys: Vec<f64> = position_keys(layer, total);
        *layer = sort_layer(&work, layer, &keys);
    }
    let mut layers = reduce_crossings(&work, layers, options.max_sweeps);
    unify_cluster_order(&work, &mut layers);
    let mut order = vec![0usize; total];
    for layer in &layers {
        for (i, &v) in layer.iter().enumerate() {
            order[v] = i;
        }
    }

    // 5. Coordinates.
    let xs = brandes_kopf(&work, &layers, &order, options);
    let mut ys = vec![0.0; total];
    let mut layer_heights = vec![0.0f64; max_rank + 1];
    for v in 0..total {
        layer_heights[work.rank[v]] = layer_heights[work.rank[v]].max(work.height[v]);
    }
    let (top_extra, bottom_extra) =
        cluster_vertical_extra(&work, &graph.clusters, &span, max_rank, options, horizontal);
    let mut layer_y = vec![0.0f64; max_rank + 1];
    let mut y = 0.0;
    for r in 0..=max_rank {
        if r > 0 {
            y += layer_heights[r - 1] / 2.0
                + options.rank_sep / 2.0
                + bottom_extra[r - 1]
                + top_extra[r]
                + layer_heights[r] / 2.0;
        } else {
            y = top_extra[0] + layer_heights[0] / 2.0;
        }
        layer_y[r] = y;
    }
    for (v, y) in ys.iter_mut().enumerate() {
        *y = layer_y[work.rank[v]];
    }

    // Clusters.
    let mut cluster_rects = vec![Rect::default(); cluster_count];
    let depth_order = {
        let mut ids: Vec<usize> = (0..cluster_count).collect();
        ids.sort_by_key(|&c| std::cmp::Reverse(cluster_depth[c]));
        ids
    };
    for &c in &depth_order {
        if borders[c].is_empty() {
            continue;
        }
        let mut left = f64::INFINITY;
        let mut right = f64::NEG_INFINITY;
        for &(_, l, r) in &borders[c] {
            left = left.min(xs[l]);
            right = right.max(xs[r]);
        }
        let (lo, hi) = span[c].unwrap_or((0, 0));
        let mut top = f64::INFINITY;
        let mut bottom = f64::NEG_INFINITY;
        for (v, &y) in ys.iter().enumerate() {
            if work.is_border(v) || !work.cluster_contains(c, work.cluster[v]) {
                continue;
            }
            top = top.min(y - work.height[v] / 2.0);
            bottom = bottom.max(y + work.height[v] / 2.0);
        }
        if !top.is_finite() {
            top = layer_y[lo];
            bottom = layer_y[hi];
        }
        // Nested clusters extend the box.
        for (child, rect) in cluster_rects.iter().enumerate() {
            if cluster_parent[child] == Some(c) && rect.width > 0.0 {
                top = top.min(rect.y);
                bottom = bottom.max(rect.bottom());
            }
        }
        let title = if horizontal {
            graph.clusters[c].title_width
        } else {
            graph.clusters[c].title_height
        };
        top -= options.cluster_pad + title;
        bottom += options.cluster_pad;
        let min_width = 2.0f64.mul_add(
            options.cluster_pad,
            if horizontal {
                graph.clusters[c].title_height
            } else {
                graph.clusters[c].title_width
            },
        );
        if right - left < min_width {
            let grow = (min_width - (right - left)) / 2.0;
            left -= grow;
            right += grow;
        }
        cluster_rects[c] = Rect::new(left, top, right - left, bottom - top);
    }

    // 6. Edges.
    let mut routed = vec![RoutedEdge::default(); graph.edges.len()];
    for &i in &valid {
        let mut points: Vec<Point> = chains[i]
            .iter()
            .map(|&v| Point::new(xs[v], ys[v]))
            .collect();
        if reversed[i] {
            points.reverse();
        }
        routed[i] = RoutedEdge {
            points,
            label: label_node[i].map(|d| Point::new(xs[d], ys[d])),
            reversed: reversed[i],
            self_loop: false,
        };
    }
    for (i, edge) in graph.edges.iter().enumerate() {
        if edge.from != edge.to || edge.from >= n {
            continue;
        }
        let v = edge.from;
        let (cx, cy) = (xs[v], ys[v]);
        let half_w = 2.0f64.mul_add(-loop_extra[v], work.width[v]) / 2.0;
        let h = work.height[v];
        let reach = options.self_loop;
        let points = vec![
            Point::new(cx + half_w, cy - h / 4.0),
            Point::new(
                reach.mul_add(0.6, cx + half_w),
                reach.mul_add(-0.3, cy - h / 2.0),
            ),
            Point::new(cx + half_w + reach, cy),
            Point::new(
                reach.mul_add(0.6, cx + half_w),
                reach.mul_add(0.3, cy + h / 2.0),
            ),
            Point::new(cx + half_w, cy + h / 4.0),
        ];
        let label = edge.label.map(|(lw, lh)| {
            let lw = if horizontal { lh } else { lw };
            Point::new(cx + half_w + reach + lw / 2.0 + 2.0, cy)
        });
        routed[i] = RoutedEdge {
            points,
            label,
            reversed: false,
            self_loop: true,
        };
    }

    // Normalise to (0, 0) and transform to the requested direction.
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut include = |x0: f64, y0: f64, x1: f64, y1: f64| {
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    };
    for v in 0..total {
        if work.is_border(v) {
            continue;
        }
        include(
            xs[v] - work.width[v] / 2.0,
            ys[v] - work.height[v] / 2.0,
            xs[v] + work.width[v] / 2.0,
            ys[v] + work.height[v] / 2.0,
        );
    }
    for rect in &cluster_rects {
        if rect.width > 0.0 || rect.height > 0.0 {
            include(rect.x, rect.y, rect.right(), rect.bottom());
        }
    }
    for (i, edge) in routed.iter().enumerate() {
        for p in &edge.points {
            include(p.x, p.y, p.x, p.y);
        }
        if let (Some(p), Some((lw, lh))) = (edge.label, graph.edges[i].label) {
            let (lw, lh) = if horizontal { (lh, lw) } else { (lw, lh) };
            include(
                p.x - lw / 2.0,
                p.y - lh / 2.0,
                p.x + lw / 2.0,
                p.y + lh / 2.0,
            );
        }
    }
    if !min_x.is_finite() {
        return LayoutResult {
            nodes: vec![Point::default(); n],
            edges: routed,
            clusters: cluster_rects,
            ..LayoutResult::default()
        };
    }
    let tb_width = max_x - min_x;
    let tb_height = max_y - min_y;
    let transform = |p: Point| -> Point {
        let x = p.x - min_x;
        let y = p.y - min_y;
        match options.direction {
            Direction::TopBottom => Point::new(x, y),
            Direction::BottomTop => Point::new(x, tb_height - y),
            Direction::LeftRight => Point::new(y, x),
            Direction::RightLeft => Point::new(tb_height - y, x),
        }
    };
    let transform_rect = |r: Rect| -> Rect {
        let a = transform(Point::new(r.x, r.y));
        let b = transform(Point::new(r.right(), r.bottom()));
        Rect::new(
            a.x.min(b.x),
            a.y.min(b.y),
            (a.x - b.x).abs(),
            (a.y - b.y).abs(),
        )
    };
    let nodes = (0..n)
        .map(|v| transform(Point::new(xs[v], ys[v])))
        .collect();
    for edge in &mut routed {
        for p in &mut edge.points {
            *p = transform(*p);
        }
        edge.label = edge.label.map(transform);
    }
    let clusters = cluster_rects
        .into_iter()
        .map(|r| if r.width > 0.0 { transform_rect(r) } else { r })
        .collect();
    let (width, height) = if horizontal {
        (tb_height, tb_width)
    } else {
        (tb_width, tb_height)
    };
    LayoutResult {
        nodes,
        edges: routed,
        clusters,
        width,
        height,
        layers: work.rank[..n].to_vec(),
        orders: order[..n].to_vec(),
    }
}

fn cluster_depths(parent: &[Option<usize>]) -> Vec<usize> {
    (0..parent.len())
        .map(|c| {
            let mut depth = 1;
            let mut current = parent[c];
            while let Some(p) = current {
                depth += 1;
                if depth > parent.len() + 1 {
                    break;
                }
                current = parent[p];
            }
            depth
        })
        .collect()
}

fn cluster_vertical_extra(
    work: &Work,
    clusters: &[LayoutCluster],
    span: &[Option<(usize, usize)>],
    max_rank: usize,
    options: &LayoutOptions,
    horizontal: bool,
) -> (Vec<f64>, Vec<f64>) {
    let mut top = vec![0.0f64; max_rank + 1];
    let mut bottom = vec![0.0f64; max_rank + 1];
    for v in 0..work.width.len() {
        if work.is_border(v) {
            continue;
        }
        let r = work.rank[v];
        let mut t = 0.0;
        let mut b = 0.0;
        let mut current = work.cluster[v];
        let mut guard = 0;
        while let Some(c) = current {
            if let Some((lo, hi)) = span[c] {
                let title = if horizontal {
                    clusters[c].title_width
                } else {
                    clusters[c].title_height
                };
                if lo == r {
                    t += options.cluster_pad + title;
                }
                if hi == r {
                    b += options.cluster_pad;
                }
            }
            current = work.cluster_parent[c];
            guard += 1;
            if guard > clusters.len() {
                break;
            }
        }
        top[r] = top[r].max(t);
        bottom[r] = bottom[r].max(b);
    }
    (top, bottom)
}

/// Reverse DFS back edges (iterative, in node then edge order). Returns per-edge flags.
fn break_cycles(n: usize, edges: &[LayoutEdge], valid: &[usize]) -> Vec<bool> {
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &i in valid {
        out[edges[i].from].push(i);
    }
    let mut reversed = vec![false; edges.len()];
    let mut state = vec![0u8; n]; // 0 new, 1 on stack, 2 done
    for start in 0..n {
        if state[start] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        state[start] = 1;
        while let Some(&mut (v, ref mut next)) = stack.last_mut() {
            if *next < out[v].len() {
                let edge = out[v][*next];
                *next += 1;
                let w = edges[edge].to;
                match state[w] {
                    0 => {
                        state[w] = 1;
                        stack.push((w, 0));
                    }
                    1 => reversed[edge] = true,
                    _ => {}
                }
            } else {
                state[v] = 2;
                stack.pop();
            }
        }
    }
    reversed
}

/// Rank nodes with network simplex, per weakly connected component, normalised to 0.
fn network_simplex_ranks(
    n: usize,
    edges: &BTreeMap<(usize, usize), (usize, f64)>,
    max_pivots: usize,
) -> Vec<usize> {
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(u, v) in edges.keys() {
        adjacency[u].push(v);
        adjacency[v].push(u);
    }
    let mut component = vec![usize::MAX; n];
    let mut ranks = vec![0usize; n];
    for start in 0..n {
        if component[start] != usize::MAX {
            continue;
        }
        let mut members = vec![start];
        component[start] = start;
        let mut index = 0;
        while index < members.len() {
            let v = members[index];
            index += 1;
            for &w in &adjacency[v] {
                if component[w] == usize::MAX {
                    component[w] = start;
                    members.push(w);
                }
            }
        }
        members.sort_unstable();
        let local: BTreeMap<usize, usize> =
            members.iter().enumerate().map(|(i, &v)| (v, i)).collect();
        let local_edges: Vec<(usize, usize, i64, f64)> = edges
            .iter()
            .filter(|((u, _), _)| local.contains_key(u))
            .map(|(&(u, v), &(len, weight))| {
                (
                    local[&u],
                    local[&v],
                    i64::try_from(len).unwrap_or(2),
                    weight,
                )
            })
            .collect();
        let mut simplex = Simplex::new(members.len(), local_edges);
        simplex.run(max_pivots);
        let min = simplex.rank.iter().copied().min().unwrap_or(0);
        for (i, &v) in members.iter().enumerate() {
            ranks[v] = usize::try_from(simplex.rank[i] - min).unwrap_or(0);
        }
    }
    ranks
}

struct Simplex {
    n: usize,
    edges: Vec<(usize, usize, i64, f64)>,
    incident: Vec<Vec<usize>>,
    rank: Vec<i64>,
    in_tree: Vec<bool>,
    cut: Vec<f64>,
    low: Vec<usize>,
    lim: Vec<usize>,
    parent_edge: Vec<Option<usize>>,
}

impl Simplex {
    fn new(n: usize, edges: Vec<(usize, usize, i64, f64)>) -> Self {
        let mut incident = vec![Vec::new(); n];
        for (i, &(u, v, _, _)) in edges.iter().enumerate() {
            incident[u].push(i);
            incident[v].push(i);
        }
        let m = edges.len();
        Self {
            n,
            edges,
            incident,
            rank: vec![0; n],
            in_tree: vec![false; m],
            cut: vec![0.0; m],
            low: vec![0; n],
            lim: vec![0; n],
            parent_edge: vec![None; n],
        }
    }

    fn slack(&self, e: usize) -> i64 {
        let (u, v, len, _) = self.edges[e];
        self.rank[v] - self.rank[u] - len
    }

    fn other(&self, e: usize, v: usize) -> usize {
        let (a, b, _, _) = self.edges[e];
        if a == v { b } else { a }
    }

    fn longest_path(&mut self) {
        // Kahn order on the DAG, then assign from sinks upward: rank(u) = min(rank(v) - len).
        let mut indegree = vec![0usize; self.n];
        for &(_, v, _, _) in &self.edges {
            indegree[v] += 1;
        }
        let mut queue: Vec<usize> = (0..self.n).filter(|&v| indegree[v] == 0).collect();
        let mut topo = Vec::with_capacity(self.n);
        let mut head = 0;
        while head < queue.len() {
            let v = queue[head];
            head += 1;
            topo.push(v);
            for &e in &self.incident[v] {
                let (a, b, _, _) = self.edges[e];
                if a == v {
                    indegree[b] -= 1;
                    if indegree[b] == 0 {
                        queue.push(b);
                    }
                }
            }
        }
        let mut assigned = vec![false; self.n];
        for &v in topo.iter().rev() {
            let mut best: Option<i64> = None;
            for &e in &self.incident[v] {
                let (a, b, len, _) = self.edges[e];
                if a == v && assigned[b] {
                    let candidate = self.rank[b] - len;
                    best = Some(best.map_or(candidate, |x: i64| x.min(candidate)));
                }
            }
            self.rank[v] = best.unwrap_or(0);
            assigned[v] = true;
        }
    }

    #[allow(clippy::many_single_char_names, clippy::needless_range_loop)] // Graph notation; ranks shift by node index.
    fn feasible_tree(&mut self) {
        if self.n == 0 {
            return;
        }
        let mut in_tree_node = vec![false; self.n];
        in_tree_node[0] = true;
        let mut size = 1;
        let mut guard = 0;
        loop {
            // Grow along tight edges.
            let mut stack: Vec<usize> = (0..self.n).filter(|&v| in_tree_node[v]).collect();
            while let Some(v) = stack.pop() {
                for &e in &self.incident[v].clone() {
                    let w = self.other(e, v);
                    if !in_tree_node[w] && self.slack(e) == 0 {
                        in_tree_node[w] = true;
                        self.in_tree[e] = true;
                        size += 1;
                        stack.push(w);
                    }
                }
            }
            if size >= self.n {
                break;
            }
            guard += 1;
            if guard > self.n * 2 + 8 {
                break;
            }
            // Find the minimum-slack edge with exactly one end in the tree.
            let mut best: Option<(i64, usize)> = None;
            for (e, &(u, v, _, _)) in self.edges.iter().enumerate() {
                if in_tree_node[u] != in_tree_node[v] {
                    let s = self.slack(e);
                    if best.is_none_or(|(b, _)| s < b) {
                        best = Some((s, e));
                    }
                }
            }
            let Some((min_slack, e)) = best else { break };
            let (u, _, _, _) = self.edges[e];
            let delta = if in_tree_node[u] {
                min_slack
            } else {
                -min_slack
            };
            for v in 0..self.n {
                if in_tree_node[v] {
                    self.rank[v] += delta;
                }
            }
        }
    }

    fn tree_neighbors(&self, v: usize) -> impl Iterator<Item = usize> + '_ {
        self.incident[v]
            .iter()
            .copied()
            .filter(|&e| self.in_tree[e])
    }

    fn init_low_lim(&mut self) {
        if self.n == 0 {
            return;
        }
        let mut visited = vec![false; self.n];
        let mut next_lim = 1;
        // Iterative DFS from node 0 assigning low / lim in postorder.
        let mut stack: Vec<(usize, usize, usize)> = vec![(0, 0, next_lim)];
        visited[0] = true;
        self.parent_edge[0] = None;
        while let Some(&mut (v, ref mut cursor, low)) = stack.last_mut() {
            let tree: Vec<usize> = self.tree_neighbors(v).collect();
            if *cursor < tree.len() {
                let e = tree[*cursor];
                *cursor += 1;
                let w = self.other(e, v);
                if !visited[w] {
                    visited[w] = true;
                    self.parent_edge[w] = Some(e);
                    stack.push((w, 0, next_lim));
                }
            } else {
                self.low[v] = low;
                self.lim[v] = next_lim;
                next_lim += 1;
                stack.pop();
            }
        }
    }

    fn postorder(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.n).collect();
        order.sort_by_key(|&v| self.lim[v]);
        order
    }

    fn init_cut_values(&mut self) {
        let order = self.postorder();
        for &v in &order {
            if let Some(e) = self.parent_edge[v] {
                self.cut[e] = self.calc_cut_value(v, e);
            }
        }
    }

    fn calc_cut_value(&self, child: usize, tree_edge: usize) -> f64 {
        let parent = self.other(tree_edge, child);
        let child_is_tail = self.edges[tree_edge].0 == child;
        let mut cut = self.edges[tree_edge].3;
        for &e in &self.incident[child] {
            if e == tree_edge {
                continue;
            }
            let (a, b, _, weight) = self.edges[e];
            let is_out = a == child;
            let other = if is_out { b } else { a };
            if other == parent {
                continue;
            }
            let points_to_head = is_out == child_is_tail;
            cut += if points_to_head { weight } else { -weight };
            if self.in_tree[e] {
                let other_cut = self.cut[e];
                cut += if points_to_head {
                    -other_cut
                } else {
                    other_cut
                };
            }
        }
        cut
    }

    fn is_descendant(&self, v: usize, root: usize) -> bool {
        self.low[root] <= self.low[v] && self.lim[v] <= self.lim[root]
    }

    fn run(&mut self, max_pivots: usize) {
        if self.n <= 1 || self.edges.is_empty() {
            return;
        }
        self.longest_path();
        self.feasible_tree();
        self.init_low_lim();
        self.init_cut_values();
        for _ in 0..max_pivots {
            let Some(leave) =
                (0..self.edges.len()).find(|&e| self.in_tree[e] && self.cut[e] < -1e-9)
            else {
                break;
            };
            let (v, w, _, _) = self.edges[leave];
            let (tail, flip) = if self.lim[v] > self.lim[w] {
                (w, true)
            } else {
                (v, false)
            };
            let mut enter: Option<(i64, usize)> = None;
            for (e, &(a, b, _, _)) in self.edges.iter().enumerate() {
                if e == leave {
                    continue;
                }
                if flip == self.is_descendant(a, tail) && flip != self.is_descendant(b, tail) {
                    let s = self.slack(e);
                    if enter.is_none_or(|(best, _)| s < best) {
                        enter = Some((s, e));
                    }
                }
            }
            let Some((_, enter)) = enter else { break };
            self.in_tree[leave] = false;
            self.in_tree[enter] = true;
            self.init_low_lim();
            self.init_cut_values();
            self.update_ranks();
        }
    }

    fn update_ranks(&mut self) {
        let mut order: Vec<usize> = (0..self.n).collect();
        // Preorder: parents before children (descending lim within subtree order works
        // because a parent's lim exceeds its descendants'; sort by -lim gives root first and
        // every parent before its children).
        order.sort_by_key(|&v| std::cmp::Reverse(self.lim[v]));
        for &v in &order {
            if let Some(e) = self.parent_edge[v] {
                let parent = self.other(e, v);
                let (a, _, len, _) = self.edges[e];
                self.rank[v] = if a == v {
                    self.rank[parent] - len
                } else {
                    self.rank[parent] + len
                };
            }
        }
    }
}

fn initial_order(work: &Work, max_rank: usize) -> Vec<Vec<usize>> {
    let total = work.width.len();
    let mut layers = vec![Vec::new(); max_rank + 1];
    let mut visited = vec![false; total];
    let mut starts: Vec<usize> = (0..total).collect();
    starts.sort_by_key(|&v| (work.rank[v], v));
    for start in starts {
        if visited[start] {
            continue;
        }
        let mut stack = vec![start];
        while let Some(v) = stack.pop() {
            if visited[v] {
                continue;
            }
            visited[v] = true;
            layers[work.rank[v]].push(v);
            for &w in work.succ[v].iter().rev() {
                if !visited[w] {
                    stack.push(w);
                }
            }
        }
    }
    layers
}

fn position_keys(layer: &[usize], total: usize) -> Vec<f64> {
    let mut keys = vec![0.0; total];
    for (i, &v) in layer.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)] // Layer sizes are small.
        let key = i as f64;
        keys[v] = key;
    }
    keys
}

/// Sort a layer by `keys`, keeping cluster members contiguous (recursively) and each cluster's
/// border dummies at its ends. Ties keep the current order.
fn sort_layer(work: &Work, layer: &[usize], keys: &[f64]) -> Vec<usize> {
    sort_layer_with(work, layer, keys, None)
}

fn sort_layer_with(
    work: &Work,
    layer: &[usize],
    keys: &[f64],
    cluster_rank: Option<&[f64]>,
) -> Vec<usize> {
    let current: BTreeMap<usize, usize> = layer.iter().enumerate().map(|(i, &v)| (v, i)).collect();
    sort_group(work, None, layer.to_vec(), keys, &current, 0, cluster_rank)
}

/// Give sibling clusters the same relative order in every layer (so their boxes can be
/// aligned), ranking clusters by the mean relative position of their members.
fn unify_cluster_order(work: &Work, layers: &mut [Vec<usize>]) {
    let clusters = work.cluster_parent.len();
    if clusters == 0 {
        return;
    }
    let mut sum = vec![0.0f64; clusters];
    let mut count = vec![0.0f64; clusters];
    for layer in layers.iter() {
        #[allow(clippy::cast_precision_loss)] // Layer sizes are small.
        let len = layer.len().max(1) as f64;
        for (i, &v) in layer.iter().enumerate() {
            if work.is_border(v) {
                continue;
            }
            let mut current = work.cluster[v];
            let mut guard = 0;
            while let Some(c) = current {
                #[allow(clippy::cast_precision_loss)] // Orders are small.
                let position = i as f64 / len;
                sum[c] += position;
                count[c] += 1.0;
                current = work.cluster_parent[c];
                guard += 1;
                if guard > clusters {
                    break;
                }
            }
        }
    }
    let rank: Vec<f64> = (0..clusters)
        .map(|c| {
            if count[c] > 0.0 {
                sum[c] / count[c]
            } else {
                0.5
            }
        })
        .collect();
    let total = work.width.len();
    for layer in layers.iter_mut() {
        let keys = position_keys(layer, total);
        *layer = sort_layer_with(work, layer, &keys, Some(&rank));
    }
}

fn path_child(work: &Work, group: Option<usize>, cluster: Option<usize>) -> Option<usize> {
    // The child of `group` on the path from `cluster` up to `group`.
    let mut current = cluster;
    let mut guard = 0;
    while let Some(c) = current {
        if work.cluster_parent[c] == group {
            return Some(c);
        }
        current = work.cluster_parent[c];
        guard += 1;
        if guard > work.cluster_parent.len() {
            break;
        }
    }
    None
}

fn sort_group(
    work: &Work,
    group: Option<usize>,
    nodes: Vec<usize>,
    keys: &[f64],
    current: &BTreeMap<usize, usize>,
    depth: usize,
    cluster_rank: Option<&[f64]>,
) -> Vec<usize> {
    enum Entry {
        Node(usize),
        Cluster(usize, Vec<usize>),
    }
    if depth > work.cluster_parent.len() + 1 {
        return nodes;
    }
    let mut direct = Vec::new();
    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for v in nodes {
        if work.cluster[v] == group {
            direct.push(v);
        } else if let Some(child) = path_child(work, group, work.cluster[v]) {
            children.entry(child).or_default().push(v);
        } else {
            direct.push(v);
        }
    }
    let mut entries: Vec<(f64, usize, Entry)> = Vec::new();
    for v in direct {
        let key = match work.kind[v] {
            Kind::BorderLeft => f64::NEG_INFINITY,
            Kind::BorderRight => f64::INFINITY,
            _ => keys[v],
        };
        entries.push((key, current[&v], Entry::Node(v)));
    }
    for (child, members) in children {
        let inner: Vec<f64> = members
            .iter()
            .filter(|&&v| !work.is_border(v))
            .map(|&v| keys[v])
            .collect();
        #[allow(clippy::cast_precision_loss)] // Member counts are small.
        let key = if inner.is_empty() {
            members.iter().map(|&v| keys[v]).sum::<f64>() / members.len().max(1) as f64
        } else {
            inner.iter().sum::<f64>() / inner.len() as f64
        };
        let first = members.iter().map(|v| current[v]).min().unwrap_or(0);
        entries.push((key, first, Entry::Cluster(child, members)));
    }
    entries.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    if let Some(rank) = cluster_rank {
        // Keep node slots; permute the cluster slots into the global cluster order.
        let slots: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.2, Entry::Cluster(..)))
            .map(|(i, _)| i)
            .collect();
        let mut blocks: Vec<(f64, usize, Entry)> = Vec::new();
        for &slot in slots.iter().rev() {
            blocks.push(entries.remove(slot));
        }
        blocks.sort_by(|a, b| {
            let key = |e: &Entry| match e {
                Entry::Cluster(c, _) => rank.get(*c).copied().unwrap_or(0.0),
                Entry::Node(_) => 0.0,
            };
            key(&a.2).total_cmp(&key(&b.2)).then(a.1.cmp(&b.1))
        });
        for (slot, block) in slots.into_iter().zip(blocks) {
            entries.insert(slot, block);
        }
    }
    let mut out = Vec::new();
    for (_, _, entry) in entries {
        match entry {
            Entry::Node(v) => out.push(v),
            Entry::Cluster(child, members) => {
                out.extend(sort_group(
                    work,
                    Some(child),
                    members,
                    keys,
                    current,
                    depth + 1,
                    cluster_rank,
                ));
            }
        }
    }
    out
}

fn count_crossings(work: &Work, layers: &[Vec<usize>], order: &[usize]) -> usize {
    let mut total = 0;
    for r in 0..layers.len().saturating_sub(1) {
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for &u in &layers[r] {
            for &v in &work.succ[u] {
                if work.rank[v] == r + 1 {
                    pairs.push((order[u], order[v]));
                }
            }
        }
        pairs.sort_unstable();
        // Count inversions of the second coordinate with a Fenwick tree.
        let size = layers[r + 1].len() + 1;
        let mut tree = vec![0usize; size + 1];
        for (seen, &(_, v)) in pairs.iter().enumerate() {
            // Number already inserted with position > v.
            let mut i = v + 1;
            let mut not_greater = 0;
            while i > 0 {
                not_greater += tree[i];
                i &= i - 1;
            }
            total += seen - not_greater;
            let mut i = v + 1;
            while i <= size {
                tree[i] += 1;
                i += i.isolate_lowest_one();
            }
        }
    }
    total
}

fn reduce_crossings(
    work: &Work,
    mut layers: Vec<Vec<usize>>,
    max_sweeps: usize,
) -> Vec<Vec<usize>> {
    let total = work.width.len();
    let mut order = vec![0usize; total];
    let refresh = |layers: &[Vec<usize>], order: &mut [usize]| {
        for layer in layers {
            for (i, &v) in layer.iter().enumerate() {
                order[v] = i;
            }
        }
    };
    refresh(&layers, &mut order);
    let mut best = layers.clone();
    let mut best_crossings = count_crossings(work, &layers, &order);
    let mut stale = 0;
    for sweep in 0..max_sweeps {
        if best_crossings == 0 {
            break;
        }
        let down = sweep % 2 == 0;
        let ranks: Vec<usize> = if down {
            (1..layers.len()).collect()
        } else {
            (0..layers.len().saturating_sub(1)).rev().collect()
        };
        for r in ranks {
            let mut keys = vec![0.0; total];
            for (i, &v) in layers[r].iter().enumerate() {
                let neighbors = if down { &work.pred[v] } else { &work.succ[v] };
                let mut sum = 0.0;
                let mut weight = 0.0;
                for &w in neighbors {
                    let edge_weight = if down {
                        work.weight.get(&(w, v))
                    } else {
                        work.weight.get(&(v, w))
                    }
                    .copied()
                    .unwrap_or(1.0);
                    #[allow(clippy::cast_precision_loss)] // Orders are small.
                    let position = order[w] as f64;
                    sum = position.mul_add(edge_weight, sum);
                    weight += edge_weight;
                }
                #[allow(clippy::cast_precision_loss)] // Orders are small.
                let fallback = i as f64;
                keys[v] = if weight > 0.0 { sum / weight } else { fallback };
            }
            layers[r] = sort_layer(work, &layers[r], &keys);
            for (i, &v) in layers[r].iter().enumerate() {
                order[v] = i;
            }
        }
        transpose(work, &mut layers, &mut order);
        let crossings = count_crossings(work, &layers, &order);
        if crossings < best_crossings {
            best_crossings = crossings;
            best.clone_from(&layers);
            stale = 0;
        } else {
            stale += 1;
            if stale >= 4 {
                break;
            }
        }
    }
    best
}

fn pair_crossings(work: &Work, order: &[usize], a: usize, b: usize) -> usize {
    let mut count = 0;
    for neighbors in [
        (&work.pred[a], &work.pred[b]),
        (&work.succ[a], &work.succ[b]),
    ] {
        for &na in neighbors.0 {
            for &nb in neighbors.1 {
                if order[na] > order[nb] && work.rank[na] == work.rank[nb] {
                    count += 1;
                }
            }
        }
    }
    count
}

fn transpose(work: &Work, layers: &mut [Vec<usize>], order: &mut [usize]) {
    for _ in 0..8 {
        let mut improved = false;
        for layer in layers.iter_mut() {
            for i in 0..layer.len().saturating_sub(1) {
                let (a, b) = (layer[i], layer[i + 1]);
                if work.cluster[a] != work.cluster[b] || work.is_border(a) || work.is_border(b) {
                    continue;
                }
                let before = pair_crossings(work, order, a, b);
                let after = pair_crossings(work, order, b, a);
                if after < before {
                    layer.swap(i, i + 1);
                    order[a] = i + 1;
                    order[b] = i;
                    improved = true;
                }
            }
        }
        if !improved {
            break;
        }
    }
}

/// Brandes–Köpf horizontal coordinate assignment (after dagre's formulation).
#[allow(clippy::too_many_lines)] // Four alignments, compaction and balancing in one place.
fn brandes_kopf(
    work: &Work,
    layers: &[Vec<usize>],
    order: &[usize],
    options: &LayoutOptions,
) -> Vec<f64> {
    let total = work.width.len();
    if total == 0 {
        return Vec::new();
    }
    // Type-1 conflicts: non-inner segments crossing inner (dummy–dummy) segments.
    let mut conflicts: std::collections::BTreeSet<(usize, usize)> =
        std::collections::BTreeSet::new();
    for r in 1..layers.len() {
        let prev_len = layers[r - 1].len();
        let layer = &layers[r];
        let mut k0 = 0;
        let mut scan = 0;
        for (i, &v) in layer.iter().enumerate() {
            let inner = if work.is_dummyish(v) {
                work.pred[v].iter().copied().find(|&u| work.is_dummyish(u))
            } else {
                None
            };
            let k1 = inner.map_or(prev_len, |w| order[w]);
            if inner.is_some() || i + 1 == layer.len() {
                for &scan_node in &layer[scan..=i] {
                    for &u in &work.pred[scan_node] {
                        let pos = order[u];
                        if (pos < k0 || k1 < pos)
                            && !(work.is_dummyish(u) && work.is_dummyish(scan_node))
                        {
                            conflicts.insert((u.min(scan_node), u.max(scan_node)));
                        }
                    }
                }
                scan = i + 1;
                k0 = k1;
            }
        }
    }

    let mut results: Vec<Vec<f64>> = Vec::new();
    for vertical_up in [true, false] {
        for left in [true, false] {
            let mut adjusted: Vec<Vec<usize>> = if vertical_up {
                layers.to_vec()
            } else {
                layers.iter().rev().cloned().collect()
            };
            if !left {
                for layer in &mut adjusted {
                    layer.reverse();
                }
            }
            let mut pos = vec![0usize; total];
            for layer in &adjusted {
                for (i, &v) in layer.iter().enumerate() {
                    pos[v] = i;
                }
            }
            let mut root: Vec<usize> = (0..total).collect();
            let mut align: Vec<usize> = (0..total).collect();
            for layer in &adjusted {
                let mut prev_idx: isize = -1;
                for &v in layer {
                    let mut ws: Vec<usize> = if vertical_up {
                        work.pred[v].clone()
                    } else {
                        work.succ[v].clone()
                    };
                    if ws.is_empty() {
                        continue;
                    }
                    ws.sort_by_key(|&w| pos[w]);
                    ws.dedup();
                    #[allow(clippy::cast_precision_loss)] // Neighbour counts are small.
                    let mid = (ws.len() - 1) as f64 / 2.0;
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    // Small, non-negative.
                    let (lo, hi) = (mid.floor() as usize, mid.ceil() as usize);
                    for &w in &ws[lo..=hi] {
                        let w_pos = isize::try_from(pos[w]).unwrap_or(isize::MAX);
                        if align[v] == v
                            && prev_idx < w_pos
                            && !conflicts.contains(&(v.min(w), v.max(w)))
                        {
                            align[w] = v;
                            root[v] = root[w];
                            align[v] = root[v];
                            prev_idx = w_pos;
                        }
                    }
                }
            }
            let mut xs = horizontal_compaction(work, &adjusted, &root, !left, options);
            if !left {
                for x in &mut xs {
                    *x = -*x;
                }
            }
            results.push(xs);
        }
    }

    // Align to the narrowest layout and balance.
    let real: Vec<usize> = (0..total).collect();
    let width_of = |xs: &[f64]| {
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        for &v in &real {
            min = min.min(xs[v] - work.width[v] / 2.0);
            max = max.max(xs[v] + work.width[v] / 2.0);
        }
        (min, max)
    };
    let smallest = (0..results.len())
        .min_by(|&a, &b| {
            let (amin, amax) = width_of(&results[a]);
            let (bmin, bmax) = width_of(&results[b]);
            (amax - amin).total_cmp(&(bmax - bmin))
        })
        .unwrap_or(0);
    let (target_min, target_max) = {
        let xs = &results[smallest];
        (
            xs.iter().copied().fold(f64::INFINITY, f64::min),
            xs.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        )
    };
    for (index, xs) in results.iter_mut().enumerate() {
        if index == smallest {
            continue;
        }
        let left = index % 2 == 0;
        let delta = if left {
            target_min - xs.iter().copied().fold(f64::INFINITY, f64::min)
        } else {
            target_max - xs.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        };
        for x in xs.iter_mut() {
            *x += delta;
        }
    }
    let mut out = vec![0.0; total];
    for v in 0..total {
        let mut values = [results[0][v], results[1][v], results[2][v], results[3][v]];
        values.sort_by(f64::total_cmp);
        out[v] = f64::midpoint(values[1], values[2]);
    }
    // Balancing can violate separation, and Brandes–Köpf need not align a cluster's border
    // dummies across layers. Align each cluster's borders to its rightmost ones and restore
    // separation by pushing right, until stable: every move is rightward, so this converges
    // and leaves cluster boxes that no other node overlaps.
    let mut borders: BTreeMap<(usize, bool), Vec<usize>> = BTreeMap::new();
    for v in 0..total {
        if let (Some(c), true) = (work.cluster[v], work.is_border(v)) {
            borders
                .entry((c, work.kind[v] == Kind::BorderLeft))
                .or_default()
                .push(v);
        }
    }
    for _ in 0..(4 * work.cluster_parent.len() + 8) {
        let mut changed = false;
        for layer in layers {
            for i in 1..layer.len() {
                let (u, v) = (layer[i - 1], layer[i]);
                let need = work.separation(u, v, options);
                if out[v] - out[u] < need - 1e-6 {
                    out[v] = out[u] + need;
                    changed = true;
                }
            }
        }
        for members in borders.values() {
            let max = members
                .iter()
                .map(|&v| out[v])
                .fold(f64::NEG_INFINITY, f64::max);
            for &v in members {
                if out[v] < max - 1e-6 {
                    out[v] = max;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    out
}

fn horizontal_compaction(
    work: &Work,
    layers: &[Vec<usize>],
    root: &[usize],
    reverse_sep: bool,
    options: &LayoutOptions,
) -> Vec<f64> {
    let total = work.width.len();
    // Block graph: edges between roots of adjacent nodes with the required separation.
    let mut block_edges: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    for layer in layers {
        for pair in layer.windows(2) {
            let (u, v) = (pair[0], pair[1]);
            let sep = if reverse_sep {
                work.separation(v, u, options)
            } else {
                work.separation(u, v, options)
            };
            let key = (root[u], root[v]);
            let entry = block_edges.entry(key).or_insert(0.0);
            *entry = entry.max(sep);
        }
    }
    let mut blocks: Vec<usize> = (0..total).filter(|&v| root[v] == v).collect();
    blocks.sort_unstable();
    let mut indegree: BTreeMap<usize, usize> = blocks.iter().map(|&b| (b, 0)).collect();
    let mut out_edges: BTreeMap<usize, Vec<(usize, f64)>> = BTreeMap::new();
    let mut in_edges: BTreeMap<usize, Vec<(usize, f64)>> = BTreeMap::new();
    for (&(a, b), &sep) in &block_edges {
        if a == b {
            continue;
        }
        out_edges.entry(a).or_default().push((b, sep));
        in_edges.entry(b).or_default().push((a, sep));
        *indegree.entry(b).or_insert(0) += 1;
    }
    let mut queue: Vec<usize> = blocks
        .iter()
        .copied()
        .filter(|b| indegree[b] == 0)
        .collect();
    let mut topo = Vec::with_capacity(blocks.len());
    let mut head = 0;
    while head < queue.len() {
        let b = queue[head];
        head += 1;
        topo.push(b);
        if let Some(edges) = out_edges.get(&b) {
            for &(next, _) in edges {
                if let Some(d) = indegree.get_mut(&next) {
                    *d -= 1;
                    if *d == 0 {
                        queue.push(next);
                    }
                }
            }
        }
    }
    if topo.len() < blocks.len() {
        // Defensive: a cycle should not happen; append the rest in id order.
        let seen: std::collections::BTreeSet<usize> = topo.iter().copied().collect();
        topo.extend(blocks.iter().copied().filter(|b| !seen.contains(b)));
    }
    let mut xs: BTreeMap<usize, f64> = BTreeMap::new();
    for &b in &topo {
        let x = in_edges.get(&b).map_or(0.0, |edges| {
            edges
                .iter()
                .map(|&(a, sep)| xs.get(&a).copied().unwrap_or(0.0) + sep)
                .fold(0.0, f64::max)
        });
        xs.insert(b, x);
    }
    let border_blocked = if reverse_sep {
        Kind::BorderLeft
    } else {
        Kind::BorderRight
    };
    for &b in topo.iter().rev() {
        let Some(edges) = out_edges.get(&b) else {
            continue;
        };
        let min = edges
            .iter()
            .map(|&(next, sep)| xs.get(&next).copied().unwrap_or(0.0) - sep)
            .fold(f64::INFINITY, f64::min);
        if min.is_finite() && work.kind[b] != border_blocked {
            let current = xs.get(&b).copied().unwrap_or(0.0);
            xs.insert(b, current.max(min));
        }
    }
    (0..total)
        .map(|v| xs.get(&root[v]).copied().unwrap_or(0.0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(w: f64, h: f64) -> LayoutNode {
        LayoutNode {
            width: w,
            height: h,
            cluster: None,
        }
    }

    #[test]
    fn chain_ranks_increase() {
        let graph = LayoutGraph {
            nodes: vec![node(10.0, 10.0); 3],
            edges: vec![LayoutEdge::new(0, 1), LayoutEdge::new(1, 2)],
            clusters: Vec::new(),
        };
        let result = layout(&graph, &LayoutOptions::default());
        assert!(result.nodes[0].y < result.nodes[1].y);
        assert!(result.nodes[1].y < result.nodes[2].y);
        assert!((result.nodes[0].x - result.nodes[2].x).abs() < 1e-6);
    }

    #[test]
    fn cycles_and_self_loops_do_not_panic() {
        let graph = LayoutGraph {
            nodes: vec![node(10.0, 10.0); 3],
            edges: vec![
                LayoutEdge::new(0, 1),
                LayoutEdge::new(1, 2),
                LayoutEdge::new(2, 0),
                LayoutEdge::new(1, 1),
            ],
            clusters: Vec::new(),
        };
        let result = layout(&graph, &LayoutOptions::default());
        assert!(result.edges[2].reversed);
        assert!(result.edges[3].self_loop);
        assert_eq!(
            result.edges[2].points.first().copied(),
            Some(result.nodes[2])
        );
    }

    #[test]
    fn network_simplex_shortens_long_edges() {
        // a -> b -> c -> d and a -> d: d should sit 3 ranks below a, the extra edge long.
        // e -> d only: e should be pulled down next to d, not left at rank 0.
        let graph = LayoutGraph {
            nodes: vec![node(10.0, 10.0); 5],
            edges: vec![
                LayoutEdge::new(0, 1),
                LayoutEdge::new(1, 2),
                LayoutEdge::new(2, 3),
                LayoutEdge::new(0, 3),
                LayoutEdge::new(4, 3),
            ],
            clusters: Vec::new(),
        };
        let result = layout(&graph, &LayoutOptions::default());
        assert_eq!(result.layers[3], 6);
        assert_eq!(result.layers[4], 4);
    }

    #[test]
    fn clusters_contain_members_and_exclude_others() {
        let mut graph = LayoutGraph {
            nodes: vec![node(20.0, 10.0); 4],
            edges: vec![
                LayoutEdge::new(0, 1),
                LayoutEdge::new(2, 3),
                LayoutEdge::new(0, 3),
            ],
            clusters: vec![LayoutCluster {
                parent: None,
                title_width: 30.0,
                title_height: 12.0,
            }],
        };
        graph.nodes[0].cluster = Some(0);
        graph.nodes[1].cluster = Some(0);
        for direction in [
            Direction::TopBottom,
            Direction::BottomTop,
            Direction::LeftRight,
            Direction::RightLeft,
        ] {
            let options = LayoutOptions {
                direction,
                ..LayoutOptions::default()
            };
            let result = layout(&graph, &options);
            let rect = result.clusters[0];
            for v in 0..4 {
                let r = Rect::centered(result.nodes[v], 20.0, 10.0);
                let inside = r.x >= rect.x - 1e-6
                    && r.right() <= rect.right() + 1e-6
                    && r.y >= rect.y - 1e-6
                    && r.bottom() <= rect.bottom() + 1e-6;
                assert_eq!(
                    inside,
                    v < 2,
                    "{direction:?} node {v} {r:?} cluster {rect:?}"
                );
            }
        }
    }
}
