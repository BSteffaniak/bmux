//! Flowcharts (`flowchart` / `graph`): AST, parser, and conversion to a graph layout.

use std::collections::BTreeMap;

#[cfg(feature = "layout")]
use super::common::resolve_style;
use super::common::{parse_class_assign, parse_class_def, parse_click};
#[cfg(feature = "layout")]
use crate::config::Config;
use crate::config::CurveStyle;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::graph::{Endpoint, GraphCluster, GraphEdge, GraphNode, GraphSpec};
use crate::model::Direction;
#[cfg(feature = "layout")]
use crate::model::Role;
use crate::model::{LineKind, Marker, NodeShape};
use crate::parse_util::Cursor;
use crate::source::Preprocessed;
use crate::style::Style;
use crate::text::{Label, label_from_raw, parse_label, unquote};

/// A flowchart node.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlowNode {
    /// Id.
    pub id: String,
    /// Label (defaults to the id).
    pub label: Label,
    /// Whether a label / shape was given explicitly.
    pub explicit: bool,
    /// Outline.
    pub shape: NodeShape,
    /// `:::` and `class` assignments.
    pub classes: Vec<String>,
    /// `style` statements.
    pub style: Style,
    /// `click` link.
    pub link: Option<String>,
    /// `click` tooltip.
    pub tooltip: Option<String>,
    /// First mention.
    pub span: Span,
}

/// A flowchart edge.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlowEdge {
    /// User id (`A e1@--> B`).
    pub id: Option<String>,
    /// Source node or subgraph id.
    pub from: String,
    /// Target node or subgraph id.
    pub to: String,
    /// Line style.
    pub line: LineKind,
    /// Start decoration.
    pub start: Marker,
    /// End decoration.
    pub end: Marker,
    /// Rank length (1 for `-->`, 2 for `--->`, ...).
    pub length: usize,
    /// Label.
    pub label: Option<Label>,
    /// `linkStyle`.
    pub style: Style,
    /// Curve override (`linkStyle ... interpolate`, `e1@{ curve: ... }`).
    pub curve: Option<CurveStyle>,
    /// `e1@{ animate: true }`.
    pub animate: bool,
    /// Source span.
    pub span: Span,
}

/// A subgraph.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Subgraph {
    /// Id.
    pub id: String,
    /// Title.
    pub title: Label,
    /// `direction` inside the subgraph.
    pub direction: Option<Direction>,
    /// Enclosing subgraph.
    pub parent: Option<usize>,
    /// Member node ids (after resolving which subgraph claims each node).
    pub nodes: Vec<String>,
    /// Header span.
    pub span: Span,
    mentioned: Vec<String>,
}

/// A parsed flowchart.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Flowchart {
    /// Direction.
    pub direction: Direction,
    /// Nodes in first-mention order.
    pub nodes: Vec<FlowNode>,
    /// Edges in order (the order `linkStyle` indexes).
    pub edges: Vec<FlowEdge>,
    /// Subgraphs in declaration order.
    pub subgraphs: Vec<Subgraph>,
    /// `classDef`s.
    pub class_defs: BTreeMap<String, Style>,
    /// `linkStyle default`.
    pub default_link_style: Style,
    /// `linkStyle default interpolate ...`.
    pub default_curve: Option<CurveStyle>,
}

impl Flowchart {
    /// Index of a node by id.
    #[must_use]
    pub fn node(&self, id: &str) -> Option<&FlowNode> {
        self.nodes.iter().find(|n| n.id == id)
    }
}

struct Parser<'a> {
    cursor: Cursor<'a>,
    chart: Flowchart,
    index: BTreeMap<String, usize>,
    stack: Vec<usize>,
    closed: Vec<usize>,
    edge_ids: BTreeMap<String, usize>,
}

struct NodeRef {
    id: String,
}

struct EdgeOp {
    id: Option<String>,
    line: LineKind,
    start: Marker,
    end: Marker,
    length: usize,
    label: Option<Label>,
}

/// Parse a flowchart.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<Flowchart> {
    let src = pre.body.as_str();
    let mut parser = Parser {
        cursor: Cursor::new(src, pre.keyword_span.end),
        chart: Flowchart::default(),
        index: BTreeMap::new(),
        stack: Vec::new(),
        closed: Vec::new(),
        edge_ids: BTreeMap::new(),
    };
    parser.cursor.skip_spaces();
    let word_start = parser.cursor.pos;
    let word = parser.cursor.take_while(|c| !c.is_whitespace() && c != ';');
    if !word.is_empty() {
        parser.chart.direction = Direction::parse(word).ok_or_else(|| {
            ParseError::new(
                parser.cursor.span_from(word_start),
                format!("unknown direction `{word}`"),
            )
            .with_help("use TB, TD, BT, LR or RL")
        })?;
    }
    parser.run()?;
    if let Some(&open) = parser.stack.last() {
        return Err(
            ParseError::new(parser.chart.subgraphs[open].span, "subgraph is not closed")
                .with_help("add `end` after the subgraph's statements"),
        );
    }
    parser.finish();
    Ok(parser.chart)
}

