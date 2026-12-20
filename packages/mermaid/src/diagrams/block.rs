//! Block diagrams (`block-beta` / `block`): AST, parser, and a grid layout.
//!
//! Blocks fill a grid row by row: `columns N` sets the column count (`auto`, the default,
//! puts every block on one row), `id:N` makes a block span `N` columns, `space` / `space:N`
//! leaves gaps, and `block:id ... end` nests a grid of its own. Blocks take every flowchart
//! shape, block arrows (`id<["label"]>(right)`) point in a direction, and edges connect any
//! two blocks or groups.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "layout")]
use super::common::resolve_style;
use super::common::{parse_class_assign, parse_class_def};
#[cfg(feature = "layout")]
use crate::config::{Config, CurveStyle};
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::layout::graph::node_size;
#[cfg(feature = "layout")]
use crate::model::Direction;
#[cfg(feature = "layout")]
use crate::model::Role;
use crate::model::{LineKind, Marker, NodeShape};
#[cfg(feature = "layout")]
use crate::scene::{
    Anchor, ClusterItem, EdgeItem, Item, NodeItem, PlacedLabel, Point, PolygonItem, Rect, Scene,
    TextItem,
};
use crate::source::Preprocessed;
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::str_cells;
use crate::text::{Label, label_from_raw};

/// Where a block arrow points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ArrowDirection {
    /// `right`.
    Right,
    /// `left`.
    Left,
    /// `up`.
    Up,
    /// `down`.
    Down,
    /// `x`: both horizontal directions.
    X,
    /// `y`: both vertical directions.
    Y,
}

impl ArrowDirection {
    /// Parse a direction name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim() {
            "right" => Self::Right,
            "left" => Self::Left,
            "up" => Self::Up,
            "down" => Self::Down,
            "x" => Self::X,
            "y" => Self::Y,
            _ => return None,
        })
    }

    /// Whether the arrow runs horizontally.
    #[must_use]
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Right | Self::Left | Self::X)
    }
}

/// What a block is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockKind {
    /// A shaped node with a label (the id when none is given).
    Node {
        /// Outline.
        shape: NodeShape,
        /// Label.
        label: Label,
    },
    /// An empty grid cell (`space`).
    Space,
    /// A block arrow.
    Arrow {
        /// Label inside the arrow.
        label: Label,
        /// Where it points.
        direction: ArrowDirection,
    },
    /// A nested grid (`block:id ... end`).
    Group {
        /// Optional title (`block:id["Title"]`).
        label: Option<Label>,
        /// `columns` inside the group; `None` is `auto` (one row).
        columns: Option<usize>,
        /// Children in source order.
        children: Vec<Block>,
    },
}

/// A block in a grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// Id (generated for spaces and anonymous groups).
    pub id: String,
    /// Kind and contents.
    pub kind: BlockKind,
    /// Columns spanned (at least 1).
    pub width: usize,
    /// `class` / `:::` names.
    pub classes: Vec<String>,
    /// Inline `style`.
    pub style: Style,
    /// Source span.
    pub span: Span,
}

/// An edge between two blocks or groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockEdge {
    /// Source block id.
    pub from: String,
    /// Target block id.
    pub to: String,
    /// Label.
    pub label: Option<Label>,
    /// Line style.
    pub line: LineKind,
    /// Decoration at the source.
    pub start: Marker,
    /// Decoration at the target.
    pub end: Marker,
    /// Source span.
    pub span: Span,
}

/// A parsed block diagram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockDiagram {
    /// Top-level `columns`; `None` is `auto` (one row).
    pub columns: Option<usize>,
    /// Top-level blocks in source order.
    pub blocks: Vec<Block>,
    /// Edges in source order.
    pub edges: Vec<BlockEdge>,
    /// `classDef` styles.
    pub class_defs: BTreeMap<String, Style>,
}

impl BlockDiagram {
    /// Find a block (at any depth) by id.
    #[must_use]
    pub fn block(&self, id: &str) -> Option<&Block> {
        fn find<'a>(blocks: &'a [Block], id: &str) -> Option<&'a Block> {
            blocks.iter().find_map(|b| {
                if b.id == id {
                    Some(b)
                } else if let BlockKind::Group { children, .. } = &b.kind {
                    find(children, id)
                } else {
                    None
                }
            })
        }
        find(&self.blocks, id)
    }
}

/// One token of a block line.
enum Token {
    Block(Block),
    Edge {
        label: Option<Label>,
        line: LineKind,
        start: Marker,
        end: Marker,
        span: Span,
    },
}

const fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Shape openers, longest first, with their closers.
const OPENERS: &[(&str, &[(&str, NodeShape)])] = &[
    ("(((", &[(")))", NodeShape::DoubleCircle)]),
    ("((", &[("))", NodeShape::Circle)]),
    ("([", &[("])", NodeShape::Stadium)]),
    ("(", &[(")", NodeShape::RoundRect)]),
    ("[[", &[("]]", NodeShape::Subroutine)]),
    ("[(", &[(")]", NodeShape::Cylinder)]),
    (
        "[/",
        &[("/]", NodeShape::LeanRight), ("\\]", NodeShape::Trapezoid)],
    ),
    (
        "[\\",
        &[
            ("\\]", NodeShape::LeanLeft),
            ("/]", NodeShape::TrapezoidTop),
        ],
    ),
    ("[", &[("]", NodeShape::Rect)]),
    ("{{", &[("}}", NodeShape::Hexagon)]),
    ("{", &[("}", NodeShape::Diamond)]),
    (">", &[("]", NodeShape::Asymmetric)]),
];

/// A line cursor.
struct LineParser<'a> {
    text: &'a str,
    base: usize,
    pos: usize,
    spaces: &'a mut usize,
}

