//! Sankey diagrams (`sankey-beta` / `sankey`): AST, CSV parser, and a flow layout.
//!
//! The body is CSV with three columns, `source,target,value` (RFC 4180 quoting: fields may be
//! quoted, with `""` for a quote and commas allowed inside quotes). Nodes are placed in columns
//! by longest path (with Mermaid's `nodeAlignment` rules), sized by their flow, and ordered to
//! reduce crossings. Pixels draw nodes as bars and links as filled bands; cells draw the same
//! flow as a layered graph whose edges carry the values.

use std::collections::BTreeMap;

#[cfg(feature = "layout")]
use super::pie::format_number;
#[cfg(feature = "layout")]
use crate::config::{Config, ConfigValue};
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::layout::graph::{Endpoint, GraphEdge, GraphNode, GraphSpec, layout_graph};
#[cfg(feature = "layout")]
use crate::model::Direction;
#[cfg(feature = "layout")]
use crate::model::{LineKind, Marker, NodeShape, Role};
use crate::parse_util::lines_from;
#[cfg(feature = "layout")]
use crate::render::theme::Theme;
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, Point, PolygonItem, Rect, RectItem, Scene, TextItem};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::Label;
use crate::text::sanitize;

/// One flow between two nodes.
#[derive(Debug, Clone, PartialEq)]
pub struct SankeyLink {
    /// Index of the source node in [`Sankey::nodes`].
    pub source: usize,
    /// Index of the target node.
    pub target: usize,
    /// Flow value (non-negative).
    pub value: f64,
    /// Source span of the CSV row.
    pub span: Span,
}

/// A parsed sankey diagram.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sankey {
    /// Node names in order of first appearance.
    pub nodes: Vec<String>,
    /// Links in source order.
    pub links: Vec<SankeyLink>,
}

impl Sankey {
    /// A node's value: the larger of its incoming and outgoing totals.
    #[must_use]
    pub fn node_value(&self, node: usize) -> f64 {
        let incoming: f64 = self
            .links
            .iter()
            .filter(|l| l.target == node)
            .map(|l| l.value)
            .sum();
        let outgoing: f64 = self
            .links
            .iter()
            .filter(|l| l.source == node)
            .map(|l| l.value)
            .sum();
        incoming.max(outgoing)
    }
}

/// Split one CSV record into fields (RFC 4180 quoting).
fn csv_fields(line: &str, span: Span) -> ParseResult<Vec<String>> {
    let mut fields = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        // Leading spaces before a field are not significant.
        while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
            chars.next();
        }
        let mut field = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next() {
                    Some('"') if chars.peek() == Some(&'"') => {
                        chars.next();
                        field.push('"');
                    }
                    Some('"') => break,
                    Some(c) => field.push(c),
                    None => {
                        return Err(
                            ParseError::new(span, "quoted field is not closed with `\"`")
                                .with_help("write a quote inside a quoted field as `\"\"`"),
                        );
                    }
                }
            }
            while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
                chars.next();
            }
            match chars.next() {
                None => {
                    fields.push(field);
                    return Ok(fields);
                }
                Some(',') => fields.push(field),
                Some(c) => {
                    return Err(ParseError::new(
                        span,
                        format!("unexpected `{c}` after a quoted field"),
                    ));
                }
            }
        } else {
            loop {
                match chars.next() {
                    None => {
                        fields.push(field.trim().to_string());
                        return Ok(fields);
                    }
                    Some(',') => {
                        fields.push(field.trim().to_string());
                        break;
                    }
                    Some('"') => {
                        return Err(ParseError::new(span, "a quote inside an unquoted field")
                            .with_help("quote the whole field: `\"say \"\"hi\"\"\"`"));
                    }
                    Some(c) => field.push(c),
                }
            }
        }
    }
}