fn is_id_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Parser<'_> {
    fn run(&mut self) -> ParseResult<()> {
        loop {
            while matches!(self.cursor.peek(), Some(c) if c.is_whitespace() || c == ';') {
                self.cursor.bump();
            }
            if self.cursor.eof() {
                return Ok(());
            }
            self.statement()?;
            self.cursor.skip_spaces();
            match self.cursor.peek() {
                None | Some('\n' | ';') => {}
                Some(_) => {
                    return Err(self
                        .cursor
                        .error(format!("unexpected `{}`", self.cursor.rest().split_whitespace().next().unwrap_or("")))
                        .with_help("each statement is a node, an edge chain, or a keyword such as subgraph / classDef / style"));
                }
            }
        }
    }

    fn rest_of_statement(&mut self) -> String {
        let line = self.cursor.take_while(|c| c != '\n' && c != ';');
        line.trim().to_string()
    }

    #[allow(clippy::too_many_lines)] // One branch per statement keyword.
    fn statement(&mut self) -> ParseResult<()> {
        let start = self.cursor.pos;
        let c = &mut self.cursor;
        if c.eat_keyword("subgraph") {
            self.subgraph(start);
            return Ok(());
        }
        if c.eat_keyword("end") {
            if self.stack.pop().map(|s| self.closed.push(s)).is_none() {
                return Err(ParseError::new(
                    Span::new(start, start + 3),
                    "`end` without an open subgraph",
                ));
            }
            return Ok(());
        }
        if c.eat_keyword("direction") {
            c.skip_spaces();
            let word_start = c.pos;
            let word = c.take_while(|ch| !ch.is_whitespace() && ch != ';');
            let direction = Direction::parse(word).ok_or_else(|| {
                ParseError::new(
                    Span::new(word_start, word_start + word.len().max(1)),
                    format!("unknown direction `{word}`"),
                )
            })?;
            if let Some(&open) = self.stack.last() {
                self.chart.subgraphs[open].direction = Some(direction);
            } else {
                self.chart.direction = direction;
            }
            return Ok(());
        }
        if c.eat_keyword("classDef") {
            let rest = self.rest_of_statement_raw();
            let (names, style) = parse_class_def(&rest).ok_or_else(|| {
                ParseError::new(
                    Span::new(start, self.cursor.pos),
                    "classDef needs a class name",
                )
            })?;
            for name in names {
                self.chart
                    .class_defs
                    .entry(name)
                    .or_default()
                    .extend(&style);
            }
            return Ok(());
        }
        if c.eat_keyword("class") {
            let rest = self.rest_of_statement();
            let (ids, classes) = parse_class_assign(&rest).ok_or_else(|| {
                ParseError::new(
                    Span::new(start, self.cursor.pos),
                    "expected `class <ids> <className>`",
                )
            })?;
            for id in ids {
                if let Some(&edge) = self.edge_ids.get(&id) {
                    if classes.iter().any(|c| c == "animate") {
                        self.chart.edges[edge].animate = true;
                    }
                    continue;
                }
                let index = self.node_index(&id, Span::new(start, self.cursor.pos));
                self.chart.nodes[index]
                    .classes
                    .extend(classes.iter().cloned());
            }
            return Ok(());
        }
        if c.eat_keyword("style") {
            let rest = self.rest_of_statement_raw();
            let (id, style) = rest
                .split_once(char::is_whitespace)
                .unwrap_or((rest.as_str(), ""));
            if id.is_empty() {
                return Err(ParseError::new(
                    Span::new(start, self.cursor.pos),
                    "expected `style <id> <styles>`",
                ));
            }
            let style = Style::parse(style.trim());
            if self.chart.subgraphs.iter().any(|s| s.id == id) && !self.index.contains_key(id) {
                self.subgraph_styles_pending(id, &style);
            } else {
                let index = self.node_index(id, Span::new(start, self.cursor.pos));
                self.chart.nodes[index].style.extend(&style);
            }
            return Ok(());
        }
        if c.eat_keyword("linkStyle") {
            let rest = self.rest_of_statement_raw();
            return self.link_style(&rest, start);
        }
        if c.eat_keyword("click") {
            let rest = self.rest_of_statement_raw();
            let click = parse_click(&rest).ok_or_else(|| {
                ParseError::new(
                    Span::new(start, self.cursor.pos),
                    "expected `click <id> ...`",
                )
            })?;
            let index = self.node_index(&click.id, Span::new(start, self.cursor.pos));
            let node = &mut self.chart.nodes[index];
            if click.link.is_some() {
                node.link.clone_from(&click.link);
            }
            if click.tooltip.is_some() {
                node.tooltip.clone_from(&click.tooltip);
            }
            return Ok(());
        }
        self.chain()
    }

    fn rest_of_statement_raw(&mut self) -> String {
        // Styles may contain `;`? Mermaid ends statements at `;`, so do the same.
        self.rest_of_statement()
    }

    fn subgraph_styles_pending(&mut self, id: &str, style: &Style) {
        // Subgraph styles are kept as a pseudo class definition keyed by the id.
        self.chart
            .class_defs
            .entry(format!("__subgraph_{id}"))
            .or_default()
            .extend(style);
    }

    fn link_style(&mut self, rest: &str, start: usize) -> ParseResult<()> {
        let mut parts = rest.split_whitespace();
        let targets = parts.next().unwrap_or("");
        let mut remainder: Vec<&str> = parts.collect();
        let mut curve = None;
        if remainder.first() == Some(&"interpolate") {
            curve = remainder.get(1).map(|name| match *name {
                "linear" | "natural" | "monotoneX" | "monotoneY" | "cardinal" | "catmullRom" => {
                    CurveStyle::Linear
                }
                "step" | "stepBefore" | "stepAfter" => CurveStyle::Step,
                _ => CurveStyle::Basis,
            });
            remainder.drain(..remainder.len().min(2));
        }
        let style = Style::parse(&remainder.join(" "));
        if targets == "default" {
            self.chart.default_link_style.extend(&style);
            if curve.is_some() {
                self.chart.default_curve = curve;
            }
            return Ok(());
        }
        for target in targets.split(',') {
            let index: usize = target.trim().parse().map_err(|_| {
                ParseError::new(
                    Span::new(start, self.cursor.pos),
                    format!("linkStyle index `{target}` is not a number"),
                )
            })?;
            let Some(edge) = self.chart.edges.get_mut(index) else {
                return Err(ParseError::new(
                    Span::new(start, self.cursor.pos),
                    format!(
                        "linkStyle index {index} is out of range (there are {} links)",
                        self.chart.edges.len()
                    ),
                ));
            };
            edge.style.extend(&style);
            if curve.is_some() {
                edge.curve = curve;
            }
        }
        Ok(())
    }

    fn subgraph(&mut self, start: usize) {
        self.cursor.skip_spaces();
        let header = self
            .cursor
            .take_while(|c| c != '\n' && c != ';')
            .trim()
            .to_string();
        let span = Span::new(start, self.cursor.pos);
        let auto_id = format!("subGraph{}", self.chart.subgraphs.len());
        let (id, title) = if let Some(open) = header.find('[') {
            let id = header[..open].trim().to_string();
            let inner = header[open + 1..].trim_end().trim_end_matches(']');
            (
                if id.is_empty() { auto_id } else { id },
                label_from_raw(inner),
            )
        } else if header.starts_with('"') {
            (auto_id, label_from_raw(&header))
        } else if header.is_empty() {
            (auto_id, Label::default())
        } else {
            (header.clone(), parse_label(&header, false))
        };
        let parent = self.stack.last().copied();
        if let Some(p) = parent {
            self.chart.subgraphs[p].mentioned.push(id.clone());
        }
        self.chart.subgraphs.push(Subgraph {
            id,
            title,
            direction: None,
            parent,
            nodes: Vec::new(),
            span,
            mentioned: Vec::new(),
        });
        self.stack.push(self.chart.subgraphs.len() - 1);
    }

    fn node_index(&mut self, id: &str, span: Span) -> usize {
        if let Some(&index) = self.index.get(id) {
            return index;
        }
        self.chart.nodes.push(FlowNode {
            id: id.to_string(),
            label: Label::plain(id),
            explicit: false,
            shape: NodeShape::Rect,
            span,
            ..FlowNode::default()
        });
        let index = self.chart.nodes.len() - 1;
        self.index.insert(id.to_string(), index);
        index
    }

    fn mention(&mut self, id: &str) {
        if let Some(&open) = self.stack.last() {
            let mentioned = &mut self.chart.subgraphs[open].mentioned;
            if !mentioned.iter().any(|m| m == id) {
                mentioned.push(id.to_string());
            }
        }
    }

    fn chain(&mut self) -> ParseResult<()> {
        let statement_start = self.cursor.pos;
        let mut groups: Vec<Vec<NodeRef>> = vec![self.node_group()?];
        let mut ops: Vec<(EdgeOp, Span)> = Vec::new();
        loop {
            let op_start = self.cursor.pos;
            let Some(op) = self.edge_op()? else { break };
            let span = Span::new(op_start, self.cursor.pos);
            self.cursor.skip_spaces();
            groups.push(self.node_group()?);
            ops.push((op, span));
        }
        // `e1@{ ... }` on an existing edge id configures that edge.
        let _ = statement_start;
        for (index, (op, span)) in ops.into_iter().enumerate() {
            let (from_group, to_group) = (&groups[index], &groups[index + 1]);
            for from in from_group {
                for to in to_group {
                    let id = op.id.clone();
                    if let Some(id) = &id {
                        self.edge_ids.insert(id.clone(), self.chart.edges.len());
                    }
                    self.chart.edges.push(FlowEdge {
                        id,
                        from: from.id.clone(),
                        to: to.id.clone(),
                        line: op.line,
                        start: op.start,
                        end: op.end,
                        length: op.length,
                        label: op.label.clone(),
                        style: Style::default(),
                        curve: None,
                        animate: false,
                        span,
                    });
                }
            }
        }
        Ok(())
    }

    fn node_group(&mut self) -> ParseResult<Vec<NodeRef>> {
        let mut group = Vec::new();
        loop {
            if let Some(node) = self.node()? {
                group.push(node);
            }
            self.cursor.skip_spaces();
            if self.cursor.peek() == Some('&') {
                self.cursor.bump();
                self.cursor.skip_spaces();
                continue;
            }
            break;
        }
        Ok(group)
    }

    fn take_id(&mut self) -> String {
        let start = self.cursor.pos;
        loop {
            match self.cursor.peek() {
                Some(c) if is_id_char(c) => {
                    self.cursor.bump();
                }
                Some('-' | '.')
                    if self.cursor.pos > start && self.cursor.peek2().is_some_and(is_id_char) =>
                {
                    // `a-b` is an id; `a-.->b` and `a-->b` are edges.
                    let after = self.cursor.peek2();
                    if self.cursor.peek() == Some('.') && after.is_some_and(|c| c == '-') {
                        break;
                    }
                    self.cursor.bump();
                }
                _ => break,
            }
        }
        self.cursor.src[start..self.cursor.pos].to_string()
    }

    /// Parse one node reference; returns `None` when it was an edge-metadata statement.
    fn node(&mut self) -> ParseResult<Option<NodeRef>> {
        let start = self.cursor.pos;
        let id = self.take_id();
        if id.is_empty() {
            return Err(self
                .cursor
                .error("expected a node id")
                .with_help("node ids are letters, digits and underscores"));
        }
        let span = Span::new(start, self.cursor.pos);
        // Edge metadata: `e1@{ animate: true }` for a known edge id.
        if self.cursor.starts_with("@{") && self.edge_ids.contains_key(&id) {
            let meta = self.metadata()?;
            let edge = &mut self.chart.edges[self.edge_ids[&id]];
            for (key, value) in meta {
                match key.as_str() {
                    "animate" => edge.animate = value == "true",
                    "animation" => edge.animate = true,
                    "curve" => {
                        edge.curve = Some(match value.as_str() {
                            "basis" => CurveStyle::Basis,
                            "step" | "stepBefore" | "stepAfter" => CurveStyle::Step,
                            _ => CurveStyle::Linear,
                        });
                    }
                    _ => {}
                }
            }
            return Ok(None);
        }
        let index = self.node_index(&id, span);
        self.mention(&id);
        if let Some((shape, label)) = self.shape()? {
            let node = &mut self.chart.nodes[index];
            node.shape = shape;
            node.label = label;
            node.explicit = true;
        }
        if self.cursor.starts_with("@{") {
            let meta_start = self.cursor.pos;
            let meta = self.metadata()?;
            let node = &mut self.chart.nodes[index];
            node.explicit = true;
            for (key, value) in meta {
                match key.as_str() {
                    "shape" => {
                        node.shape = NodeShape::from_v11_name(&value).ok_or_else(|| {
                            ParseError::new(Span::new(meta_start, self.cursor.pos), format!("unknown shape `{value}`"))
                                .with_help("see the Mermaid docs for v11 shape names, such as rect, rounded, diam, cyl, hex")
                        })?;
                    }
                    "label" => node.label = parse_label(&value, value.contains('\n')),
                    "icon" | "img" if node.label.to_plain() == node.id => {
                        node.label = Label::plain(&format!(
                            "[{}]",
                            value.rsplit(['/', ':']).next().unwrap_or(&value)
                        ));
                    }
                    _ => {}
                }
            }
        }
        while self.cursor.eat(":::") {
            let class = self.cursor.take_while(|c| is_id_char(c) || c == '-');
            if class.is_empty() {
                return Err(self.cursor.error("expected a class name after `:::`"));
            }
            self.chart.nodes[index].classes.push(class.to_string());
        }
        Ok(Some(NodeRef { id }))
    }

    fn metadata(&mut self) -> ParseResult<Vec<(String, String)>> {
        let start = self.cursor.pos;
        self.cursor.eat("@{");
        let mut body = String::new();
        let mut quote = false;
        loop {
            let Some(ch) = self.cursor.bump() else {
                return Err(
                    ParseError::new(Span::new(start, start + 2), "`@{` is not closed")
                        .with_help("close the metadata with }"),
                );
            };
            match ch {
                '"' => {
                    quote = !quote;
                    body.push(ch);
                }
                '}' if !quote => break,
                _ => body.push(ch),
            }
        }
        let mut pairs = Vec::new();
        let mut current = String::new();
        let mut in_quote = false;
        let mut items = Vec::new();
        for ch in body.chars() {
            match ch {
                '"' => {
                    in_quote = !in_quote;
                    current.push(ch);
                }
                ',' | '\n' if !in_quote => items.push(std::mem::take(&mut current)),
                _ => current.push(ch),
            }
        }
        items.push(current);
        for item in items {
            if let Some((key, value)) = item.split_once(':') {
                let (value, _) = unquote(value.trim());
                pairs.push((key.trim().to_string(), value));
            }
        }
        Ok(pairs)
    }

    fn shape(&mut self) -> ParseResult<Option<(NodeShape, Label)>> {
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
        let start = self.cursor.pos;
        for (open, closers) in OPENERS {
            if !self.cursor.starts_with(open) {
                continue;
            }
            self.cursor.eat(open);
            let text_start = self.cursor.pos;
            let rest = self.cursor.rest();
            // Quoted text.
            let leading = rest.len() - rest.trim_start().len();
            let (text_end, raw) = if rest[leading..].starts_with('"') {
                let quoted_start = leading + 1;
                let Some(close) = rest[quoted_start..].find('"') else {
                    return Err(ParseError::new(
                        Span::new(text_start + leading, text_start + leading + 1),
                        "unterminated string",
                    ));
                };
                (
                    quoted_start + close + 1,
                    &rest[leading..=(quoted_start + close)],
                )
            } else {
                (0, "")
            };
            let search_from = text_end;
            let mut best: Option<(usize, &str, NodeShape)> = None;
            for (close, shape) in *closers {
                if let Some(found) = find_closer(&rest[search_from..], close) {
                    let at = search_from + found;
                    if best.is_none_or(|(b, _, _)| at < b) {
                        best = Some((at, close, *shape));
                    }
                }
            }
            let Some((at, close, shape)) = best else {
                let expected = closers
                    .iter()
                    .map(|(c, _)| format!("`{c}`"))
                    .collect::<Vec<_>>()
                    .join(" or ");
                return Err(ParseError::new(
                    Span::new(start, start + open.len()),
                    format!("node shape `{open}` is not closed"),
                )
                .with_help(format!("close it with {expected}")));
            };
            let raw = if raw.is_empty() {
                rest[..at].to_string()
            } else {
                let tail = rest[text_end..at].trim();
                if !tail.is_empty() {
                    return Err(ParseError::new(
                        Span::new(text_start + text_end, text_start + at),
                        "unexpected text after quoted label",
                    ));
                }
                raw.to_string()
            };
            self.cursor.pos = text_start + at + close.len();
            return Ok(Some((shape, label_from_raw(raw.trim()))));
        }
        Ok(None)
    }

    #[allow(clippy::too_many_lines)] // Every edge form lives here.
    fn edge_op(&mut self) -> ParseResult<Option<EdgeOp>> {
        let save = self.cursor.pos;
        let preceded_by_space = self.cursor.src[..save].ends_with([' ', '\t']);
        self.cursor.skip_spaces();
        let had_space = preceded_by_space || self.cursor.pos > save;
        // Optional edge id.
        let mut id = None;
        let id_start = self.cursor.pos;
        let word = self.cursor.take_while(is_id_char);
        if !word.is_empty()
            && self.cursor.peek() == Some('@')
            && matches!(self.cursor.peek2(), Some('-' | '=' | '.' | '~' | '<'))
        {
            self.cursor.bump();
            id = Some(word.to_string());
        } else {
            self.cursor.pos = id_start;
        }
        let op_start = self.cursor.pos;
        let mut start = Marker::None;
        let rest = self.cursor.rest();
        let next = rest.chars().nth(1);
        if rest.starts_with('<') && matches!(next, Some('-' | '=' | '.')) {
            start = Marker::Arrow;
            self.cursor.bump();
        } else if had_space
            && (rest.starts_with('o') || rest.starts_with('x'))
            && (rest[1..].starts_with("--")
                || rest[1..].starts_with("==")
                || rest[1..].starts_with("-."))
        {
            start = if rest.starts_with('o') {
                Marker::Circle
            } else {
                Marker::Cross
            };
            self.cursor.bump();
        }
        let body_start = self.cursor.pos;
        let first = self.cursor.peek();
        let (line, length, end, text_label) = match first {
            Some('-') => {
                let dashes = self.cursor.take_while(|c| c == '-').len();
                if self.cursor.peek() == Some('.') {
                    // Dotted: -.-> / -..-> / -.- , or `-. text .->`.
                    let dots = self.cursor.take_while(|c| c == '.').len();
                    if self.cursor.eat("-") {
                        let end = self.end_marker();
                        (LineKind::Dotted, dots, end, None)
                    } else if dashes == 1 && self.cursor.peek().is_some_and(char::is_whitespace) {
                        let (text, dots, end) = self.text_form(".-", '.')?;
                        (LineKind::Dotted, dots, end, Some(text))
                    } else {
                        return Err(self
                            .cursor
                            .error("malformed dotted link")
                            .with_help("dotted links look like -.-> or -. text .->"));
                    }
                } else if dashes >= 2 {
                    let end = self.end_marker();
                    if end != Marker::None {
                        (LineKind::Solid, dashes - 1, end, None)
                    } else if dashes == 2 {
                        if self.cursor.peek().is_some_and(char::is_whitespace) {
                            let (text, length, end) = self.text_form("--", '-')?;
                            (LineKind::Solid, length, end, Some(text))
                        } else {
                            return Err(self
                                .cursor
                                .error("incomplete link `--`")
                                .with_help("use --> for an arrow or --- for a line"));
                        }
                    } else {
                        (LineKind::Solid, dashes - 2, Marker::None, None)
                    }
                } else {
                    self.cursor.pos = save;
                    return Ok(None);
                }
            }
            Some('=') => {
                let count = self.cursor.take_while(|c| c == '=').len();
                if count < 2 {
                    self.cursor.pos = save;
                    return Ok(None);
                }
                let end = self.end_marker();
                if end != Marker::None {
                    (LineKind::Thick, count - 1, end, None)
                } else if count == 2 {
                    if self.cursor.peek().is_some_and(char::is_whitespace) {
                        let (text, length, end) = self.text_form("==", '=')?;
                        (LineKind::Thick, length, end, Some(text))
                    } else {
                        return Err(self
                            .cursor
                            .error("incomplete link `==`")
                            .with_help("use ==> for a thick arrow or === for a thick line"));
                    }
                } else {
                    (LineKind::Thick, count - 2, Marker::None, None)
                }
            }
            Some('~') => {
                let count = self.cursor.take_while(|c| c == '~').len();
                if count < 3 {
                    return Err(self.cursor.error("invisible links need at least three `~`"));
                }
                (LineKind::Invisible, count - 2, Marker::None, None)
            }
            _ => {
                if start != Marker::None || id.is_some() {
                    return Err(ParseError::new(
                        Span::new(op_start, body_start + 1),
                        "expected a link such as --> after the link start",
                    ));
                }
                self.cursor.pos = save;
                return Ok(None);
            }
        };
        let mut label = text_label;
        self.cursor.skip_spaces();
        if self.cursor.peek() == Some('|') {
            let pipe_start = self.cursor.pos;
            self.cursor.bump();
            let text = self.cursor.take_while(|c| c != '|' && c != '\n');
            if !self.cursor.eat("|") {
                return Err(ParseError::new(
                    Span::new(pipe_start, pipe_start + 1),
                    "link label is not closed",
                )
                .with_help("close the label with |"));
            }
            label = Some(label_from_raw(text.trim()));
        }
        // A bidirectional start marker mirrors the end marker kind.
        let start = match (start, end) {
            (Marker::Arrow, _) => Marker::Arrow,
            (s, _) => s,
        };
        Ok(Some(EdgeOp {
            id,
            line,
            start,
            end,
            length: length.max(1),
            label,
        }))
    }

    fn end_marker(&mut self) -> Marker {
        match self.cursor.peek() {
            Some('>') => {
                self.cursor.bump();
                Marker::Arrow
            }
            Some('o') => {
                self.cursor.bump();
                Marker::Circle
            }
            Some('x') => {
                self.cursor.bump();
                Marker::Cross
            }
            _ => Marker::None,
        }
    }

    /// `-- text -->`, `== text ==>`, `-. text .->`: read the text and the closing operator.
    fn text_form(&mut self, closer: &str, fill: char) -> ParseResult<(Label, usize, Marker)> {
        let start = self.cursor.pos;
        let rest = self.cursor.rest();
        let line_end = rest.find('\n').unwrap_or(rest.len());
        let line = &rest[..line_end];
        let Some(found) = line.find(closer) else {
            return Err(ParseError::new(
                Span::new(start, start + line_end.max(1)),
                format!("link text is not closed with `{closer}...`"),
            )
            .with_help("write links with text as A -- text --> B"));
        };
        let text = line[..found].trim();
        self.cursor.pos = start + found;
        let length = if fill == '.' {
            let dots = self.cursor.take_while(|c| c == '.').len();
            self.cursor.eat("-");
            dots
        } else {
            self.cursor
                .take_while(|c| c == fill)
                .len()
                .saturating_sub(1)
        };
        let end = self.end_marker();
        let length = if end == Marker::None && fill != '.' {
            length.saturating_sub(1).max(1)
        } else {
            length.max(1)
        };
        Ok((label_from_raw(text), length, end))
    }

    fn finish(&mut self) {
        // Inner subgraphs close first and claim nodes first.
        let mut claimed: BTreeMap<String, usize> = BTreeMap::new();
        let subgraph_ids: Vec<String> = self.chart.subgraphs.iter().map(|s| s.id.clone()).collect();
        for &index in &self.closed {
            let mentioned = self.chart.subgraphs[index].mentioned.clone();
            let mut members = Vec::new();
            for id in mentioned {
                if subgraph_ids.contains(&id)
                    && !self
                        .index
                        .get(&id)
                        .is_some_and(|&n| self.chart.nodes[n].explicit)
                {
                    continue;
                }
                if let std::collections::btree_map::Entry::Vacant(entry) = claimed.entry(id.clone())
                {
                    entry.insert(index);
                    members.push(id);
                }
            }
            self.chart.subgraphs[index].nodes = members;
        }
        // Edges that reference subgraph ids attach to the subgraph instead of a node.
        let cluster_ids: Vec<String> = self
            .chart
            .subgraphs
            .iter()
            .map(|s| s.id.clone())
            .filter(|id| {
                !self
                    .index
                    .get(id)
                    .is_some_and(|&n| self.chart.nodes[n].explicit)
            })
            .collect();
        self.chart
            .nodes
            .retain(|n| n.explicit || !cluster_ids.contains(&n.id));
        for subgraph in &mut self.chart.subgraphs {
            subgraph.mentioned.clear();
        }
    }
}