impl LineParser<'_> {
    fn rest(&self) -> &str {
        &self.text[self.pos..]
    }

    const fn span(&self, start: usize, end: usize) -> Span {
        Span::new(self.base + start, self.base + end)
    }

    fn skip_spaces(&mut self) {
        let rest = self.rest();
        self.pos += rest.len() - rest.trim_start().len();
    }

    fn error(&self, start: usize, message: impl Into<String>) -> ParseError {
        ParseError::new(self.span(start, self.text.len().max(start + 1)), message)
    }

    /// Read a label up to `close`, honouring a quoted label.
    fn label_until(&mut self, close: &str, open_at: usize) -> ParseResult<String> {
        let rest = self.rest();
        let leading = rest.len() - rest.trim_start().len();
        let (search_from, quoted) = if rest[leading..].starts_with('"') {
            let Some(end) = rest[leading + 1..].find('"') else {
                return Err(self.error(open_at, "unterminated string"));
            };
            (leading + 1 + end + 1, true)
        } else {
            (0, false)
        };
        let Some(found) = rest[search_from..].find(close) else {
            return Err(self
                .error(open_at, format!("`{close}` expected to close the label"))
                .with_help(format!("close the label with `{close}`")));
        };
        let at = search_from + found;
        let raw = rest[..at].trim().to_string();
        if quoted && !rest[search_from..at].trim().is_empty() {
            return Err(self.error(self.pos + search_from, "unexpected text after quoted label"));
        }
        self.pos += at + close.len();
        Ok(raw)
    }

    fn shape(&mut self) -> ParseResult<Option<(NodeShape, Label)>> {
        let start = self.pos;
        for (open, closers) in OPENERS {
            if !self.rest().starts_with(open) {
                continue;
            }
            self.pos += open.len();
            let rest = self.rest();
            let mut best: Option<(usize, &str, NodeShape)> = None;
            let leading = rest.len() - rest.trim_start().len();
            let from = if rest[leading..].starts_with('"') {
                rest[leading + 1..].find('"').map_or(0, |e| leading + e + 2)
            } else {
                0
            };
            for (close, shape) in *closers {
                if let Some(found) = rest[from..].find(close)
                    && best.is_none_or(|(b, _, _)| from + found < b)
                {
                    best = Some((from + found, close, *shape));
                }
            }
            let Some((_, close, shape)) = best else {
                let expected: Vec<String> = closers.iter().map(|(c, _)| format!("`{c}`")).collect();
                return Err(ParseError::new(
                    self.span(start, start + open.len()),
                    format!("block shape `{open}` is not closed"),
                )
                .with_help(format!("close it with {}", expected.join(" or "))));
            };
            let raw = self.label_until(close, start)?;
            return Ok(Some((shape, label_from_raw(&raw))));
        }
        Ok(None)
    }

    /// `:N` width suffix.
    fn width(&mut self) -> ParseResult<usize> {
        if !self.rest().starts_with(':') || self.rest().starts_with(":::") {
            return Ok(1);
        }
        let start = self.pos;
        self.pos += 1;
        let digits: String = self
            .rest()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if digits.is_empty() {
            return Err(self
                .error(start, "expected a column count after `:`")
                .with_help("write `id:2` to span two columns"));
        }
        self.pos += digits.len();
        let width: usize = digits.parse().unwrap_or(1);
        if width == 0 {
            return Err(self.error(start, "a block must span at least one column"));
        }
        Ok(width.min(1000))
    }

    fn classes(&mut self) -> Vec<String> {
        if !self.rest().starts_with(":::") {
            return Vec::new();
        }
        self.pos += 3;
        let name: String = self
            .rest()
            .chars()
            .take_while(|c| is_id_char(*c) || *c == '-' || *c == ',')
            .collect();
        self.pos += name.len();
        name.split(',')
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn edge(&mut self) -> ParseResult<Option<Token>> {
        let start = self.pos;
        let rest = self.rest();
        // `-- label -->` / `-- "label" -->`.
        if rest.starts_with("-- ") || rest.starts_with("== ") || rest.starts_with("-. ") {
            let body = &rest[3..];
            let ends = ["-->", "---", "==>", "===", "-.->", "-.-"];
            if let Some((at, end)) = ends
                .iter()
                .filter_map(|e| body.find(e).map(|i| (i, *e)))
                .min_by_key(|(i, _)| *i)
            {
                let raw = body[..at].trim();
                let label = label_from_raw(raw);
                self.pos += 3 + at + end.len();
                let (line, marker) = op_style(end);
                return Ok(Some(Token::Edge {
                    label: (!label.is_empty()).then_some(label),
                    line,
                    start: Marker::None,
                    end: marker,
                    span: self.span(start, self.pos),
                }));
            }
        }
        let Some(op) = OPS.iter().find(|op| rest.starts_with(**op)) else {
            return Ok(None);
        };
        self.pos += op.len();
        let (line, end) = op_style(op);
        let start_marker = if op.starts_with('<') {
            Marker::Arrow
        } else {
            Marker::None
        };
        let label = if self.rest().starts_with('|') {
            let open = self.pos;
            self.pos += 1;
            let raw = self.label_until("|", open)?;
            let parsed = label_from_raw(&raw);
            (!parsed.is_empty()).then_some(parsed)
        } else {
            None
        };
        Ok(Some(Token::Edge {
            label,
            line,
            start: start_marker,
            end,
            span: self.span(start, self.pos),
        }))
    }

    fn block(&mut self) -> ParseResult<Block> {
        let start = self.pos;
        let id: String = self.rest().chars().take_while(|c| is_id_char(*c)).collect();
        if id.is_empty() {
            let found = self.rest().chars().next().unwrap_or(' ');
            return Err(self
                .error(start, format!("unexpected `{found}`"))
                .with_help("expected a block id such as `A`, `A[\"Label\"]` or `space`"));
        }
        self.pos += id.len();
        if id == "space" {
            let width = self.width()?;
            *self.spaces += 1;
            return Ok(Block {
                id: format!("space-{}", *self.spaces),
                kind: BlockKind::Space,
                width,
                classes: Vec::new(),
                style: Style::default(),
                span: self.span(start, self.pos),
            });
        }
        let kind = if self.rest().starts_with("<[") {
            let open = self.pos;
            self.pos += 2;
            let raw = self.label_until("]>", open)?;
            if !self.rest().starts_with('(') {
                return Err(self.error(self.pos, "block arrow needs a direction")
                    .with_help("write `id<[\"label\"]>(right)`; directions are right, left, up, down, x and y"));
            }
            self.pos += 1;
            let close = self
                .rest()
                .find(')')
                .ok_or_else(|| self.error(open, "`(` is not closed"))?;
            let name = self.rest()[..close].to_string();
            let direction = ArrowDirection::parse(&name).ok_or_else(|| {
                self.error(self.pos, format!("unknown arrow direction `{name}`"))
                    .with_help("use right, left, up, down, x or y")
            })?;
            self.pos += close + 1;
            BlockKind::Arrow {
                label: label_from_raw(&raw),
                direction,
            }
        } else if let Some((shape, label)) = self.shape()? {
            BlockKind::Node { shape, label }
        } else {
            BlockKind::Node {
                shape: NodeShape::Rect,
                label: Label::plain(&id),
            }
        };
        let classes = self.classes();
        let width = self.width()?;
        let mut classes = classes;
        classes.extend(self.classes());
        Ok(Block {
            id,
            kind,
            width,
            classes,
            style: Style::default(),
            span: self.span(start, self.pos),
        })
    }

    fn tokens(&mut self) -> ParseResult<Vec<Token>> {
        let mut out = Vec::new();
        loop {
            self.skip_spaces();
            if self.pos >= self.text.len() || self.rest().starts_with(';') {
                break;
            }
            if let Some(edge) = self.edge()? {
                out.push(edge);
            } else {
                out.push(Token::Block(self.block()?));
            }
        }
        Ok(out)
    }
}

