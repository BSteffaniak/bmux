//! `mindmap`: an indentation-defined tree, laid out as a balanced two-sided tree around the
//! root (branches alternate right and left by size), each root branch in its own colour.

#[cfg(feature = "layout")]
use crate::config::Config;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::layout::graph::finish_scene;
use crate::model::NodeShape;
#[cfg(feature = "layout")]
use crate::model::{LineKind, Marker, Role};
#[cfg(feature = "layout")]
use crate::scene::{EdgeItem, Item, NodeItem, Point, Rect, Scene};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
use crate::text::{Label, label_from_raw, parse_label};

/// A mindmap node.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MindmapNode {
    /// Optional id (`id[text]`).
    pub id: Option<String>,
    /// Text.
    pub label: Label,
    /// Outline (`[]` square, `()` rounded, `(())` circle, `))((` bang, `)(` cloud, `{{}}`
    /// hexagon, none = default).
    pub shape: NodeShape,
    /// `::icon(...)` name.
    pub icon: Option<String>,
    /// `:::class` names.
    pub classes: Vec<String>,
    /// Children.
    pub children: Vec<Self>,
    /// Source span.
    pub span: Span,
}

/// A parsed mindmap.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Mindmap {
    /// The root node.
    pub root: MindmapNode,
}

fn count(node: &MindmapNode) -> usize {
    1 + node.children.iter().map(count).sum::<usize>()
}

/// Parse a mindmap.
///
/// # Errors
/// Returns an error for a missing root, a second root, or malformed node text.
pub fn parse(pre: &Preprocessed) -> ParseResult<Mindmap> {
    let src = pre.body.as_str();
    let start = crate::parse_util::after_keyword_line(src, pre.keyword_span.end);
    // Stack of (indent, path to node).
    let mut root: Option<MindmapNode> = None;
    let mut stack: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut root_indent = 0;
    let mut offset = start;
    let mut pending: Option<(usize, String)> = None;
    for raw in src[start..].split_inclusive('\n') {
        let mut line_start = offset;
        offset += raw.len();
        let raw_line = raw.trim_end_matches(['\n', '\r']);
        // A quoted (markdown) label may span lines: join until the quote closes.
        let current: String = if let Some((first_start, mut text)) = pending.take() {
            text.push('\n');
            text.push_str(raw_line);
            if text.matches('"').count() % 2 == 1 {
                pending = Some((first_start, text));
                continue;
            }
            line_start = first_start;
            text
        } else if raw_line.matches('"').count() % 2 == 1 {
            pending = Some((line_start, raw_line.to_string()));
            continue;
        } else {
            raw_line.to_string()
        };
        let line = current.as_str();
        if line.trim().is_empty() {
            continue;
        }
        let indent = line
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(|c| if c == '\t' { 4 } else { 1 })
            .sum::<usize>();
        let text = line.trim();
        let span = Span::new(
            line_start + (line.len() - line.trim_start().len()),
            (line_start + line.trim_end().len()).min(src.len()),
        );
        // Decorations apply to the most recent node.
        if let Some(icon) = text.strip_prefix("::icon(") {
            let Some(path) = stack.last().map(|(_, p)| p.clone()) else {
                return Err(ParseError::new(span, "`::icon` must follow a node"));
            };
            if let Some(node) = root.as_mut().map(|r| node_at(r, &path)) {
                node.icon = Some(icon.trim_end_matches(')').trim().to_string());
            }
            continue;
        }
        if let Some(classes) = text.strip_prefix(":::") {
            let Some(path) = stack.last().map(|(_, p)| p.clone()) else {
                return Err(ParseError::new(span, "`:::` classes must follow a node"));
            };
            if let Some(node) = root.as_mut().map(|r| node_at(r, &path)) {
                node.classes
                    .extend(classes.split_whitespace().map(str::to_string));
            }
            continue;
        }
        let node = parse_node(text, span)?;
        match root.as_mut() {
            None => {
                root_indent = indent;
                root = Some(node);
                stack.push((indent, Vec::new()));
            }
            Some(root_node) => {
                if indent <= root_indent {
                    return Err(ParseError::new(span, "a mindmap has exactly one root")
                        .with_help("indent this node under the root"));
                }
                while stack.last().is_some_and(|(level, _)| *level >= indent) {
                    stack.pop();
                }
                let parent_path = stack.last().map(|(_, p)| p.clone()).unwrap_or_default();
                let parent = node_at(root_node, &parent_path);
                parent.children.push(node);
                let mut path = parent_path;
                path.push(parent.children.len() - 1);
                stack.push((indent, path));
            }
        }
    }
    if let Some((first_start, _)) = pending {
        return Err(ParseError::new(
            Span::new(first_start, first_start + 1),
            "unterminated string",
        ));
    }
    let root = root.ok_or_else(|| {
        ParseError::new(pre.keyword_span, "mindmap has no root node")
            .with_help("add an indented root node such as `root((Topic))`")
    })?;
    Ok(Mindmap { root })
}