fn find_closer(text: &str, close: &str) -> Option<usize> {
    // Closers never span lines.
    let line_end = text.find('\n').unwrap_or(text.len());
    text[..line_end].find(close)
}

#[cfg(feature = "layout")]
/// Convert a flowchart into a graph layout spec.
#[must_use]
pub fn to_graph(chart: &Flowchart, config: &Config) -> GraphSpec {
    let mut spec = GraphSpec {
        direction: chart.direction,
        curve: chart.default_curve.unwrap_or(config.curve),
        ..GraphSpec::default()
    };
    let subgraph_index: BTreeMap<&str, usize> = chart
        .subgraphs
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id.as_str(), i))
        .collect();
    for (i, subgraph) in chart.subgraphs.iter().enumerate() {
        let parent = chart
            .subgraphs
            .iter()
            .position(|other| other.nodes.contains(&subgraph.id))
            .or(subgraph.parent);
        let _ = i;
        let mut style = Style::default();
        if let Some(extra) = chart.class_defs.get(&format!("__subgraph_{}", subgraph.id)) {
            style.extend(extra);
        }
        spec.clusters.push(GraphCluster {
            id: subgraph.id.clone(),
            label: subgraph.title.clone(),
            parent,
            direction: subgraph.direction,
            isolate: false,
            role: Role::Cluster,
            style,
        });
    }
    let mut node_index: BTreeMap<&str, usize> = BTreeMap::new();
    for node in &chart.nodes {
        let cluster = chart
            .subgraphs
            .iter()
            .position(|s| s.nodes.contains(&node.id));
        node_index.insert(node.id.as_str(), spec.nodes.len());
        spec.nodes.push(GraphNode {
            id: node.id.clone(),
            shape: node.shape,
            label: node.label.clone(),
            size: None,
            role: Role::Node,
            style: resolve_style(&chart.class_defs, &node.classes, &node.style),
            classes: node.classes.clone(),
            link: node.link.clone(),
            tooltip: node.tooltip.clone(),
            cluster,
            extra: Vec::new(),
            show_label: true,
            beside: None,
        });
    }
    let endpoint = |id: &str| -> Option<Endpoint> {
        node_index
            .get(id)
            .map(|&i| Endpoint::Node(i))
            .or_else(|| subgraph_index.get(id).map(|&c| Endpoint::Cluster(c)))
    };
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for edge in &chart.edges {
        let (Some(from), Some(to)) = (endpoint(&edge.from), endpoint(&edge.to)) else {
            continue;
        };
        let count = counts
            .entry((edge.from.clone(), edge.to.clone()))
            .or_insert(0);
        let id = edge
            .id
            .clone()
            .unwrap_or_else(|| format!("L_{}_{}_{}", edge.from, edge.to, count));
        *count += 1;
        let mut style = chart.default_link_style.clone();
        style.extend(&edge.style);
        spec.edges.push(GraphEdge {
            id,
            from,
            to,
            label: edge.label.clone(),
            start_label: None,
            end_label: None,
            line: edge.line,
            start: edge.start,
            end: edge.end,
            min_len: edge.length,
            style,
            curve: edge.curve,
        });
    }
    spec
}

