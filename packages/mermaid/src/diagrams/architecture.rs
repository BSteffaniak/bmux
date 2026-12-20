//! Architecture diagrams (`architecture-beta`): AST, parser, and a grid layout driven by the
//! port sides named on each edge (`a:R -- L:b` puts `b` to the right of `a`).
//!
//! There are no icon packs: a service's icon is shown as its name in brackets above the
//! title.

#[cfg(feature = "layout")]
use std::collections::BTreeMap;
use std::collections::BTreeSet;

#[cfg(feature = "layout")]
use crate::config::{Config, CurveStyle};
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::{LineKind, Marker, NodeShape, Role};
use crate::parse_util::{after_keyword_line, lines_from};
#[cfg(feature = "layout")]
use crate::scene::{ClusterItem, EdgeItem, Item, NodeItem, PlacedLabel, Point, Rect, Scene};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::text::TextRun;
use crate::text::{Label, label_from_raw, sanitize};

/// A side of a service, junction or group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Side {
    /// `L`.
    Left,
    /// `R`.
    Right,
    /// `T`.
    Top,
    /// `B`.
    Bottom,
}

impl Side {
    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "L" => Self::Left,
            "R" => Self::Right,
            "T" => Self::Top,
            "B" => Self::Bottom,
            _ => return None,
        })
    }

    /// Whether this is the top or bottom side.
    #[must_use]
    pub const fn is_vertical(self) -> bool {
        matches!(self, Self::Top | Self::Bottom)
    }

    /// Grid step from a node towards whatever is attached on this side.
    #[must_use]
    pub const fn step(self) -> (i64, i64) {
        match self {
            Self::Left => (-1, 0),
            Self::Right => (1, 0),
            Self::Top => (0, -1),
            Self::Bottom => (0, 1),
        }
    }
}

/// A `group`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArchGroup {
    /// Id.
    pub id: String,
    /// Icon name (`cloud`, `logos:aws-s3`, ...).
    pub icon: Option<String>,
    /// Title.
    pub title: Option<Label>,
    /// Enclosing group id (`in parent`).
    pub parent: Option<String>,
    /// Source span.
    pub span: Span,
}

/// What a node is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchNodeKind {
    /// A `service` with an optional icon and title.
    Service {
        /// Icon name.
        icon: Option<String>,
        /// Title.
        title: Option<Label>,
    },
    /// A `junction`: a routing point with no outline.
    Junction,
}

/// A service or junction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchNode {
    /// Id.
    pub id: String,
    /// Service or junction.
    pub kind: ArchNodeKind,
    /// Enclosing group id (`in group`).
    pub group: Option<String>,
    /// Source span.
    pub span: Span,
}

/// One end of an edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchEndpoint {
    /// Service or junction id.
    pub id: String,
    /// Side the edge attaches to.
    pub side: Side,
    /// `{group}`: the edge attaches to the node's group boundary instead of the node.
    pub group: bool,
}

/// An edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchEdge {
    /// Left-hand end.
    pub from: ArchEndpoint,
    /// Right-hand end.
    pub to: ArchEndpoint,
    /// `<` before the dashes: an arrowhead at `from`.
    pub arrow_start: bool,
    /// `>` after the dashes: an arrowhead at `to`.
    pub arrow_end: bool,
    /// `-[label]-` text.
    pub label: Option<Label>,
    /// Source span.
    pub span: Span,
}

/// A parsed architecture diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Architecture {
    /// `title`.
    pub title: Option<String>,
    /// Groups in source order.
    pub groups: Vec<ArchGroup>,
    /// Services and junctions in source order.
    pub nodes: Vec<ArchNode>,
    /// Edges in source order.
    pub edges: Vec<ArchEdge>,
}

fn is_id_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '.'
}

/// A parsed `id(icon)[title] in parent`.
type Declaration = (String, Option<String>, Option<Label>, Option<String>);