/// Edge operators, longest first.
const OPS: &[&str] = &[
    "<-->", "<==>", "-.->", "-.-", "-->", "---", "==>", "===", "--x", "--o", "~~~",
];

fn op_style(op: &str) -> (LineKind, Marker) {
    let line = if op.contains('=') {
        LineKind::Thick
    } else if op.contains('.') {
        LineKind::Dotted
    } else if op == "~~~" {
        LineKind::Invisible
    } else {
        LineKind::Solid
    };
    let end = if op.ends_with('>') {
        Marker::Arrow
    } else if op.ends_with('x') {
        Marker::Cross
    } else if op.ends_with('o') {
        Marker::Circle
    } else {
        Marker::None
    };
    (line, end)
}

/// A group being parsed.
struct Open {
    block: Option<Block>,
    columns: Option<usize>,
    children: Vec<Block>,
}

/// Parse a block diagram.
///
/// # Errors
/// Returns an error for malformed blocks, shapes, widths and edges, unbalanced
/// `block` / `end`, duplicate ids, and edges to unknown blocks.
#[allow(clippy::too_many_lines)] // One arm per statement.
pub fn parse(pre: &Preprocessed) -> ParseResult<BlockDiagram> {
    let src = pre.body.as_str();
    let start = pre.keyword_span.end;
    let header_end = src[start..].find('\n').map_or(src.len(), |i| start + i);
    let mut diagram = BlockDiagram::default();
    let mut stack = vec![Open {
        block: None,
        columns: None,
        children: Vec::new(),
    }];
    let mut spaces = 0usize;
    let mut groups = 0usize;
    let mut class_assigns: Vec<(Vec<String>, Vec<String>, Span)> = Vec::new();
    let mut styles: Vec<(String, Style, Span)> = Vec::new();
    let mut lines: Vec<(Span, &str)> = Vec::new();
    // The header line may carry content after the keyword (`block-beta columns 3`).
    let header = src[start..header_end].trim();
    if !header.is_empty() {
        let offset = start + src[start..header_end].find(header).unwrap_or(0);
        lines.push((Span::new(offset, offset + header.len()), header));
    }
    lines.extend(crate::parse_util::lines_from(src, header_end));
    for (span, line) in lines {
        let line = line.trim_end_matches(';').trim();
        if line.is_empty() {
            continue;
        }
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match word {
            "columns" => {
                let value = rest.trim();
                let columns = if value == "auto" {
                    None
                } else {
                    Some(
                        value
                            .parse::<usize>()
                            .ok()
                            .filter(|n| *n > 0)
                            .ok_or_else(|| {
                                ParseError::new(span, format!("`{value}` is not a column count"))
                                    .with_help("write `columns 3` or `columns auto`")
                            })?
                            .min(1000),
                    )
                };
                if let Some(top) = stack.last_mut() {
                    top.columns = columns;
                }
                continue;
            }
            "end" => {
                if stack.len() < 2 {
                    return Err(ParseError::new(span, "`end` without an open `block`"));
                }
                let open = stack.pop().unwrap_or(Open {
                    block: None,
                    columns: None,
                    children: Vec::new(),
                });
                let Some(mut block) = open.block else {
                    continue;
                };
                if let BlockKind::Group {
                    columns, children, ..
                } = &mut block.kind
                {
                    *columns = open.columns;
                    *children = open.children;
                }
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(block);
                }
                continue;
            }
            "classDef" => {
                let (names, style) = parse_class_def(rest).ok_or_else(|| {
                    ParseError::new(span, "malformed classDef")
                        .with_help("write `classDef blue fill:#66f,stroke:#333`")
                })?;
                for name in names {
                    diagram.class_defs.insert(name, style.clone());
                }
                continue;
            }
            "class" => {
                let (ids, classes) = parse_class_assign(rest).ok_or_else(|| {
                    ParseError::new(span, "malformed class statement")
                        .with_help("write `class A,B blue`")
                })?;
                class_assigns.push((ids, classes, span));
                continue;
            }
            "style" => {
                let (id, css) = rest.trim().split_once(char::is_whitespace).ok_or_else(|| {
                    ParseError::new(span, "malformed style statement")
                        .with_help("write `style A fill:#969,stroke:#333`")
                })?;
                styles.push((id.to_string(), Style::parse(css.trim()), span));
                continue;
            }
            _ => {}
        }
        if line == "block" || line.starts_with("block:") || line.starts_with("block ") {
            let after = line["block".len()..].trim_start_matches(':');
            let mut parser = LineParser {
                text: after,
                base: span.start + (line.len() - after.len()),
                pos: 0,
                spaces: &mut spaces,
            };
            let (id, label) = if after.trim().is_empty() {
                groups += 1;
                (format!("group-{groups}"), None)
            } else {
                let id: String = after.chars().take_while(|c| is_id_char(*c)).collect();
                if id.is_empty() {
                    return Err(ParseError::new(span, "expected a group id after `block:`")
                        .with_help("write `block:group1` or `block:group1:2`"));
                }
                parser.pos = id.len();
                let label = parser.shape()?.map(|(_, label)| label);
                (id, label)
            };
            let width = if after.trim().is_empty() {
                1
            } else {
                parser.width()?
            };
            parser.skip_spaces();
            if parser.pos < after.len() {
                return Err(parser
                    .error(parser.pos, "unexpected text after the group header")
                    .with_help("put the group's blocks on the following lines, then `end`"));
            }
            stack.push(Open {
                block: Some(Block {
                    id,
                    kind: BlockKind::Group {
                        label,
                        columns: None,
                        children: Vec::new(),
                    },
                    width,
                    classes: Vec::new(),
                    style: Style::default(),
                    span,
                }),
                columns: None,
                children: Vec::new(),
            });
            continue;
        }
        let mut parser = LineParser {
            text: line,
            base: span.start,
            pos: 0,
            spaces: &mut spaces,
        };
        let tokens = parser.tokens()?;
        let has_edges = tokens.iter().any(|t| matches!(t, Token::Edge { .. }));
        let mut previous: Option<String> = None;
        let mut pending: Option<Token> = None;
        for token in tokens {
            match token {
                Token::Block(block) => {
                    let id = block.id.clone();
                    if let Some(Token::Edge {
                        label,
                        line,
                        start,
                        end,
                        span,
                    }) = pending.take()
                    {
                        let Some(from) = previous.clone() else {
                            return Err(ParseError::new(span, "edge without a source block"));
                        };
                        diagram.edges.push(BlockEdge {
                            from,
                            to: id.clone(),
                            label,
                            line,
                            start,
                            end,
                            span,
                        });
                    }
                    // In an edge line, a bare id refers to an existing block.
                    let bare = matches!(&block.kind, BlockKind::Node { shape: NodeShape::Rect, label } if label.to_plain() == block.id)
                        && block.width == 1;
                    // A shaped block in an edge line redefines an existing bare block.
                    if has_edges
                        && !bare
                        && !matches!(block.kind, BlockKind::Space)
                        && let Some(existing) = stack
                            .iter_mut()
                            .find_map(|open| find_mut(&mut open.children, &id))
                    {
                        existing.kind = block.kind;
                        existing.classes.extend(block.classes);
                    } else if (!has_edges || !(bare || matches!(block.kind, BlockKind::Space)))
                        && let Some(top) = stack.last_mut()
                    {
                        top.children.push(block);
                    }
                    previous = Some(id);
                }
                edge @ Token::Edge { .. } => {
                    if pending.is_some() || previous.is_none() {
                        let Token::Edge { span, .. } = edge else {
                            continue;
                        };
                        return Err(ParseError::new(span, "edge without a source block")
                            .with_help("write edges as `A --> B`"));
                    }
                    pending = Some(edge);
                }
            }
        }
        if let Some(Token::Edge { span, .. }) = pending {
            return Err(ParseError::new(span, "edge without a target block")
                .with_help("write edges as `A --> B`"));
        }
    }
    if stack.len() > 1 {
        let open = stack
            .last()
            .and_then(|o| o.block.as_ref())
            .map_or(pre.keyword_span, |b| b.span);
        return Err(
            ParseError::new(open, "`block` is not closed").with_help("close the group with `end`")
        );
    }
    let root = stack.pop().unwrap_or(Open {
        block: None,
        columns: None,
        children: Vec::new(),
    });
    diagram.columns = root.columns;
    diagram.blocks = root.children;
    // Ids must be unique.
    let mut seen = BTreeSet::new();
    check_unique(&diagram.blocks, &mut seen)?;
    for edge in &diagram.edges {
        for id in [&edge.from, &edge.to] {
            if !seen.contains(id.as_str()) {
                return Err(ParseError::new(edge.span, format!("unknown block `{id}`"))
                    .with_help("define the block before connecting it"));
            }
        }
    }
    for (ids, classes, span) in class_assigns {
        for id in ids {
            let block = find_mut(&mut diagram.blocks, &id)
                .ok_or_else(|| ParseError::new(span, format!("unknown block `{id}`")))?;
            block.classes.extend(classes.iter().cloned());
        }
    }
    for (id, style, span) in styles {
        let block = find_mut(&mut diagram.blocks, &id)
            .ok_or_else(|| ParseError::new(span, format!("unknown block `{id}`")))?;
        block.style.extend(&style);
    }
    if diagram.blocks.is_empty() {
        return Err(
            ParseError::new(pre.keyword_span, "block diagram has no blocks")
                .with_help("add blocks such as `a b c` on the following lines"),
        );
    }
    Ok(diagram)
}