/// Parse a sankey diagram.
///
/// # Errors
/// Returns an error for rows without exactly three fields, empty names, values that are not
/// non-negative numbers, and circular flows.
pub fn parse(pre: &Preprocessed) -> ParseResult<Sankey> {
    let src = pre.body.as_str();
    let line_end = src[pre.keyword_span.end..]
        .find('\n')
        .map_or(src.len(), |i| pre.keyword_span.end + i);
    let header = src[pre.keyword_span.end..line_end].trim();
    if !header.is_empty() {
        return Err(ParseError::new(
            Span::new(pre.keyword_span.end, line_end),
            format!("unexpected `{header}` after sankey-beta"),
        )
        .with_help("put the CSV rows on the following lines"));
    }
    let mut sankey = Sankey::default();
    let mut index_of: BTreeMap<String, usize> = BTreeMap::new();
    for (span, line) in lines_from(src, line_end) {
        let line = line.trim();
        let fields = csv_fields(line, span)?;
        if fields.len() != 3 {
            return Err(ParseError::new(
                span,
                format!(
                    "expected 3 fields (source,target,value), found {}",
                    fields.len()
                ),
            )
            .with_help("each row is `source,target,value`; quote names that contain commas"));
        }
        let mut node = |name: &str| -> ParseResult<usize> {
            let name = sanitize(name);
            if name.is_empty() {
                return Err(ParseError::new(span, "node name is empty"));
            }
            Ok(*index_of.entry(name.clone()).or_insert_with(|| {
                sankey.nodes.push(name);
                sankey.nodes.len() - 1
            }))
        };
        let source = node(&fields[0])?;
        let target = node(&fields[1])?;
        let value: f64 = fields[2]
            .parse()
            .ok()
            .filter(|v: &f64| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| {
                ParseError::new(
                    span,
                    format!("`{}` is not a non-negative number", fields[2]),
                )
            })?;
        if source == target {
            return Err(ParseError::new(
                span,
                format!(
                    "circular link: `{}` flows into itself",
                    sankey.nodes[source]
                ),
            ));
        }
        sankey.links.push(SankeyLink {
            source,
            target,
            value,
            span,
        });
    }
    if let Some(link) = find_cycle(&sankey) {
        return Err(ParseError::new(link.span, "circular link")
            .with_help("sankey flows must not form a cycle"));
    }
    Ok(sankey)
}

/// The first link that closes a cycle, if any.
fn find_cycle(sankey: &Sankey) -> Option<&SankeyLink> {
    // Kahn's algorithm: whatever cannot be ordered is on (or after) a cycle.
    let n = sankey.nodes.len();
    let mut indegree = vec![0usize; n];
    for link in &sankey.links {
        indegree[link.target] += 1;
    }
    let mut queue: Vec<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
    let mut seen = 0;
    while let Some(node) = queue.pop() {
        seen += 1;
        for link in sankey.links.iter().filter(|l| l.source == node) {
            indegree[link.target] -= 1;
            if indegree[link.target] == 0 {
                queue.push(link.target);
            }
        }
    }
    if seen == n {
        return None;
    }
    sankey
        .links
        .iter()
        .find(|l| indegree[l.source] > 0 && indegree[l.target] > 0)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(sankey: &Sankey) -> usize {
    sankey.nodes.len() + sankey.links.len()
}

#[cfg(feature = "layout")]
/// `sankey.nodeAlignment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alignment {
    Justify,
    Center,
    Left,
    Right,
}

#[cfg(feature = "layout")]
/// `sankey.linkColor`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LinkColor {
    Source,
    Target,
    Gradient,
    Fixed(String),
}

#[cfg(feature = "layout")]
struct Options {
    width: f64,
    height: f64,
    show_values: bool,
    prefix: String,
    suffix: String,
    alignment: Alignment,
    link_color: LinkColor,
}