/// `id(icon)[title] in parent`: returns (id, icon, title, parent).
fn declaration(rest: &str, span: Span, what: &str) -> ParseResult<Declaration> {
    let rest = rest.trim();
    let id_len = rest.find(|c: char| !is_id_char(c)).unwrap_or(rest.len());
    let id = &rest[..id_len];
    if id.is_empty() {
        return Err(ParseError::new(span, format!("`{what}` needs an id"))
            .with_help(format!("write `{what} name(icon)[Title]`")));
    }
    let mut tail = rest[id_len..].trim_start();
    let mut icon = None;
    if let Some(after) = tail.strip_prefix('(') {
        let Some(close) = after.find(')') else {
            return Err(ParseError::new(span, "icon is not closed").with_help("write `(icon)`"));
        };
        icon = Some(sanitize(after[..close].trim()));
        tail = after[close + 1..].trim_start();
    }
    let mut title = None;
    if let Some(after) = tail.strip_prefix('[') {
        let Some(close) = after.rfind(']') else {
            return Err(ParseError::new(span, "title is not closed").with_help("write `[Title]`"));
        };
        title = Some(label_from_raw(&after[..close]));
        tail = after[close + 1..].trim_start();
    }
    let parent = if tail.is_empty() {
        None
    } else if let Some(parent) = tail.strip_prefix("in ").map(str::trim) {
        if parent.is_empty() || !parent.chars().all(is_id_char) {
            return Err(ParseError::new(
                span,
                format!("invalid group id `{parent}`"),
            ));
        }
        Some(parent.to_string())
    } else {
        return Err(ParseError::new(span, format!("unexpected `{tail}`"))
            .with_help(format!("write `{what} id(icon)[Title] in group`")));
    };
    Ok((id.to_string(), icon, title, parent))
}

/// `id{group}:S` (left) or `S:id{group}` (right).
fn endpoint(text: &str, left: bool, span: Span) -> ParseResult<ArchEndpoint> {
    let split = if left {
        text.rsplit_once(':')
    } else {
        text.split_once(':')
    };
    let Some((a, b)) = split else {
        return Err(
            ParseError::new(span, format!("edge end `{text}` needs a side"))
                .with_help("write `a:R -- L:b` (sides are L, R, T and B)"),
        );
    };
    let (node, side) = if left { (a, b) } else { (b, a) };
    let side = Side::parse(side.trim()).ok_or_else(|| {
        ParseError::new(span, format!("unknown side `{side}`")).with_help("sides are L, R, T and B")
    })?;
    let (id, group) = node
        .strip_suffix(concat!("{", "group", "}"))
        .map_or((node, false), |id| (id, true));
    if id.is_empty() || !id.chars().all(is_id_char) {
        return Err(ParseError::new(span, format!("invalid edge end `{text}`")));
    }
    Ok(ArchEndpoint {
        id: id.to_string(),
        side,
        group,
    })
}

fn edge(line: &str, span: Span) -> ParseResult<ArchEdge> {
    let (Some(first), Some(last)) = (
        line.find(char::is_whitespace),
        line.rfind(char::is_whitespace),
    ) else {
        return Err(ParseError::new(span, "edge needs spaces around the arrow")
            .with_help("write `a:R -- L:b`"));
    };
    let arrow = line[first..=last].trim();
    let from = endpoint(&line[..first], true, span)?;
    let to = endpoint(line[last..].trim(), false, span)?;
    let arrow_start = arrow.starts_with('<');
    let arrow_end = arrow.ends_with('>');
    let body = arrow.trim_start_matches('<').trim_end_matches('>');
    let label = if body == "--" {
        None
    } else if let Some(inner) = body.strip_prefix("-[").and_then(|b| b.strip_suffix("]-")) {
        Some(label_from_raw(inner))
    } else {
        return Err(ParseError::new(span, format!("unknown edge `{arrow}`"))
            .with_help("edges are --, -->, <--, <--> or -[label]-"));
    };
    Ok(ArchEdge {
        from,
        to,
        arrow_start,
        arrow_end,
        label,
        span,
    })
}