fn check_unique<'a>(blocks: &'a [Block], seen: &mut BTreeSet<&'a str>) -> ParseResult<()> {
    for block in blocks {
        if !matches!(block.kind, BlockKind::Space) && !seen.insert(block.id.as_str()) {
            return Err(ParseError::new(
                block.span,
                format!("block `{}` is defined twice", block.id),
            )
            .with_help("give every block its own id"));
        }
        if let BlockKind::Group { children, .. } = &block.kind {
            check_unique(children, seen)?;
        }
    }
    Ok(())
}

fn find_mut<'a>(blocks: &'a mut [Block], id: &str) -> Option<&'a mut Block> {
    for block in blocks {
        if block.id == id {
            return Some(block);
        }
        if let BlockKind::Group { children, .. } = &mut block.kind
            && let Some(found) = find_mut(children, id)
        {
            return Some(found);
        }
    }
    None
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(diagram: &BlockDiagram) -> usize {
    fn count(blocks: &[Block]) -> usize {
        blocks
            .iter()
            .map(|b| match &b.kind {
                BlockKind::Group { children, .. } => 1 + count(children),
                _ => 1,
            })
            .sum()
    }
    count(&diagram.blocks) + diagram.edges.len()
}

#[cfg(feature = "layout")]
/// Grid spacing for one unit system.
struct Spacing {
    gap_x: f64,
    gap_y: f64,
    pad_x: f64,
    pad_y: f64,
}