#[cfg(feature = "layout")]
fn options(config: &Config) -> Options {
    let section = config.raw.get("sankey");
    let get = |key: &str| section.and_then(|s| s.get(key));
    let text = |key: &str| get(key).and_then(ConfigValue::as_string);
    Options {
        width: get("width")
            .and_then(ConfigValue::as_f64)
            .map_or(600.0, |v| v.clamp(100.0, 4000.0)),
        height: get("height")
            .and_then(ConfigValue::as_f64)
            .map_or(400.0, |v| v.clamp(50.0, 4000.0)),
        show_values: get("showValues")
            .and_then(ConfigValue::as_bool)
            .unwrap_or(true),
        prefix: text("prefix").map(|t| sanitize(&t)).unwrap_or_default(),
        suffix: text("suffix").map(|t| sanitize(&t)).unwrap_or_default(),
        alignment: match text("nodeAlignment").as_deref() {
            Some("left") => Alignment::Left,
            Some("right") => Alignment::Right,
            Some("center") => Alignment::Center,
            _ => Alignment::Justify,
        },
        link_color: match text("linkColor").as_deref() {
            Some("source") => LinkColor::Source,
            Some("target") => LinkColor::Target,
            Some(other) if other.starts_with('#') && crate::style::Rgb::parse(other).is_some() => {
                LinkColor::Fixed(other.to_string())
            }
            _ => LinkColor::Gradient,
        },
    }
}

#[cfg(feature = "layout")]
fn series(index: usize) -> u8 {
    u8::try_from(index % 12).unwrap_or(0)
}