#[cfg(feature = "layout")]
/// Lay out a flowchart.
#[must_use]
pub fn layout(
    chart: &Flowchart,
    config: &Config,
    metrics: &crate::layout::Metrics<'_>,
) -> crate::scene::Scene {
    crate::layout::graph::layout_graph(&to_graph(chart, config), metrics)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(chart: &Flowchart) -> usize {
    chart.nodes.len() + chart.edges.len() + chart.subgraphs.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn chart(source: &str) -> Flowchart {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    #[test]
    fn shapes_and_edges() {
        let c = chart(
            "flowchart LR\n  A[Start] --> B{Is it?}\n  B -->|Yes| C(Rounded)\n  B -- No --> D([Stadium])\n  C -.-> E[(DB)] ==> F((Circle))\n  A <--> G & H\n  I o--o J\n  K ---> L\n  M ~~~ N",
        );
        assert_eq!(c.direction, Direction::LeftRight);
        assert_eq!(c.node("B").unwrap().shape, NodeShape::Diamond);
        assert_eq!(c.node("D").unwrap().shape, NodeShape::Stadium);
        assert_eq!(c.node("E").unwrap().shape, NodeShape::Cylinder);
        assert_eq!(c.node("F").unwrap().shape, NodeShape::Circle);
        let labels: Vec<String> = c
            .edges
            .iter()
            .filter_map(|e| e.label.as_ref().map(Label::to_plain))
            .collect();
        assert_eq!(labels, vec!["Yes", "No"]);
        assert_eq!(c.edges[3].line, LineKind::Dotted);
        assert_eq!(c.edges[4].line, LineKind::Thick);
        assert_eq!(c.edges[5].start, Marker::Arrow);
        assert_eq!(c.edges.len(), 10);
        assert_eq!(c.edges[7].start, Marker::Circle);
        assert_eq!(c.edges[7].end, Marker::Circle);
        assert_eq!(c.edges[8].length, 2);
        assert_eq!(c.edges[9].line, LineKind::Invisible);
    }

    #[test]
    fn subgraphs_and_styles() {
        let c = chart(
            "flowchart TB\n  c1-->a2\n  subgraph one [The One]\n    direction LR\n    a1-->a2\n  end\n  subgraph two\n    b1-->b2\n  end\n  one --> two\n  classDef green fill:#9f6\n  class a1 green\n  style b1 fill:#f9f\n  linkStyle 0 stroke:red\n  click a1 \"https://x.io\" \"tip\"",
        );
        assert_eq!(c.subgraphs.len(), 2);
        assert_eq!(c.subgraphs[0].title.to_plain(), "The One");
        assert_eq!(c.subgraphs[0].direction, Some(Direction::LeftRight));
        assert_eq!(c.subgraphs[0].nodes, vec!["a1", "a2"]);
        assert!(c.node("one").is_none());
        assert_eq!(c.node("a1").unwrap().classes, vec!["green"]);
        assert_eq!(c.edges[0].style.get("stroke"), Some("red"));
        assert_eq!(c.node("a1").unwrap().link.as_deref(), Some("https://x.io"));
    }

    #[test]
    fn v11_shapes_and_edge_ids() {
        let c = chart(
            "flowchart TD\n  A@{ shape: cyl, label: \"Disk\" } e1@--> B@{ shape: hex }\n  e1@{ animate: true }",
        );
        assert_eq!(c.node("A").unwrap().shape, NodeShape::Cylinder);
        assert_eq!(c.node("A").unwrap().label.to_plain(), "Disk");
        assert_eq!(c.node("B").unwrap().shape, NodeShape::Hexagon);
        assert!(c.edges[0].animate);
        assert_eq!(c.nodes.len(), 2);
    }

    #[test]
    fn errors_point_at_the_problem() {
        let error = parse(&preprocess("flowchart TD\n  A --> B[oops\n").unwrap())
            .unwrap_err()
            .locate("flowchart TD\n  A --> B[oops\n");
        assert_eq!(error.line, 2);
        assert!(error.message.contains("not closed"), "{}", error.message);
        let error = parse(&preprocess("flowchart TD\n  subgraph x\n  A\n").unwrap()).unwrap_err();
        assert!(error.message.contains("subgraph"));
    }
}