#[cfg(feature = "layout")]
/// A grid: column count, each child's (column, row), and row count.
struct Grid {
    columns: usize,
    cells: Vec<(usize, usize, usize)>,
    rows: usize,
}

#[cfg(feature = "layout")]
fn grid(children: &[Block], columns: Option<usize>) -> Grid {
    let columns = columns
        .unwrap_or_else(|| children.iter().map(|c| c.width).sum::<usize>())
        .max(1);
    let mut cells = Vec::with_capacity(children.len());
    let (mut col, mut row) = (0usize, 0usize);
    for child in children {
        let span = child.width.min(columns);
        if col > 0 && col + span > columns {
            col = 0;
            row += 1;
        }
        cells.push((col, row, span));
        col += span;
        if col >= columns {
            col = 0;
            row += 1;
        }
    }
    let rows = cells.last().map_or(0, |&(_, r, _)| r + 1);
    Grid {
        columns,
        cells,
        rows,
    }
}

#[cfg(feature = "layout")]
struct Layouter<'a> {
    metrics: &'a Metrics<'a>,
    space: Spacing,
    cells: bool,
    rects: BTreeMap<String, Rect>,
}

#[cfg(feature = "layout")]
impl Layouter<'_> {
    fn arrow_text(label: &Label, direction: ArrowDirection) -> String {
        let text = label.to_plain().replace('\n', " ");
        let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}');
        let (before, after) = match direction {
            ArrowDirection::Right => ("", "→"),
            ArrowDirection::Left => ("←", ""),
            ArrowDirection::Up => ("↑", ""),
            ArrowDirection::Down => ("", "↓"),
            ArrowDirection::X => ("←", "→"),
            ArrowDirection::Y => ("↕", ""),
        };
        [before, text, after]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn title_height(&self, label: Option<&Label>) -> f64 {
        match label {
            Some(label) if !label.is_empty() && !self.cells => {
                self.metrics.label_size(label).1 + 4.0
            }
            _ => 0.0,
        }
    }

    /// Natural size of a block.
    fn natural(&self, block: &Block) -> (f64, f64) {
        match &block.kind {
            BlockKind::Node { shape, label } => {
                node_size(*shape, label, self.metrics, Direction::TopBottom)
            }
            BlockKind::Space => (0.0, 0.0),
            BlockKind::Arrow { label, direction } => {
                if self.cells {
                    #[allow(clippy::cast_precision_loss)] // Short labels.
                    let w = str_cells(&Self::arrow_text(label, *direction)) as f64;
                    (w + 2.0, 1.0)
                } else {
                    let (w, h) = self.metrics.label_size(label);
                    if direction.is_horizontal() {
                        (w + 50.0, h.max(16.0) + 24.0)
                    } else {
                        (w.mul_add(1.35, 16.0), h.max(16.0) + 44.0)
                    }
                }
            }
            BlockKind::Group {
                label,
                columns,
                children,
            } => {
                let (w, h) = self.grid_natural(children, *columns);
                let (tw, _) = label
                    .as_ref()
                    .map_or((0.0, 0.0), |l| self.metrics.label_size(l));
                (
                    2.0f64
                        .mul_add(self.space.pad_x, w)
                        .max(2.0f64.mul_add(self.space.pad_x, tw)),
                    2.0f64.mul_add(self.space.pad_y, h) + self.title_height(label.as_ref()),
                )
            }
        }
    }

    /// Column width and row heights of a grid at natural size.
    fn grid_metrics(&self, children: &[Block], g: &Grid) -> (f64, Vec<f64>) {
        let min_row = if self.cells {
            1.0
        } else {
            self.metrics.line_height()
        };
        let mut column_w: f64 = 0.0;
        let mut rows = vec![0.0_f64; g.rows];
        for (child, &(_, row, span)) in children.iter().zip(&g.cells) {
            let (w, h) = self.natural(child);
            #[allow(clippy::cast_precision_loss)] // Spans are small.
            let span_f = span as f64;
            column_w = column_w.max((span_f - 1.0).mul_add(-self.space.gap_x, w) / span_f);
            rows[row] = rows[row].max(h);
        }
        for row in &mut rows {
            *row = row.max(min_row);
        }
        if self.cells {
            column_w = column_w.ceil();
        }
        (column_w, rows)
    }

    fn grid_natural(&self, children: &[Block], columns: Option<usize>) -> (f64, f64) {
        let g = grid(children, columns);
        let (column_w, rows) = self.grid_metrics(children, &g);
        #[allow(clippy::cast_precision_loss)] // Grid sizes are small.
        let w = (g.columns as f64).mul_add(column_w, (g.columns as f64 - 1.0) * self.space.gap_x);
        #[allow(clippy::cast_precision_loss)] // Grid sizes are small.
        let h = (rows.len().saturating_sub(1) as f64)
            .mul_add(self.space.gap_y, rows.iter().sum::<f64>());
        (w, h)
    }

    /// Place a grid's children inside `area`, recursing into groups.
    #[allow(clippy::many_single_char_names)] // Grid geometry: x, y, w, h, n.
    fn place(
        &mut self,
        children: &[Block],
        columns: Option<usize>,
        area: Rect,
        out: &mut Vec<Item>,
    ) {
        let g = grid(children, columns);
        let (_, natural_rows) = self.grid_metrics(children, &g);
        #[allow(clippy::cast_precision_loss)] // Grid sizes are small.
        let n = g.columns as f64;
        let mut column_w = (n - 1.0).mul_add(-self.space.gap_x, area.width) / n;
        let mut extra_x = 0.0;
        if self.cells {
            let floor = column_w.floor();
            extra_x = n.mul_add(-floor, (n - 1.0).mul_add(-self.space.gap_x, area.width));
            column_w = floor;
        }
        // Spread spare height over the rows.
        #[allow(clippy::cast_precision_loss)] // Grid sizes are small.
        let natural_h = (natural_rows.len().saturating_sub(1) as f64)
            .mul_add(self.space.gap_y, natural_rows.iter().sum::<f64>());
        let spare = (area.height - natural_h).max(0.0);
        #[allow(clippy::cast_precision_loss)] // Grid sizes are small.
        let per_row = if natural_rows.is_empty() {
            0.0
        } else {
            spare / natural_rows.len() as f64
        };
        let mut rows = Vec::with_capacity(natural_rows.len());
        let mut y = area.y;
        let mut used = 0.0;
        for (index, h) in natural_rows.iter().enumerate() {
            let mut h = h + per_row;
            if self.cells {
                h = h.floor();
                if index + 1 == natural_rows.len() {
                    #[allow(clippy::cast_precision_loss)] // Row counts are small.
                    let gaps = index as f64;
                    h = self.space.gap_y.mul_add(-gaps, area.height - used).max(h);
                }
            }
            rows.push((y, h));
            used += h;
            y += h + self.space.gap_y;
        }
        for (child, &(col, row, span)) in children.iter().zip(&g.cells) {
            #[allow(clippy::cast_precision_loss)] // Grid sizes are small.
            let (col_f, span_f) = (col as f64, span as f64);
            let x = col_f.mul_add(column_w + self.space.gap_x, area.x);
            let mut w = (span_f - 1.0).mul_add(self.space.gap_x, span_f * column_w);
            if col + span == g.columns {
                w += extra_x;
            }
            let (y, h) = rows[row];
            let rect = Rect::new(x, y, w, h);
            self.emit(child, rect, out);
        }
    }

    fn emit(&mut self, block: &Block, rect: Rect, out: &mut Vec<Item>) {
        match &block.kind {
            BlockKind::Space => {}
            BlockKind::Node { .. } => {
                self.rects.insert(block.id.clone(), rect);
            }
            BlockKind::Arrow { direction, .. } => {
                // Arrows keep their natural thickness, centred in their cell, and stretch
                // only along their direction.
                let (w, h) = self.natural(block);
                let (w, h) = if direction.is_horizontal() {
                    (rect.width, h.min(rect.height))
                } else {
                    (w.min(rect.width), rect.height)
                };
                let mut placed = Rect::centered(rect.center(), w, h);
                if self.cells {
                    placed = Rect::new(placed.x.floor(), placed.y.floor(), w, h);
                }
                self.rects.insert(block.id.clone(), placed);
            }
            BlockKind::Group {
                label,
                columns,
                children,
            } => {
                self.rects.insert(block.id.clone(), rect);
                let title_h = self.title_height(label.as_ref());
                out.push(Item::Cluster(ClusterItem {
                    id: block.id.clone(),
                    rect,
                    label: label.clone().unwrap_or_default(),
                    title_height: title_h,
                    role: Role::Cluster,
                    style: block.style.clone(),
                }));
                let inner = Rect::new(
                    rect.x + self.space.pad_x,
                    rect.y + self.space.pad_y + title_h,
                    2.0f64.mul_add(-self.space.pad_x, rect.width),
                    2.0f64.mul_add(-self.space.pad_y, rect.height) - title_h,
                );
                self.place(children, *columns, inner, out);
            }
        }
    }
}