#[cfg(feature = "layout")]
/// Column of every node, following d3-sankey's alignments.
fn columns(sankey: &Sankey, alignment: Alignment) -> (Vec<usize>, usize) {
    let n = sankey.nodes.len();
    // Longest path from a source (depth) and to a sink (height); the graph is acyclic.
    let mut depth = vec![0usize; n];
    let mut height = vec![0usize; n];
    for _ in 0..n {
        let mut changed = false;
        for link in &sankey.links {
            if depth[link.target] < depth[link.source] + 1 {
                depth[link.target] = depth[link.source] + 1;
                changed = true;
            }
            if height[link.source] < height[link.target] + 1 {
                height[link.source] = height[link.target] + 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let last = depth.iter().copied().max().unwrap_or(0);
    let has_out = |i: usize| sankey.links.iter().any(|l| l.source == i);
    let has_in = |i: usize| sankey.links.iter().any(|l| l.target == i);
    let column: Vec<usize> = (0..n)
        .map(|i| match alignment {
            Alignment::Left => depth[i],
            Alignment::Right => last - height[i],
            Alignment::Justify => {
                if has_out(i) {
                    depth[i]
                } else {
                    last
                }
            }
            Alignment::Center => {
                if has_in(i) {
                    depth[i]
                } else if has_out(i) {
                    sankey
                        .links
                        .iter()
                        .filter(|l| l.source == i)
                        .map(|l| depth[l.target])
                        .min()
                        .map_or(0, |d| d.saturating_sub(1))
                } else {
                    0
                }
            }
        })
        .collect();
    (column, last)
}

#[cfg(feature = "layout")]
/// Lay out a sankey diagram.
#[must_use]
pub fn layout(sankey: &Sankey, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let options = options(config);
    if metrics.is_cells() {
        layout_cells(sankey, &options, metrics)
    } else {
        layout_pixels(sankey, &options, config, metrics)
    }
}

#[cfg(feature = "layout")]
fn value_text(options: &Options, value: f64) -> String {
    format!(
        "{}{}{}",
        options.prefix,
        format_number(value),
        options.suffix
    )
}

#[cfg(feature = "layout")]
/// Sample a cubic Bézier from `a` to `b` with horizontal tangents.
fn band_edge(a: Point, b: Point, steps: usize) -> Vec<Point> {
    let mid = f64::midpoint(a.x, b.x);
    (0..=steps)
        .map(|i| {
            #[allow(clippy::cast_precision_loss)] // Small step counts.
            let t = i as f64 / steps as f64;
            let u = 1.0 - t;
            let (w0, w1, w2, w3) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            Point::new(
                w3.mul_add(b.x, w2.mul_add(mid, w1.mul_add(mid, w0 * a.x))),
                w3.mul_add(b.y, w2.mul_add(b.y, w1.mul_add(a.y, w0 * a.y))),
            )
        })
        .collect()
}

#[cfg(feature = "layout")]
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)] // Columns, relaxation, bands, labels.
fn layout_pixels(
    sankey: &Sankey,
    options: &Options,
    config: &Config,
    metrics: &Metrics<'_>,
) -> Scene {
    let theme = Theme::from_config(config);
    let pad = metrics.diagram_pad.max(8.0);
    let node_w = 10.0;
    // Room for a label line between neighbouring nodes, so labels of thin nodes stay legible.
    let node_pad = (metrics.line_height() * 0.9).max(10.0);
    let n = sankey.nodes.len();
    let (column, last) = columns(sankey, options.alignment);
    let value: Vec<f64> = (0..n).map(|i| sankey.node_value(i)).collect();
    let mut per_column: Vec<Vec<usize>> = vec![Vec::new(); last + 1];
    for i in 0..n {
        per_column[column[i]].push(i);
    }
    // Grow past the configured height when a column has too many nodes to fit.
    let fullest = per_column.iter().map(Vec::len).max().unwrap_or(0) as f64;
    let options = &Options {
        height: options.height.max(fullest * node_pad * 1.25),
        prefix: options.prefix.clone(),
        suffix: options.suffix.clone(),
        link_color: options.link_color.clone(),
        ..*options
    };
    // Vertical scale: the fullest column fills the height.
    let ky = per_column
        .iter()
        .filter(|c| !c.is_empty())
        .map(|c| {
            let total: f64 = c.iter().map(|&i| value[i]).sum();
            let room = (c.len() as f64 - 1.0).mul_add(-node_pad, options.height);
            if total > 0.0 {
                room.max(1.0) / total
            } else {
                f64::INFINITY
            }
        })
        .fold(f64::INFINITY, f64::min);
    let ky = if ky.is_finite() { ky } else { 1.0 };
    let height_of = |i: usize| (value[i] * ky).max(1.0);
    let x_of = |c: usize| {
        if last == 0 {
            0.0
        } else {
            (options.width - node_w) * c as f64 / last as f64
        }
    };
    // Initial stacking, then relaxation by weighted neighbour centres.
    let mut y0 = vec![0.0; n];
    for nodes in &per_column {
        let mut y = 0.0;
        for &i in nodes {
            y0[i] = y;
            y += height_of(i) + node_pad;
        }
    }
    let resolve = |nodes: &mut Vec<usize>, y0: &mut Vec<f64>| {
        nodes.sort_by(|&a, &b| y0[a].total_cmp(&y0[b]).then(a.cmp(&b)));
        let mut y = 0.0;
        for &i in nodes.iter() {
            y0[i] = y0[i].max(y);
            y = y0[i] + height_of(i) + node_pad;
        }
        // Push back up from the bottom.
        let mut bottom = options.height;
        for &i in nodes.iter().rev() {
            if y0[i] + height_of(i) > bottom {
                y0[i] = (bottom - height_of(i)).max(0.0);
            }
            bottom = y0[i] - node_pad;
        }
    };
    let mut alpha = 1.0;
    for _ in 0..6 {
        for forward in [true, false] {
            let order: Vec<usize> = if forward {
                (1..=last).collect()
            } else {
                (0..last).rev().collect()
            };
            for c in order {
                for &i in &per_column[c] {
                    let (mut sum, mut weight) = (0.0, 0.0);
                    for link in &sankey.links {
                        let other = if forward && link.target == i {
                            link.source
                        } else if !forward && link.source == i {
                            link.target
                        } else {
                            continue;
                        };
                        let center = y0[other] + height_of(other) / 2.0;
                        sum = link.value.mul_add(center, sum);
                        weight += link.value;
                    }
                    if weight > 0.0 {
                        let target = sum / weight - height_of(i) / 2.0;
                        y0[i] = (target - y0[i]).mul_add(alpha, y0[i]);
                    }
                }
                let mut nodes = per_column[c].clone();
                resolve(&mut nodes, &mut y0);
                per_column[c] = nodes;
            }
        }
        alpha *= 0.99;
    }
    // Link slots: outgoing ordered by target position, incoming by source position.
    let mut out_offset = vec![0.0; n];
    let mut in_offset = vec![0.0; n];
    let mut order: Vec<usize> = (0..sankey.links.len()).collect();
    let mut source_y = vec![0.0; sankey.links.len()];
    let mut target_y = vec![0.0; sankey.links.len()];
    order.sort_by(|&a, &b| {
        let (la, lb) = (&sankey.links[a], &sankey.links[b]);
        y0[la.target].total_cmp(&y0[lb.target]).then(a.cmp(&b))
    });
    for &l in &order {
        let link = &sankey.links[l];
        source_y[l] = y0[link.source] + out_offset[link.source];
        out_offset[link.source] = link.value.mul_add(ky, out_offset[link.source]);
    }
    order.sort_by(|&a, &b| {
        let (la, lb) = (&sankey.links[a], &sankey.links[b]);
        y0[la.source].total_cmp(&y0[lb.source]).then(a.cmp(&b))
    });
    for &l in &order {
        let link = &sankey.links[l];
        target_y[l] = y0[link.target] + in_offset[link.target];
        in_offset[link.target] = link.value.mul_add(ky, in_offset[link.target]);
    }
    let title_h = 0.0;
    let left = pad;
    let top = pad + title_h;
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    for (l, link) in sankey.links.iter().enumerate() {
        let w = link.value * ky;
        if w <= 0.0 {
            continue;
        }
        let x0 = left + x_of(column[link.source]) + node_w;
        let x1 = left + x_of(column[link.target]);
        let top_edge = band_edge(
            Point::new(x0, top + source_y[l]),
            Point::new(x1, top + target_y[l]),
            16,
        );
        let mut bottom_edge = band_edge(
            Point::new(x0, top + source_y[l] + w),
            Point::new(x1, top + target_y[l] + w),
            16,
        );
        bottom_edge.reverse();
        let mut points = top_edge;
        points.extend(bottom_edge);
        let color = match &options.link_color {
            // No gradients in self-contained SVG: blend the two node colours instead.
            LinkColor::Gradient => theme
                .series(series(link.source))
                .mix(theme.series(series(link.target)), 0.5)
                .hex(),
            LinkColor::Source => theme.series(series(link.source)).hex(),
            LinkColor::Target => theme.series(series(link.target)).hex(),
            LinkColor::Fixed(hex) => hex.clone(),
        };
        scene.items.push(Item::Polygon(PolygonItem {
            points,
            role: Role::Series(series(link.source)),
            style: Style::parse(&format!("fill:{color},fill-opacity:0.5,stroke:none")),
        }));
    }
    let mut right_extent = left + options.width;
    let mut left_extent = left;
    for i in 0..n {
        let x = left + x_of(column[i]);
        let rect = Rect::new(x, top + y0[i], node_w, height_of(i));
        scene.items.push(Item::Rect(RectItem {
            rect,
            role: Role::Series(series(i)),
            style: Style::parse("stroke:none"),
            ..RectItem::default()
        }));
        let text = if options.show_values {
            format!("{}\n{}", sankey.nodes[i], value_text(options, value[i]))
        } else {
            sankey.nodes[i].clone()
        };
        let label = Label::plain(&text);
        let (label_w, _) = metrics.label_size(&label);
        let on_left = x < left + options.width / 2.0;
        let (pos_x, anchor) = if on_left {
            right_extent = right_extent.max(label_w.mul_add(0.9, x + node_w + 6.0));
            (x + node_w + 6.0, Anchor::Start)
        } else {
            left_extent = left_extent.min(label_w.mul_add(-0.9, x - 6.0));
            (x - 6.0, Anchor::End)
        };
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(pos_x, rect.center().y),
            anchor,
            label,
            role: Role::Text,
            scale: 0.9,
            ..TextItem::default()
        }));
    }
    if left_extent < left {
        scene.translate(left - left_extent, 0.0);
        right_extent += left - left_extent;
    }
    scene.width = right_extent + pad;
    let bottom = y0
        .iter()
        .enumerate()
        .map(|(i, y)| y + height_of(i))
        .fold(options.height, f64::max);
    scene.height = top + bottom + pad;
    scene
}