/// Parse an architecture diagram.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<Architecture> {
    let src = pre.body.as_str();
    let start = after_keyword_line(src, pre.keyword_span.end);
    let mut diagram = Architecture::default();
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for (span, line) in lines_from(src, start) {
        let line = line.trim_end_matches(';').trim();
        let (word, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(w, r)| (w, r));
        let mut claim = |id: &str| -> ParseResult<()> {
            if ids.insert(id.to_string()) {
                Ok(())
            } else {
                Err(ParseError::new(span, format!("id `{id}` is used twice")))
            }
        };
        match word {
            "title" => diagram.title = Some(sanitize(rest.trim())),
            "group" => {
                let (id, icon, title, parent) = declaration(rest, span, "group")?;
                claim(&id)?;
                diagram.groups.push(ArchGroup {
                    id,
                    icon,
                    title,
                    parent,
                    span,
                });
            }
            "service" => {
                let (id, icon, title, group) = declaration(rest, span, "service")?;
                claim(&id)?;
                diagram.nodes.push(ArchNode {
                    id,
                    kind: ArchNodeKind::Service { icon, title },
                    group,
                    span,
                });
            }
            "junction" => {
                let (id, icon, title, group) = declaration(rest, span, "junction")?;
                if icon.is_some() || title.is_some() {
                    return Err(ParseError::new(span, "a junction has no icon or title"));
                }
                claim(&id)?;
                diagram.nodes.push(ArchNode {
                    id,
                    kind: ArchNodeKind::Junction,
                    group,
                    span,
                });
            }
            _ if line.contains("--") || line.contains("-[") => {
                diagram.edges.push(edge(line, span)?);
            }
            _ => {
                return Err(
                    ParseError::new(span, format!("unexpected `{line}`")).with_help(
                        "expected group, service, junction, or an edge such as `a:R -- L:b`",
                    ),
                );
            }
        }
    }
    for group in &diagram.groups {
        if let Some(parent) = &group.parent
            && !diagram.groups.iter().any(|g| &g.id == parent)
        {
            return Err(ParseError::new(
                group.span,
                format!("unknown group `{parent}`"),
            ));
        }
    }
    for node in &diagram.nodes {
        if let Some(group) = &node.group
            && !diagram.groups.iter().any(|g| &g.id == group)
        {
            return Err(ParseError::new(
                node.span,
                format!("unknown group `{group}`"),
            ));
        }
    }
    for edge in &diagram.edges {
        for end in [&edge.from, &edge.to] {
            if !diagram.nodes.iter().any(|n| n.id == end.id) {
                return Err(ParseError::new(
                    edge.span,
                    format!("edge refers to unknown service or junction `{}`", end.id),
                ));
            }
        }
    }
    Ok(diagram)
}

#[cfg(feature = "layout")]
/// Grid position of every node: each edge places its far end one step past the near end's
/// port side, pushed further along that direction past occupied cells; components are laid
/// side by side.
fn grid(diagram: &Architecture) -> Vec<(i64, i64)> {
    let count = diagram.nodes.len();
    let index: BTreeMap<&str, usize> = diagram
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    // Adjacency: (neighbour, (dx, dy) from this node to the neighbour).
    let mut adjacent: Vec<Vec<(usize, (i64, i64))>> = vec![Vec::new(); count];
    for edge in &diagram.edges {
        let (Some(&a), Some(&b)) = (
            index.get(edge.from.id.as_str()),
            index.get(edge.to.id.as_str()),
        ) else {
            continue;
        };
        if a == b {
            continue;
        }
        let (fx, fy) = edge.from.side.step();
        let (tx, ty) = edge.to.side.step();
        // The far side faces back: b's left port means b is right of a.
        let (dx, dy) = match (edge.from.side.is_vertical(), edge.to.side.is_vertical()) {
            (false, false) => (fx, 0),
            (true, true) => (0, fy),
            (false, true) => (fx, -ty),
            (true, false) => (-tx, fy),
        };
        adjacent[a].push((b, (dx, dy)));
        adjacent[b].push((a, (-dx, -dy)));
    }
    let mut position: Vec<Option<(i64, i64)>> = vec![None; count];
    let mut offset_x = 0;
    for root in 0..count {
        if position[root].is_some() {
            continue;
        }
        let mut component = Vec::new();
        let mut local: BTreeSet<(i64, i64)> = BTreeSet::new();
        position[root] = Some((0, 0));
        local.insert((0, 0));
        let mut queue = std::collections::VecDeque::from([root]);
        while let Some(v) = queue.pop_front() {
            component.push(v);
            let Some((x, y)) = position[v] else { continue };
            for &(w, (dx, dy)) in &adjacent[v] {
                if position[w].is_some() {
                    continue;
                }
                let mut k = 1;
                let mut cell = (x + dx * k, y + dy * k);
                while local.contains(&cell) && k < 64 {
                    k += 1;
                    cell = (x + dx * k, y + dy * k);
                }
                if local.contains(&cell) {
                    // Fall back to the first free column to the right.
                    let mut cx = x + 1;
                    while local.contains(&(cx, y)) {
                        cx += 1;
                    }
                    cell = (cx, y);
                }
                position[w] = Some(cell);
                local.insert(cell);
                queue.push_back(w);
            }
        }
        let min_x = local.iter().map(|c| c.0).min().unwrap_or(0);
        let max_x = local.iter().map(|c| c.0).max().unwrap_or(0);
        let min_y = local.iter().map(|c| c.1).min().unwrap_or(0);
        for v in component {
            if let Some((x, y)) = position[v] {
                let cell = (x - min_x + offset_x, y - min_y);
                position[v] = Some(cell);
            }
        }
        offset_x += max_x - min_x + 1;
    }
    position
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect()
}