#[cfg(feature = "layout")]
/// Route an edge between two rectangles: (points, vertical flow).
fn route(a: Rect, b: Rect, cells: bool) -> (Vec<Point>, bool) {
    let inset = if cells { 1.0 } else { 0.0 };
    // Rows / columns strictly inside each box (cells exclude the border lines).
    let (a_top, a_bottom) = (a.y + inset, a.bottom() - 1.0 - inset);
    let (b_top, b_bottom) = (b.y + inset, b.bottom() - 1.0 - inset);
    let (a_left, a_right) = (a.x + inset, a.right() - 1.0 - inset);
    let (b_left, b_right) = (b.x + inset, b.right() - 1.0 - inset);
    let right_edge = |r: Rect| if cells { r.right() - 1.0 } else { r.right() };
    let bottom_edge = |r: Rect| if cells { r.bottom() - 1.0 } else { r.bottom() };
    let mid = |lo: f64, hi: f64| {
        let m = f64::midpoint(lo, hi);
        if cells { m.floor() } else { m }
    };
    let rows_shared = if cells {
        (a_top.max(b_top), a_bottom.min(b_bottom))
    } else {
        (a.y.max(b.y), a.bottom().min(b.bottom()))
    };
    let cols_shared = if cells {
        (a_left.max(b_left), a_right.min(b_right))
    } else {
        (a.x.max(b.x), a.right().min(b.right()))
    };
    if rows_shared.1 >= rows_shared.0 && (b.x >= a.right() || a.x >= b.right()) {
        let y = mid(rows_shared.0, rows_shared.1);
        let (from, to) = if b.x >= a.right() {
            (right_edge(a), b.x)
        } else {
            (a.x, right_edge(b))
        };
        return (vec![Point::new(from, y), Point::new(to, y)], false);
    }
    if cols_shared.1 >= cols_shared.0 && (b.y >= a.bottom() || a.y >= b.bottom()) {
        let x = mid(cols_shared.0, cols_shared.1);
        let (from, to) = if b.y >= a.bottom() {
            (bottom_edge(a), b.y)
        } else {
            (a.y, bottom_edge(b))
        };
        return (vec![Point::new(x, from), Point::new(x, to)], true);
    }
    // Neither overlaps: leave through the top or bottom and turn once between the rows.
    let below = b.center().y >= a.center().y;
    let ax = if cells {
        a.center().x.floor()
    } else {
        a.center().x
    };
    let bx = if cells {
        b.center().x.floor()
    } else {
        b.center().x
    };
    let (sy, ey) = if below {
        (bottom_edge(a), b.y)
    } else {
        (a.y, bottom_edge(b))
    };
    if cells {
        return (vec![Point::new(ax, sy), Point::new(bx, ey)], true);
    }
    let turn = f64::midpoint(sy, ey);
    (
        vec![
            Point::new(ax, sy),
            Point::new(ax, turn),
            Point::new(bx, turn),
            Point::new(bx, ey),
        ],
        true,
    )
}