fn node_at<'a>(root: &'a mut MindmapNode, path: &[usize]) -> &'a mut MindmapNode {
    let mut node = root;
    for &index in path {
        if index >= node.children.len() {
            break;
        }
        node = &mut node.children[index];
    }
    node
}

fn parse_node(text: &str, span: Span) -> ParseResult<MindmapNode> {
    const SHAPES: &[(&str, &str, NodeShape)] = &[
        ("((", "))", NodeShape::Circle),
        ("))", "((", NodeShape::Bang),
        ("{{", "}}", NodeShape::Hexagon),
        ("(", ")", NodeShape::RoundRect),
        (")", "(", NodeShape::Cloud),
        ("[", "]", NodeShape::Rect),
    ];
    let (text, classes) = text.find(":::").map_or_else(
        || (text, Vec::new()),
        |at| {
            (
                text[..at].trim(),
                text[at + 3..]
                    .split_whitespace()
                    .map(str::to_string)
                    .collect(),
            )
        },
    );
    for (open, close, shape) in SHAPES {
        if let Some(at) = text.find(open) {
            // The opener must come right after an id (or start the line).
            let id = text[..at].trim();
            if id
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
            {
                let inner = &text[at + open.len()..];
                let Some(inner) = inner.strip_suffix(close) else {
                    return Err(ParseError::new(
                        span,
                        format!("node shape `{open}` is not closed"),
                    )
                    .with_help(format!("end the node with `{close}`")));
                };
                return Ok(MindmapNode {
                    id: (!id.is_empty()).then(|| id.to_string()),
                    label: label_from_raw(inner.trim()),
                    shape: *shape,
                    classes,
                    span,
                    ..MindmapNode::default()
                });
            }
        }
    }
    let label = if text.starts_with('"') {
        label_from_raw(text)
    } else {
        parse_label(text, false)
    };
    Ok(MindmapNode {
        id: None,
        label,
        shape: NodeShape::Text,
        classes,
        span,
        ..MindmapNode::default()
    })
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(diagram: &Mindmap) -> usize {
    count(&diagram.root) * 2
}

#[cfg(feature = "layout")]
struct Placed {
    rect: Rect,
    branch: Option<u8>,
    depth: usize,
}

#[cfg(feature = "layout")]
struct Ctx<'m, 'a> {
    metrics: &'m Metrics<'a>,
    placed: Vec<(Placed, Option<usize>, &'m MindmapNode)>,
}

#[cfg(feature = "layout")]
fn node_size(node: &MindmapNode, metrics: &Metrics<'_>, depth: usize) -> (f64, f64) {
    let (lw, lh) = metrics.label_size(&node.label);
    let lh = lh.max(metrics.line_height());
    if metrics.is_cells() {
        let base = (lw.ceil() + 4.0, lh.ceil() + 2.0);
        return match node.shape {
            NodeShape::Text => (lw.ceil() + 2.0, lh.ceil()),
            NodeShape::Circle | NodeShape::Cloud | NodeShape::Bang | NodeShape::Hexagon => {
                (base.0 + 2.0, base.1)
            }
            _ => base,
        };
    }
    let pad = if depth == 0 { 20.0 } else { 10.0 };
    let (w, h) = (2.0f64.mul_add(pad, lw), lh + pad);
    match node.shape {
        NodeShape::Circle => {
            let d = w.max(h);
            (d, d)
        }
        NodeShape::Cloud | NodeShape::Bang => (w * 1.3, h * 1.5),
        NodeShape::Hexagon => (w + h / 2.0, h),
        _ => (w, h),
    }
}

#[cfg(feature = "layout")]
/// Total extent of a subtree across the stacking axis.
fn extent(node: &MindmapNode, metrics: &Metrics<'_>, depth: usize, gap: f64) -> f64 {
    let own = node_size(node, metrics, depth).1;
    if node.children.is_empty() {
        return own;
    }
    #[allow(clippy::cast_precision_loss)] // Child counts are small.
    let children: f64 = gap.mul_add(
        (node.children.len() - 1) as f64,
        node.children
            .iter()
            .map(|c| extent(c, metrics, depth + 1, gap))
            .sum::<f64>(),
    );
    own.max(children)
}

#[cfg(feature = "layout")]
impl<'m> Ctx<'m, '_> {
    /// Place `node` with its centre-y at `cy`, its near edge at `x` growing in `dir`.
    #[allow(clippy::too_many_arguments, clippy::many_single_char_names)] // Recursive placement state.
    fn place(
        &mut self,
        node: &'m MindmapNode,
        depth: usize,
        x: f64,
        cy: f64,
        dir: f64,
        branch: Option<u8>,
        parent: Option<usize>,
    ) {
        let metrics = self.metrics;
        let (w, h) = node_size(node, metrics, depth);
        let rect = if dir > 0.0 {
            Rect::new(x, cy - h / 2.0, w, h)
        } else {
            Rect::new(x - w, cy - h / 2.0, w, h)
        };
        let rect = if metrics.is_cells() {
            Rect::new(rect.x.round(), rect.y.round(), w, h)
        } else {
            rect
        };
        let index = self.placed.len();
        self.placed.push((
            Placed {
                rect,
                branch,
                depth,
            },
            parent,
            node,
        ));
        let gap = metrics.pick(12.0, 1.0);
        let level_gap = metrics.pick(50.0, 4.0);
        let total: f64 = gap.mul_add(
            f64::from(u32::try_from(node.children.len().saturating_sub(1)).unwrap_or(u32::MAX)),
            node.children
                .iter()
                .map(|c| extent(c, metrics, depth + 1, gap))
                .sum::<f64>(),
        );
        let mut y = cy - total / 2.0;
        let child_x = if dir > 0.0 {
            rect.right() + level_gap
        } else {
            rect.x - level_gap
        };
        for child in &node.children {
            let e = extent(child, metrics, depth + 1, gap);
            self.place(
                child,
                depth + 1,
                child_x,
                y + e / 2.0,
                dir,
                branch,
                Some(index),
            );
            y += e + gap;
        }
    }
}

#[cfg(feature = "layout")]
/// Lay out a mindmap.
#[must_use]
#[allow(clippy::too_many_lines)] // Balance, place, then emit edges and nodes.
pub fn layout(diagram: &Mindmap, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    let root = &diagram.root;
    let gap = metrics.pick(12.0, 1.0);
    let level_gap = metrics.pick(50.0, 4.0);
    // Balance branches: largest first onto the lighter side.
    let mut order: Vec<usize> = (0..root.children.len()).collect();
    order.sort_by(|&a, &b| {
        extent(&root.children[b], metrics, 1, gap)
            .total_cmp(&extent(&root.children[a], metrics, 1, gap))
            .then(a.cmp(&b))
    });
    let mut right: Vec<usize> = Vec::new();
    let mut left: Vec<usize> = Vec::new();
    let (mut right_size, mut left_size) = (0.0, 0.0);
    for index in order {
        let e = extent(&root.children[index], metrics, 1, gap) + gap;
        if right_size <= left_size {
            right.push(index);
            right_size += e;
        } else {
            left.push(index);
            left_size += e;
        }
    }
    right.sort_unstable();
    left.sort_unstable();
    let mut ctx = Ctx {
        metrics,
        placed: Vec::new(),
    };
    let (rw, rh) = node_size(root, metrics, 0);
    let root_rect = Rect::new(-rw / 2.0, -rh / 2.0, rw, rh);
    let root_rect = if metrics.is_cells() {
        Rect::new(root_rect.x.round(), root_rect.y.round(), rw, rh)
    } else {
        root_rect
    };
    ctx.placed.push((
        Placed {
            rect: root_rect,
            branch: None,
            depth: 0,
        },
        None,
        root,
    ));
    for (side, indices, dir) in [(right_size, &right, 1.0), (left_size, &left, -1.0)] {
        let mut y = -(side - gap) / 2.0;
        let x = if dir > 0.0 {
            root_rect.right() + level_gap
        } else {
            root_rect.x - level_gap
        };
        for &index in indices {
            let child = &root.children[index];
            let e = extent(child, metrics, 1, gap);
            #[allow(clippy::cast_possible_truncation)] // Branch colours wrap at 256.
            let branch = Some((index % 11 + 1) as u8);
            ctx.place(child, 1, x, y + e / 2.0, dir, branch, Some(0));
            y += e + gap;
        }
    }
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    let cells = metrics.is_cells();
    for (placed, parent, _) in &ctx.placed {
        let Some(parent) = parent else { continue };
        let from = ctx.placed[*parent].0.rect;
        let to = placed.rect;
        let rightward = to.center().x > from.center().x;
        let (start, end) = if cells {
            let sy = (from.y + (from.height - 1.0) / 2.0).floor();
            let ty = (to.y + (to.height - 1.0) / 2.0).floor();
            if rightward {
                (Point::new(from.right() - 1.0, sy), Point::new(to.x, ty))
            } else {
                (Point::new(from.x, sy), Point::new(to.right() - 1.0, ty))
            }
        } else if rightward {
            (
                Point::new(from.right(), from.center().y),
                Point::new(to.x, to.center().y),
            )
        } else {
            (
                Point::new(from.x, from.center().y),
                Point::new(to.right(), to.center().y),
            )
        };
        let points = if cells {
            vec![start, end]
        } else {
            let mid = f64::midpoint(start.x, end.x);
            vec![start, Point::new(mid, start.y), Point::new(mid, end.y), end]
        };
        let mut style = Style::default();
        if let Some(branch) = placed.branch {
            let _ = branch;
        }
        style.props.insert(
            "stroke-width".into(),
            if placed.depth <= 1 {
                "3".into()
            } else {
                "2".into()
            },
        );
        scene.items.push(Item::Edge(EdgeItem {
            id: format!("edge-{parent}"),
            points,
            curve: crate::config::CurveStyle::Basis,
            line: LineKind::Solid,
            start: Marker::None,
            end: Marker::None,
            role: placed.branch.map_or(Role::Edge, |_| Role::Edge),
            style,
            vertical: false,
            ..EdgeItem::default()
        }));
    }
    for (index, (placed, _, node)) in ctx.placed.iter().enumerate() {
        let role = placed.branch.map_or(Role::Node, Role::Series);
        let shape = match (node.shape, cells) {
            (NodeShape::Text, false) => NodeShape::RoundRect,
            (shape, _) => shape,
        };
        scene.items.push(Item::Node(NodeItem {
            id: node.id.clone().unwrap_or_else(|| format!("node-{index}")),
            shape,
            rect: placed.rect,
            label: node.label.clone(),
            role,
            classes: node.classes.clone(),
            ..NodeItem::default()
        }));
    }
    finish_scene(&mut scene, metrics.diagram_pad);
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    #[test]
    fn indentation_builds_the_tree() {
        let pre = preprocess("mindmap\n  root((mindmap))\n    Origins\n      Long history\n      ::icon(fa fa-book)\n      Popularisation\n    Research\n    id[Tools]:::urgent\n").unwrap();
        let map = parse(&pre).unwrap();
        assert_eq!(map.root.shape, NodeShape::Circle);
        assert_eq!(map.root.label.to_plain(), "mindmap");
        assert_eq!(map.root.children.len(), 3);
        assert_eq!(map.root.children[0].children.len(), 2);
        assert_eq!(
            map.root.children[0].children[0].icon.as_deref(),
            Some("fa fa-book")
        );
        assert_eq!(map.root.children[2].shape, NodeShape::Rect);
        assert_eq!(map.root.children[2].classes, vec!["urgent"]);
    }

    #[test]
    fn shapes_and_errors() {
        let pre = preprocess("mindmap\n root\n  a))bang((\n  b)cloud(\n  c{{hex}}\n  d(round)\n")
            .unwrap();
        let map = parse(&pre).unwrap();
        let shapes: Vec<NodeShape> = map.root.children.iter().map(|c| c.shape).collect();
        assert_eq!(
            shapes,
            vec![
                NodeShape::Bang,
                NodeShape::Cloud,
                NodeShape::Hexagon,
                NodeShape::RoundRect
            ]
        );
        let pre = preprocess("mindmap\n root\n second\n").unwrap();
        assert!(parse(&pre).unwrap_err().message.contains("one root"));
    }
}