#[cfg(feature = "layout")]
fn icon_text(icon: &str) -> String {
    let name = icon.rsplit(':').next().unwrap_or(icon);
    format!("[{name}]")
}

#[cfg(feature = "layout")]
/// A group's title, prefixed with its icon name.
fn group_title(group: &ArchGroup) -> Label {
    let mut label = Label::default();
    let mut line = Vec::new();
    if let Some(icon) = &group.icon {
        line.push(TextRun {
            // A no-break space: SVG collapses a plain trailing space between runs.
            text: format!("{}\u{a0}", icon_text(icon)),
            italic: true,
            ..TextRun::default()
        });
    }
    let title = group
        .title
        .clone()
        .unwrap_or_else(|| Label::plain(&group.id));
    if let Some(first) = title.lines.first() {
        line.extend(first.iter().cloned());
    }
    label.lines.push(line);
    label.lines.extend(title.lines.into_iter().skip(1));
    label
}

#[cfg(feature = "layout")]
fn node_label(node: &ArchNode) -> Label {
    let mut label = Label::default();
    if let ArchNodeKind::Service { icon, title } = &node.kind {
        if let Some(icon) = icon {
            label.lines.push(vec![TextRun {
                text: icon_text(icon),
                italic: true,
                ..TextRun::default()
            }]);
        }
        match title {
            Some(title) => label.lines.extend(title.lines.iter().cloned()),
            None if icon.is_none() => label.lines.extend(Label::plain(&node.id).lines),
            None => {}
        }
    }
    label
}