#[cfg(feature = "layout")]
#[allow(clippy::many_single_char_names)] // Polygon corners as x, y, w, h, l, r, t, b.
fn arrow_polygon(rect: Rect, direction: ArrowDirection) -> Vec<Point> {
    let p = Point::new;
    let (x, y, w, h) = (rect.x, rect.y, rect.width, rect.height);
    match direction {
        ArrowDirection::Right | ArrowDirection::Left | ArrowDirection::X => {
            let head = (h / 2.0).min(w / 3.0);
            let (t, b) = (h.mul_add(0.25, y), h.mul_add(0.75, y));
            let (l, r) = (x, x + w);
            let left_head = !matches!(direction, ArrowDirection::Right);
            let right_head = !matches!(direction, ArrowDirection::Left);
            let mut points = Vec::new();
            if left_head {
                points.extend([
                    p(l + head, b),
                    p(l + head, y + h),
                    p(l, y + h / 2.0),
                    p(l + head, y),
                    p(l + head, t),
                ]);
            } else {
                points.extend([p(l, b), p(l, t)]);
            }
            if right_head {
                points.extend([
                    p(r - head, t),
                    p(r - head, y),
                    p(r, y + h / 2.0),
                    p(r - head, y + h),
                    p(r - head, b),
                ]);
            } else {
                points.extend([p(r, t), p(r, b)]);
            }
            points
        }
        ArrowDirection::Up | ArrowDirection::Down | ArrowDirection::Y => {
            let head = (w / 2.0).min(h / 3.0);
            let (l, r) = (w.mul_add(0.12, x), w.mul_add(0.88, x));
            let (top, bottom) = (y, y + h);
            let top_head = !matches!(direction, ArrowDirection::Down);
            let bottom_head = !matches!(direction, ArrowDirection::Up);
            let mut points = Vec::new();
            if top_head {
                points.extend([
                    p(l, top + head),
                    p(x, top + head),
                    p(x + w / 2.0, top),
                    p(x + w, top + head),
                    p(r, top + head),
                ]);
            } else {
                points.extend([p(l, top), p(r, top)]);
            }
            if bottom_head {
                points.extend([
                    p(r, bottom - head),
                    p(x + w, bottom - head),
                    p(x + w / 2.0, bottom),
                    p(x, bottom - head),
                    p(l, bottom - head),
                ]);
            } else {
                points.extend([p(r, bottom), p(l, bottom)]);
            }
            points
        }
    }
}