#[cfg(feature = "layout")]
/// Cells: the flow as a left-to-right layered graph whose edges are labelled with values.
fn layout_cells(sankey: &Sankey, options: &Options, metrics: &Metrics<'_>) -> Scene {
    let max = sankey.links.iter().map(|l| l.value).fold(0.0, f64::max);
    let mut spec = GraphSpec {
        direction: Direction::LeftRight,
        ..GraphSpec::default()
    };
    for (i, name) in sankey.nodes.iter().enumerate() {
        let text = if options.show_values {
            format!("{name}\n{}", value_text(options, sankey.node_value(i)))
        } else {
            name.clone()
        };
        spec.nodes.push(GraphNode {
            id: format!("node-{i}"),
            shape: NodeShape::Rect,
            label: Label::plain(&text),
            role: Role::Series(series(i)),
            show_label: true,
            ..GraphNode::default()
        });
    }
    for (index, link) in sankey.links.iter().enumerate() {
        let mut edge = GraphEdge::new(
            format!("link-{index}"),
            Endpoint::Node(link.source),
            Endpoint::Node(link.target),
        );
        edge.label = Some(Label::plain(&value_text(options, link.value)));
        // The heaviest flows draw thick, as their bands would be the widest.
        edge.line = if max > 0.0 && link.value >= max / 2.0 {
            LineKind::Thick
        } else {
            LineKind::Solid
        };
        edge.end = Marker::Arrow;
        spec.edges.push(edge);
    }
    layout_graph(&spec, metrics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn sankey(source: &str) -> ParseResult<Sankey> {
        parse(&preprocess(source).unwrap())
    }

    #[test]
    fn parses_csv_with_quotes_and_blank_lines() {
        let s = sankey(
            "sankey-beta\n\nAgricultural 'waste',Bio-conversion,124.729\n\n\"Bio, conversion\",Liquid,0.597\n\"Say \"\"hi\"\"\",Liquid,2\n",
        )
        .unwrap();
        assert_eq!(
            s.nodes,
            vec![
                "Agricultural 'waste'",
                "Bio-conversion",
                "Bio, conversion",
                "Liquid",
                "Say \"hi\""
            ]
        );
        assert_eq!(s.links.len(), 3);
        assert!((s.links[0].value - 124.729).abs() < 1e-9);
        assert!((s.node_value(3) - 2.597).abs() < 1e-9);
    }

    #[test]
    fn rejects_bad_rows_and_cycles() {
        assert!(sankey("sankey-beta\nA,B").is_err());
        assert!(sankey("sankey-beta\nA,B,x").is_err());
        assert!(sankey("sankey-beta\nA,B,-1").is_err());
        assert!(sankey("sankey-beta\n\"A,B,1").is_err());
        assert!(sankey("sankey-beta\nA,A,1").is_err());
        let cycle = sankey("sankey-beta\nA,B,1\nB,C,1\nC,A,1").unwrap_err();
        assert!(cycle.message.contains("circular"));
    }

    #[cfg(feature = "layout")]
    #[test]
    fn columns_follow_alignment() {
        let s = sankey("sankey-beta\nA,B,1\nB,C,1\nA,D,1").unwrap();
        let (justify, last) = columns(&s, Alignment::Justify);
        assert_eq!(last, 2);
        assert_eq!(justify, vec![0, 1, 2, 2]);
        let (left, _) = columns(&s, Alignment::Left);
        assert_eq!(left, vec![0, 1, 2, 1]);
        let (right, _) = columns(&s, Alignment::Right);
        assert_eq!(right, vec![0, 1, 2, 2]);
    }
}