#[cfg(feature = "layout")]
/// Lay out an architecture diagram.
#[must_use]
#[allow(clippy::too_many_lines)] // Size, grid, groups, edges.
pub fn layout(diagram: &Architecture, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    let cells = metrics.is_cells();
    let positions = grid(diagram);
    let labels: Vec<Label> = diagram.nodes.iter().map(node_label).collect();
    let sizes: Vec<(f64, f64)> = diagram
        .nodes
        .iter()
        .zip(&labels)
        .map(|(node, label)| match node.kind {
            ArchNodeKind::Junction => (metrics.pick(10.0, 1.0), metrics.pick(10.0, 1.0)),
            ArchNodeKind::Service { .. } => {
                let (w, h) = metrics.label_size(label);
                let w = 2.0f64.mul_add(metrics.pad_x + metrics.border, w.ceil());
                let h = 2.0f64.mul_add(metrics.pad_y + metrics.border, h.ceil());
                (
                    w.max(metrics.pick(80.0, 8.0)),
                    h.max(metrics.pick(60.0, 3.0)),
                )
            }
        })
        .collect();
    // Group nesting depth, for spacing and drawing order.
    let group_index: BTreeMap<&str, usize> = diagram
        .groups
        .iter()
        .enumerate()
        .map(|(i, g)| (g.id.as_str(), i))
        .collect();
    let parent_of = |g: usize| {
        diagram.groups[g]
            .parent
            .as_deref()
            .and_then(|p| group_index.get(p).copied())
    };
    let depth_of = |g: usize| {
        let mut depth = 0;
        let mut current = parent_of(g);
        while let Some(p) = current {
            depth += 1;
            if depth > diagram.groups.len() {
                break;
            }
            current = parent_of(p);
        }
        depth
    };
    let max_depth = (0..diagram.groups.len())
        .map(depth_of)
        .max()
        .map_or(0, |d| d + 1);
    let group_pad = metrics.pick(16.0, 2.0);
    let title_h = metrics.line_height() + metrics.pick(8.0, 0.0);
    #[allow(clippy::cast_precision_loss)] // Nesting depth is small.
    let gap = (2.0 * max_depth as f64).mul_add(group_pad, metrics.pick(60.0, 6.0)) + title_h;
    // Terminal rows are about twice as tall as columns are wide.
    let gap_y = if cells { (gap / 2.0).ceil() } else { gap };
    // Column widths and row heights.
    let mut col_w: BTreeMap<i64, f64> = BTreeMap::new();
    let mut row_h: BTreeMap<i64, f64> = BTreeMap::new();
    for (&(x, y), &(w, h)) in positions.iter().zip(&sizes) {
        let cw = col_w.entry(x).or_insert(0.0);
        *cw = cw.max(w);
        let rh = row_h.entry(y).or_insert(0.0);
        *rh = rh.max(h);
    }
    let margin = gap / 2.0;
    let mut col_x: BTreeMap<i64, f64> = BTreeMap::new();
    let mut cursor = margin;
    if let (Some(&first), Some(&last)) = (col_w.keys().next(), col_w.keys().next_back()) {
        for x in first..=last {
            col_x.insert(x, cursor);
            cursor += col_w.get(&x).copied().unwrap_or(0.0) + gap;
        }
    }
    let width = cursor - gap + margin;
    let mut row_y: BTreeMap<i64, f64> = BTreeMap::new();
    let mut cursor = gap_y / 2.0;
    if let (Some(&first), Some(&last)) = (row_h.keys().next(), row_h.keys().next_back()) {
        for y in first..=last {
            row_y.insert(y, cursor);
            cursor += row_h.get(&y).copied().unwrap_or(0.0) + gap_y;
        }
    }
    let height = cursor - gap_y + gap_y / 2.0;
    let snap = |v: f64| if cells { v.round() } else { v };
    let rects: Vec<Rect> = positions
        .iter()
        .zip(&sizes)
        .map(|(&(x, y), &(w, h))| {
            let cw = col_w.get(&x).copied().unwrap_or(w);
            let rh = row_h.get(&y).copied().unwrap_or(h);
            // Centre on the column / row centre line; in cells every node in a column
            // shares one centre column, so straight edges stay straight.
            let half = |v: f64| if cells { (v / 2.0).floor() } else { v / 2.0 };
            let cx = col_x.get(&x).copied().unwrap_or(0.0) + half(cw);
            let cy = row_y.get(&y).copied().unwrap_or(0.0) + half(rh);
            Rect::new(snap(cx - half(w)), snap(cy - half(h)), w, h)
        })
        .collect();
    // Group rectangles, innermost first.
    let mut order: Vec<usize> = (0..diagram.groups.len()).collect();
    order.sort_by_key(|&g| std::cmp::Reverse(depth_of(g)));
    let mut group_rect: Vec<Option<Rect>> = vec![None; diagram.groups.len()];
    for &g in &order {
        let id = diagram.groups[g].id.as_str();
        let mut bounds: Option<Rect> = None;
        let mut add = |r: Rect| bounds = Some(bounds.map_or(r, |b| b.union(&r)));
        for (node, rect) in diagram.nodes.iter().zip(&rects) {
            if node.group.as_deref() == Some(id) {
                add(*rect);
            }
        }
        for (child, rect) in group_rect.iter().enumerate() {
            if parent_of(child) == Some(g)
                && let Some(rect) = rect
            {
                add(*rect);
            }
        }
        let title_w = metrics.label_size(&group_title(&diagram.groups[g])).0
            + metrics.pick(8.0, 1.0).mul_add(2.0, 2.0 * metrics.border);
        group_rect[g] = bounds.map(|b| {
            let width = group_pad.mul_add(2.0, b.width);
            let extra = (title_w - width).max(0.0);
            let extra = if cells { extra.ceil() } else { extra };
            Rect::new(
                b.x - group_pad - snap(extra / 2.0),
                b.y - group_pad - title_h,
                width + extra,
                group_pad.mul_add(2.0, b.height) + title_h,
            )
        });
    }
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    order.reverse();
    for &g in &order {
        let Some(rect) = group_rect[g] else { continue };
        let group = &diagram.groups[g];
        let label = group_title(group);
        scene.items.push(Item::Cluster(ClusterItem {
            id: group.id.clone(),
            rect,
            label,
            title_height: title_h,
            role: Role::Cluster,
            ..ClusterItem::default()
        }));
    }
    // Edges.
    let node_index: BTreeMap<&str, usize> = diagram
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    for (number, edge) in diagram.edges.iter().enumerate() {
        let (Some(&from), Some(&to)) = (
            node_index.get(edge.from.id.as_str()),
            node_index.get(edge.to.id.as_str()),
        ) else {
            continue;
        };
        let box_of = |v: usize, end: &ArchEndpoint| {
            if end.group
                && let Some(g) = diagram.nodes[v]
                    .group
                    .as_deref()
                    .and_then(|g| group_index.get(g).copied())
                && let Some(rect) = group_rect[g]
            {
                rect
            } else {
                rects[v]
            }
        };
        // Pixels: the side's midpoint. Cells: the border cell (the renderer draws an
        // arrowhead in the cell before it).
        let port = |rect: Rect, side: Side| -> Point {
            let c = rect.center();
            if cells {
                let mid_x = rect.x + (rect.width / 2.0).floor();
                let mid_y = rect.y + (rect.height / 2.0).floor();
                match side {
                    Side::Left => Point::new(rect.x, mid_y),
                    Side::Right => Point::new(rect.right() - 1.0, mid_y),
                    Side::Top => Point::new(mid_x, rect.y),
                    Side::Bottom => Point::new(mid_x, rect.bottom() - 1.0),
                }
            } else {
                match side {
                    Side::Left => Point::new(rect.x, c.y),
                    Side::Right => Point::new(rect.right(), c.y),
                    Side::Top => Point::new(c.x, rect.y),
                    Side::Bottom => Point::new(c.x, rect.bottom()),
                }
            }
        };
        let p1 = port(box_of(from, &edge.from), edge.from.side);
        let p2 = port(box_of(to, &edge.to), edge.to.side);
        let points = match (edge.from.side.is_vertical(), edge.to.side.is_vertical()) {
            (false, false) => {
                let mid = snap(f64::midpoint(p1.x, p2.x));
                vec![p1, Point::new(mid, p1.y), Point::new(mid, p2.y), p2]
            }
            (true, true) => {
                let mid = snap(f64::midpoint(p1.y, p2.y));
                vec![p1, Point::new(p1.x, mid), Point::new(p2.x, mid), p2]
            }
            (false, true) => vec![p1, Point::new(p2.x, p1.y), p2],
            (true, false) => vec![p1, Point::new(p1.x, p2.y), p2],
        };
        let mut points: Vec<Point> = points;
        points.dedup();
        if points.len() < 2 {
            continue;
        }
        let label = edge.label.as_ref().map(|label| {
            let (width, height) = metrics.label_size(label);
            // The middle of the longest segment, beside the line rather than on it.
            let length =
                |(from, to): &(Point, Point)| (to.x - from.x).abs() + (to.y - from.y).abs();
            let (start, end) = points
                .windows(2)
                .map(|pair| (pair[0], pair[1]))
                .max_by(|one, other| length(one).total_cmp(&length(other)))
                .unwrap_or((points[0], points[points.len() - 1]));
            let mid = Point::new(f64::midpoint(start.x, end.x), f64::midpoint(start.y, end.y));
            let (w, h) = (width, height);
            let center = if (start.y - end.y).abs() < 1e-9 {
                Point::new(mid.x, mid.y - h / 2.0 - metrics.pick(4.0, 0.5))
            } else {
                Point::new(mid.x + w / 2.0 + metrics.pick(6.0, 1.0), mid.y)
            };
            PlacedLabel {
                center,
                width: w,
                height: h,
                label: label.clone(),
            }
        });
        scene.items.push(Item::Edge(EdgeItem {
            id: format!("edge{number}"),
            points,
            curve: CurveStyle::Linear,
            line: LineKind::Solid,
            start: if edge.arrow_start {
                Marker::Arrow
            } else {
                Marker::None
            },
            end: if edge.arrow_end {
                Marker::Arrow
            } else {
                Marker::None
            },
            label,
            role: Role::Edge,
            vertical: edge.from.side.is_vertical(),
            ..EdgeItem::default()
        }));
    }
    for ((node, rect), label) in diagram.nodes.iter().zip(&rects).zip(labels) {
        let shape = match node.kind {
            ArchNodeKind::Junction => NodeShape::FilledCircle,
            ArchNodeKind::Service { .. } => NodeShape::Rect,
        };
        scene.items.push(Item::Node(NodeItem {
            id: node.id.clone(),
            shape,
            rect: *rect,
            label,
            role: Role::Node,
            ..NodeItem::default()
        }));
    }
    scene.width = width;
    scene.height = height;
    if let Some(bounds) = scene.bounds() {
        let pad = metrics.diagram_pad;
        let dx = pad - bounds.x;
        let dy = pad - bounds.y;
        scene.translate(dx, dy);
        scene.width = 2.0f64.mul_add(pad, bounds.width);
        scene.height = 2.0f64.mul_add(pad, bounds.height);
    }
    if let Some(title) = diagram.title.as_deref().filter(|t| !t.is_empty()) {
        let label = Label::plain(title);
        let (w, h) = metrics.label_size(&label);
        let shift = h + metrics.pick(10.0, 1.0);
        scene.translate(0.0, shift);
        scene.height += shift;
        scene.width = scene.width.max(2.0f64.mul_add(metrics.diagram_pad, w));
        let x = if cells {
            ((scene.width - w) / 2.0).floor() + w / 2.0
        } else {
            scene.width / 2.0
        };
        scene.items.push(Item::Text(crate::scene::TextItem {
            pos: Point::new(x, metrics.diagram_pad + h / 2.0),
            anchor: crate::scene::Anchor::Middle,
            label,
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..crate::scene::TextItem::default()
        }));
    }
    scene
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(diagram: &Architecture) -> usize {
    diagram.groups.len() + diagram.nodes.len() + diagram.edges.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn diagram(source: &str) -> Architecture {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    fn error(source: &str) -> String {
        parse(&preprocess(source).unwrap()).unwrap_err().message
    }

    #[test]
    fn declarations_and_edges() {
        let d = diagram(
            "architecture-beta\n  group api(cloud)[API]\n  group inner[Inner] in api\n  service db(database)[Database] in api\n  service server(server)[Server] in inner\n  junction j\n  db:L -- R:server\n  server{group}:B --> T:j\n  j:R <-[uses]-> L:db",
        );
        assert_eq!(d.groups[1].parent.as_deref(), Some("api"));
        assert_eq!(d.groups[0].icon.as_deref(), Some("cloud"));
        assert_eq!(d.nodes[0].group.as_deref(), Some("api"));
        assert_eq!(d.nodes[2].kind, ArchNodeKind::Junction);
        assert_eq!(d.edges[0].from.side, Side::Left);
        assert_eq!(d.edges[0].to.side, Side::Right);
        assert!(d.edges[1].from.group);
        assert!(d.edges[1].arrow_end && !d.edges[1].arrow_start);
        assert!(d.edges[2].arrow_start && d.edges[2].arrow_end);
        assert_eq!(d.edges[2].label.as_ref().unwrap().to_plain(), "uses");
    }

    #[cfg(feature = "layout")]
    #[test]
    fn grid_follows_ports() {
        let d = diagram(
            "architecture-beta\n  service a\n  service b\n  service c\n  service d\n  a:R -- L:b\n  b:B -- T:c\n  a:R -- L:d",
        );
        let p = grid(&d);
        assert_eq!(p[1].0, p[0].0 + 1);
        assert_eq!(p[1].1, p[0].1);
        assert_eq!(p[2], (p[1].0, p[1].1 + 1));
        // `d` wanted b's cell, so it moves further right.
        assert_eq!(p[3], (p[0].0 + 2, p[0].1));
    }

    #[test]
    fn errors() {
        assert!(error("architecture-beta\n  service a\n  a:X -- L:b").contains("side"));
        assert!(error("architecture-beta\n  service a\n  a:R -- L:b").contains("unknown service"));
        assert!(error("architecture-beta\n  service a in nowhere").contains("unknown group"));
        assert!(error("architecture-beta\n  service a\n  service a").contains("twice"));
        assert!(error("architecture-beta\n  service a(db\n").contains("not closed"));
        assert!(
            error("architecture-beta\n  service a\n  service b\n  a:R ~~ L:b")
                .contains("unexpected")
        );
    }
}