#[cfg(feature = "layout")]
/// Lay out a block diagram.
#[must_use]
#[allow(clippy::too_many_lines)] // Grid, blocks, then edges.
pub fn layout(diagram: &BlockDiagram, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    let cells = metrics.is_cells();
    let space = if cells {
        Spacing {
            gap_x: 3.0,
            gap_y: 1.0,
            pad_x: 2.0,
            pad_y: 2.0,
        }
    } else {
        Spacing {
            gap_x: 16.0,
            gap_y: 16.0,
            pad_x: 12.0,
            pad_y: 12.0,
        }
    };
    let mut layouter = Layouter {
        metrics,
        space,
        cells,
        rects: BTreeMap::new(),
    };
    let (total_w, total_h) = layouter.grid_natural(&diagram.blocks, diagram.columns);
    let mut items = Vec::new();
    layouter.place(
        &diagram.blocks,
        diagram.columns,
        Rect::new(0.0, 0.0, total_w, total_h),
        &mut items,
    );
    let rects = std::mem::take(&mut layouter.rects);
    // Edges.
    for (index, edge) in diagram.edges.iter().enumerate() {
        let (Some(&from), Some(&to)) = (rects.get(&edge.from), rects.get(&edge.to)) else {
            continue;
        };
        let (points, vertical) = route(from, to, cells);
        let label = edge.label.as_ref().map(|label| {
            let (lw, lh) = metrics.label_size(label);
            let count = points.len();
            let (first, second) = (points[(count - 1) / 2], points[count / 2]);
            let mut center = Point::new(
                f64::midpoint(first.x, second.x),
                f64::midpoint(first.y, second.y),
            );
            if cells {
                center = Point::new(center.x.floor() + 0.5, center.y.floor() + 0.5);
                if vertical {
                    center.x += lw / 2.0 + 1.0;
                } else {
                    center.y -= 1.0;
                }
            }
            PlacedLabel {
                center,
                width: lw,
                height: lh,
                label: label.clone(),
            }
        });
        items.push(Item::Edge(EdgeItem {
            id: format!("edge-{index}"),
            points,
            curve: CurveStyle::Linear,
            line: edge.line,
            start: edge.start,
            end: edge.end,
            label,
            role: Role::Edge,
            vertical,
            ..EdgeItem::default()
        }));
    }
    // Blocks on top.
    let mut stack: Vec<&Block> = diagram.blocks.iter().rev().collect();
    while let Some(block) = stack.pop() {
        let Some(&rect) = rects.get(&block.id) else {
            if let BlockKind::Group { children, .. } = &block.kind {
                stack.extend(children.iter().rev());
            }
            continue;
        };
        let style = resolve_style(&diagram.class_defs, &block.classes, &block.style);
        match &block.kind {
            BlockKind::Node { shape, label } => {
                items.push(Item::Node(NodeItem {
                    id: block.id.clone(),
                    shape: *shape,
                    rect,
                    label: label.clone(),
                    role: Role::Node,
                    style,
                    classes: block.classes.clone(),
                    ..NodeItem::default()
                }));
            }
            BlockKind::Arrow { label, direction } => {
                if cells {
                    let text = Layouter::arrow_text(label, *direction);
                    items.push(Item::Text(TextItem {
                        pos: Point::new(
                            (rect.x + rect.width / 2.0).floor(),
                            (rect.y + rect.height / 2.0).floor() + 0.5,
                        ),
                        anchor: Anchor::Middle,
                        label: Label::plain(&text),
                        role: Role::Node,
                        style,
                        scale: 1.0,
                        bold: true,
                        ..TextItem::default()
                    }));
                } else {
                    items.push(Item::Polygon(PolygonItem {
                        points: arrow_polygon(rect, *direction),
                        role: Role::Node,
                        style: style.clone(),
                    }));
                    items.push(Item::Text(TextItem {
                        pos: rect.center(),
                        anchor: Anchor::Middle,
                        label: label.clone(),
                        role: Role::Node,
                        style,
                        scale: 1.0,
                        ..TextItem::default()
                    }));
                }
            }
            BlockKind::Group { children, .. } => {
                stack.extend(children.iter().rev());
            }
            BlockKind::Space => {}
        }
    }
    let pad = metrics.diagram_pad;
    let mut scene = Scene {
        width: total_w + if cells { 1.0 } else { 0.0 },
        height: total_h,
        units: metrics.units,
        items,
        ..Scene::default()
    };
    scene.translate(pad, pad);
    scene.width = 2.0f64.mul_add(pad, scene.width);
    scene.height = 2.0f64.mul_add(pad, scene.height);
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn diagram(source: &str) -> BlockDiagram {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    #[test]
    fn blocks_widths_spaces_and_groups() {
        let d = diagram(
            "block-beta\n  columns 3\n  a[\"A label\"]:2 b\n  space:2 c((round))\n  block:group1:2\n    columns 2\n    h i j k\n  end\n  e<[\"go\"]>(right)",
        );
        assert_eq!(d.columns, Some(3));
        assert_eq!(d.blocks.len(), 6);
        assert_eq!(d.blocks[0].width, 2);
        assert!(
            matches!(&d.blocks[0].kind, BlockKind::Node { label, .. } if label.to_plain() == "A label")
        );
        assert!(matches!(d.blocks[2].kind, BlockKind::Space));
        assert_eq!(d.blocks[2].width, 2);
        assert!(matches!(
            d.blocks[3].kind,
            BlockKind::Node {
                shape: NodeShape::Circle,
                ..
            }
        ));
        let BlockKind::Group {
            columns, children, ..
        } = &d.blocks[4].kind
        else {
            panic!("group");
        };
        assert_eq!(*columns, Some(2));
        assert_eq!(children.len(), 4);
        assert_eq!(d.blocks[4].width, 2);
        assert!(matches!(
            d.blocks[5].kind,
            BlockKind::Arrow {
                direction: ArrowDirection::Right,
                ..
            }
        ));
        assert!(d.block("k").is_some());
    }

    #[test]
    fn edges_classes_and_styles() {
        let d = diagram(
            "block-beta\n  A space B\n  A-->B\n  B -- \"label\" --> A\n  A --- B\n  classDef blue fill:#66f\n  class A blue\n  style B fill:#969",
        );
        assert_eq!(d.blocks.len(), 3);
        assert_eq!(d.edges.len(), 3);
        assert_eq!(d.edges[0].end, Marker::Arrow);
        assert_eq!(
            d.edges[1].label.as_ref().map(Label::to_plain).as_deref(),
            Some("label")
        );
        assert_eq!(d.edges[2].end, Marker::None);
        assert_eq!(d.block("A").unwrap().classes, ["blue"]);
        assert!(d.block("B").unwrap().style.fill().is_some());
        assert_eq!(element_count(&d), 6);
    }

    #[test]
    fn errors() {
        let error = |s: &str| parse(&preprocess(s).unwrap()).unwrap_err().message;
        assert!(error("block-beta\n  A\n  A --> Z").contains("unknown block"));
        assert!(error("block-beta\n  block:g\n  a").contains("not closed"));
        assert!(
            error("block-beta\n  a[\"x\"").contains("not closed")
                || error("block-beta\n  a[\"x\"").contains("expected")
        );
        assert!(error("block-beta\n  a a").contains("twice"));
        assert!(error("block-beta\n  x<[\"y\"]>(sideways)").contains("direction"));
        assert!(error("block-beta\n  columns many").contains("column count"));
        assert!(error("block-beta\n  end").contains("without"));
    }
}
